//! `librespot-playback` controller for Spotify Premium audio output.
//!
//! Banana names every play with an id and sends `play`, `pause`, `resume`, `stop`, `seek` and `volume` for it. What the
//! `librespot` player does comes back as `playback` messages with that id (`docs/addons.md` in the host repository).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use librespot_core::{Session, SpotifyUri};
use librespot_playback::{
    audio_backend::{self, Sink},
    config::{AudioFormat, Bitrate, PlayerConfig},
    mixer::{Mixer, MixerConfig, softmixer::SoftMixer},
    player::{Player, PlayerEvent},
};
use tokio::runtime::Handle;

use crate::free_account;
use crate::output::{self, OutputProblem};
use crate::protocol::{AddonMessage, ErrorCode, FailReason, MAX_DURATION_MS, PlaybackState};
use crate::spotify::parse_track_id;

/// How often the player reports where it is while a track plays.
const POSITION_INTERVAL: Duration = Duration::from_secs(1);

/// A track that stops this far or more before its end did not run out: it could not be decoded any further.
const EARLY_END_MS: u32 = 15_000;

/// How many more times a play that could not be loaded is loaded again. `librespot` waits only 1.5 s for a song's key and
/// then gives up on the load, which can happen to the first play after connecting.
const RETRIES: u8 = 2;
/// The pause before a play is loaded again.
const RETRY_PAUSE: Duration = Duration::from_millis(750);
/// No new try starts this long after the first load: Banana gives a play 20 s to start.
const RETRY_WINDOW: Duration = Duration::from_secs(12);

/// What the play Banana asked for last needs to be loaded again.
#[derive(Debug)]
struct Load {
    uri: SpotifyUri,
    position_ms: u32,
    paused: bool,
    tries: u8,
    first: Instant,
    /// [`free_account::keys_refused`] when the play was asked for. A higher count means Spotify refused a key since.
    refused: u64,
}

/// Where `playback` messages go.
pub type Events = Arc<dyn Fn(AddonMessage) + Send + Sync>;

/// Converts a 0..=100 percentage to `librespot`'s 0..=65535 mixer scale.
pub fn volume_percent_to_u16(percent: u8) -> u16 {
    let clamped = u32::from(percent.min(100));
    u16::try_from((clamped * u32::from(u16::MAX) + 50) / 100).unwrap_or(u16::MAX)
}

/// What `librespot` calls the most kbps Banana asked for. For another number, the 160 it plays by itself. A song that lacks
/// the chosen one plays in the next best it has.
fn bitrate(kbps: u16) -> Bitrate {
    match kbps {
        96 => Bitrate::Bitrate96,
        320 => Bitrate::Bitrate320,
        _ => Bitrate::Bitrate160,
    }
}

/// How a player for the most kbps Banana asked for is set up.
fn player_config(kbps: u16) -> PlayerConfig {
    PlayerConfig {
        bitrate: bitrate(kbps),
        position_update_interval: Some(POSITION_INTERVAL),
        ..PlayerConfig::default()
    }
}

/// Matches `librespot` player events to Banana's play ids.
///
/// `librespot` numbers each load itself and announces the number before anything else about that load, in the order
/// the loads were asked for. An event for any load but the newest one Banana asked for says nothing.
#[derive(Debug, Default)]
pub struct PlayTracker {
    /// The play Banana asked for last, until it is stopped.
    current: Option<u32>,
    /// Plays `librespot` has not numbered yet, oldest first.
    loads: VecDeque<u32>,
    /// The newest numbered load: `librespot`'s number and Banana's play id.
    numbered: Option<(u64, u32)>,
    duration: Option<(SpotifyUri, u32)>,
    playing: bool,
    /// Where the newest numbered load was last heard of.
    position_ms: u32,
    /// The player's thread ended because it could not open the audio output.
    broken: bool,
    /// How to load the current play again, when it is known.
    load: Option<Load>,
    /// The current play has played.
    started: bool,
    /// The current play is to be loaded again ([`PlayTracker::take_retry`]).
    retry: Option<u32>,
}

impl PlayTracker {
    pub fn loaded(&mut self, id: u32) {
        self.current = Some(id);
        self.loads.push_back(id);
        self.load = None;
        self.started = false;
        self.retry = None;
    }

    /// [`PlayTracker::loaded`], noting how to load the play again if it fails before it starts. `refused` is
    /// [`free_account::keys_refused`] now.
    fn loaded_from(
        &mut self,
        id: u32,
        uri: SpotifyUri,
        position_ms: u32,
        paused: bool,
        refused: u64,
    ) {
        self.loaded(id);
        self.load = Some(Load {
            uri,
            position_ms,
            paused,
            tries: 0,
            first: Instant::now(),
            refused,
        });
    }

    /// The play to load again, once: set when a play could not be loaded and still has tries left.
    pub fn take_retry(&mut self) -> Option<u32> {
        self.retry.take()
    }

    /// Notes another load of play `id` and returns what to load, unless Banana has stopped or replaced the play since,
    /// or it has started playing in the meantime (a seek during the pause before the retry loads it too).
    fn reload(&mut self, id: u32) -> Option<(SpotifyUri, u32, bool)> {
        if self.current != Some(id) || self.broken || self.started {
            return None;
        }
        let load = self.load.as_ref()?;
        let what = (load.uri.clone(), load.position_ms, load.paused);
        self.loads.push_back(id);
        Some(what)
    }

    /// Banana paused or resumed play `id`: a load of it again starts the same way.
    fn set_paused(&mut self, id: u32, paused: bool) {
        if self.current == Some(id)
            && let Some(load) = &mut self.load
        {
            load.paused = paused;
        }
    }

    /// Banana moved play `id`: a load of it again starts there.
    fn set_position(&mut self, id: u32, position_ms: u32) {
        if self.current == Some(id)
            && let Some(load) = &mut self.load
        {
            load.position_ms = position_ms;
        }
    }

    pub fn stopped(&mut self) {
        self.current = None;
    }

    pub fn current(&self) -> Option<u32> {
        self.current
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// The player cannot open the audio output and will not play anything. Returns the `failed` message for the play
    /// that is waiting on it, with `reason` when it is known, if there is one; a play asked for later finds `is_broken`
    /// instead.
    pub fn sink_failed(&mut self, reason: Option<FailReason>) -> Option<AddonMessage> {
        self.broken = true;
        let id = self.current.take()?;
        Some(AddonMessage::Playback {
            id,
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
            reason,
        })
    }

    /// The `playback` message for one player event, if it says something about the current play.
    pub fn event(&mut self, event: &PlayerEvent) -> Option<AddonMessage> {
        self.event_with(event, free_account::keys_refused())
    }

    /// [`PlayTracker::event`], with `refused` as [`free_account::keys_refused`]. A play that could not be loaded before
    /// it ever played is not failed while it has tries left: [`PlayTracker::take_retry`] names it instead. Not when
    /// Spotify refused a song key since the play was asked for, because a refusal stays a refusal.
    fn event_with(&mut self, event: &PlayerEvent, refused: u64) -> Option<AddonMessage> {
        use PlaybackState::{Ended, Failed, Paused, Playing};
        let unavailable = matches!(event, PlayerEvent::Unavailable { .. });
        let (state, request, track, position_ms) = match event {
            PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                // The player announces the same number again when it reloads a track to seek in it.
                if self.numbered.map(|(number, _)| number) != Some(*play_request_id)
                    && let Some(id) = self.loads.pop_front()
                {
                    self.numbered = Some((*play_request_id, id));
                    self.position_ms = 0;
                }
                return None;
            }
            PlayerEvent::TrackChanged { audio_item } => {
                self.duration = Some((audio_item.track_id.clone(), audio_item.duration_ms));
                return None;
            }
            PlayerEvent::Playing {
                play_request_id,
                track_id,
                position_ms,
            }
            | PlayerEvent::PositionChanged {
                play_request_id,
                track_id,
                position_ms,
            }
            | PlayerEvent::PositionCorrection {
                play_request_id,
                track_id,
                position_ms,
            } => (Playing, *play_request_id, track_id, *position_ms),
            PlayerEvent::Paused {
                play_request_id,
                track_id,
                position_ms,
            } => (Paused, *play_request_id, track_id, *position_ms),
            PlayerEvent::Seeked {
                play_request_id,
                track_id,
                position_ms,
            } => (
                if self.playing { Playing } else { Paused },
                *play_request_id,
                track_id,
                *position_ms,
            ),
            PlayerEvent::EndOfTrack {
                play_request_id,
                track_id,
            } => (Ended, *play_request_id, track_id, 0),
            PlayerEvent::Unavailable {
                play_request_id,
                track_id,
            } => (Failed, *play_request_id, track_id, 0),
            _ => return None,
        };
        let (number, id) = self.numbered?;
        if number != request || self.current != Some(id) {
            return None;
        }
        if unavailable
            && !self.started
            && let Some(load) = &mut self.load
            && load.tries < RETRIES
            && load.first.elapsed() < RETRY_WINDOW
            && load.refused == refused
        {
            load.tries += 1;
            self.retry = Some(id);
            return None;
        }
        // Only a refused key counts, never a song that is unavailable for another reason or a timeout.
        let reason = (unavailable
            && !self.started
            && self
                .load
                .as_ref()
                .is_some_and(|load| load.refused != refused))
        .then_some(FailReason::KeyRefused);
        if state == Playing {
            self.started = true;
        }
        self.playing = state == Playing;
        let duration_ms = self
            .duration
            .as_ref()
            .filter(|(known, _)| known == track)
            .map(|(_, duration)| (*duration).min(MAX_DURATION_MS));
        // librespot says "end of track" for a track it cannot decode any further, too.
        let state = match (state, duration_ms) {
            (Ended, Some(duration)) if self.position_ms.saturating_add(EARLY_END_MS) < duration => {
                Failed
            }
            _ => state,
        };
        if matches!(state, Ended | Failed) {
            // The play is over. After a decoding error librespot stays in its playing state and says "end of track"
            // again and again; only the first one may reach Banana, which stops an add-on that floods it.
            self.current = None;
        } else {
            self.position_ms = position_ms;
        }
        Some(AddonMessage::Playback {
            id,
            state,
            position_ms: position_ms.min(MAX_DURATION_MS),
            duration_ms,
            reason,
        })
    }
}

fn lock(tracker: &Mutex<PlayTracker>) -> MutexGuard<'_, PlayTracker> {
    tracker.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A `librespot` player on one session, with the `rodio` sink and `SoftMixer`.
struct Output {
    session_id: String,
    /// The quality its player was made with, which a player keeps.
    kbps: u16,
    player: Arc<Player>,
    mixer: Arc<SoftMixer>,
    tracker: Arc<Mutex<PlayTracker>>,
}

impl Output {
    fn new(
        session: Session,
        runtime: &Handle,
        events: Events,
        kbps: u16,
    ) -> Result<Self, ErrorCode> {
        let backend = audio_backend::find(Some("rodio".to_owned())).ok_or(ErrorCode::Failed)?;
        Self::with_sink(
            session,
            runtime,
            events,
            kbps,
            player_config(kbps),
            move || backend(None, AudioFormat::default()),
        )
    }

    /// [`Output::new`] with the sink that `sink` makes. Tests bring their own, and a `config` that finds their song.
    fn with_sink(
        session: Session,
        runtime: &Handle,
        events: Events,
        kbps: u16,
        config: PlayerConfig,
        sink: impl FnOnce() -> Box<dyn Sink> + Send + 'static,
    ) -> Result<Self, ErrorCode> {
        let mixer =
            Arc::new(SoftMixer::open(MixerConfig::default()).map_err(|_| ErrorCode::Failed)?);
        let session_id = session.session_id();
        let tracker = Arc::new(Mutex::new(PlayTracker::default()));
        let on_sink = Arc::clone(&tracker);
        let on_sink_events = Arc::clone(&events);
        let player = Player::new(config, session, mixer.get_soft_volume(), move || {
            // The `rodio` sink panics when there is no usable output device, and the player's thread ends with it. The
            // output is tried before the player is made (`Playback::start`), so this is left for an output that went
            // away or was taken in between. Say so before the thread ends: otherwise the play would wait for Banana's
            // answer limit with nothing to show.
            match catch_unwind(AssertUnwindSafe(sink)) {
                Ok(sink) => sink,
                Err(panic) => {
                    let text = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or_default();
                    let reason = OutputProblem::from_text(text).reason();
                    let message = lock(&on_sink).sink_failed(reason);
                    if let Some(message) = message {
                        on_sink_events(message);
                    }
                    resume_unwind(panic)
                }
            }
        });
        let mut incoming = player.get_player_event_channel();
        let seen = Arc::clone(&tracker);
        // Weak, so that this task does not keep the player and with it its own event channel alive.
        let stopper = Arc::downgrade(&player);
        runtime.spawn(async move {
            while let Some(event) = incoming.recv().await {
                let (message, retry) = {
                    let mut tracker = lock(&seen);
                    let playing = tracker.current();
                    let message = tracker.event(&event);
                    // A play that is over is stopped, or a decoding error would keep the player busy with it. Under the
                    // lock, so that this cannot reach the player after the load of the next play.
                    if playing.is_some()
                        && tracker.current().is_none()
                        && let Some(player) = stopper.upgrade()
                    {
                        player.stop();
                    }
                    (message, tracker.take_retry())
                };
                if let Some(message) = message {
                    events(message);
                }
                if let Some(id) = retry {
                    let tracker = Arc::clone(&seen);
                    let player = stopper.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(RETRY_PAUSE).await;
                        let Some(player) = player.upgrade() else {
                            return;
                        };
                        // Under the lock, like a new play's load: either this load comes first or it is skipped,
                        // because Banana stopped or replaced the play.
                        let mut tracker = lock(&tracker);
                        if let Some((uri, position_ms, paused)) = tracker.reload(id) {
                            player.load(uri, !paused, position_ms);
                        }
                    });
                }
            }
        });
        Ok(Self {
            session_id,
            kbps,
            player,
            mixer,
            tracker,
        })
    }
}

/// How many more times a busy output is asked before the play fails, and the pause before each: about a second in all.
const BUSY_TRIES: u32 = 4;
const BUSY_PAUSE: Duration = Duration::from_millis(250);

/// A play Banana asked for that waits for the session: connecting can take a while, and Banana's controls for the
/// play must not wait with it.
struct Wanted {
    id: u32,
    uri: SpotifyUri,
    position_ms: u32,
    /// Paused (or still to be paused) before the track started.
    paused: bool,
}

/// The add-on's one player. It is made at the first play and made again when the session or the quality
/// changes.
///
/// Shared between the thread that reads Banana's messages, which only changes what is playing, and the thread that
/// does the slow work. Every method here is quick.
pub struct Playback {
    events: Events,
    percent: u8,
    /// The most kbps to ask Spotify for. 160 until Banana says, as before it could.
    kbps: u16,
    output: Option<Output>,
    wanted: Option<Wanted>,
    /// Tries the sound output before a player is made: [`output::check_default`], or a stand-in in tests.
    check_output: fn() -> Result<(), OutputProblem>,
}

impl Playback {
    pub fn new(events: Events) -> Self {
        Self {
            events,
            percent: 100,
            kbps: 160,
            output: None,
            wanted: None,
            check_output: output::check_default,
        }
    }

    /// Notes that Banana asked for `track_id_or_uri` as play `id`, and silences the play before it. The track starts
    /// with [`Playback::start`] once a session is ready.
    pub fn want(
        &mut self,
        id: u32,
        track_id_or_uri: &str,
        position_ms: u32,
    ) -> Result<(), ErrorCode> {
        let track = parse_track_id(track_id_or_uri).ok_or(ErrorCode::Unsupported)?;
        let uri = SpotifyUri::from_uri(&format!("spotify:track:{track}"))
            .map_err(|_| ErrorCode::Unsupported)?;
        self.silence();
        self.wanted = Some(Wanted {
            id,
            uri,
            position_ms,
            paused: false,
        });
        Ok(())
    }

    /// Whether Banana still wants play `id` started: it has not stopped or replaced it since.
    pub fn is_wanted(&self, id: u32) -> bool {
        self.wanted.as_ref().is_some_and(|wanted| wanted.id == id)
    }

    /// Gives up on play `id` because no session came. True when Banana still wants it, so that it gets an error.
    pub fn give_up(&mut self, id: u32) -> bool {
        self.wanted.take_if(|wanted| wanted.id == id).is_some()
    }

    /// Loads and starts the play `id` that [`Playback::want`] noted, unless Banana has stopped or replaced it since.
    pub fn start(&mut self, session: Session, runtime: &Handle, id: u32) -> Result<(), ErrorCode> {
        let Some(wanted) = self.wanted.take_if(|wanted| wanted.id == id) else {
            return Ok(());
        };
        if self.output.as_ref().is_none_or(|output| {
            output.session_id != session.session_id()
                || output.kbps != self.kbps
                || output.player.is_invalid()
                || lock(&output.tracker).is_broken()
        }) {
            self.stop_all();
            if !self.output_ready(id) {
                return Ok(());
            }
            self.output = Some(Output::new(
                session,
                runtime,
                Arc::clone(&self.events),
                self.kbps,
            )?);
        }
        let output = self.output.as_ref().ok_or(ErrorCode::Failed)?;
        output.mixer.set_volume(volume_percent_to_u16(self.percent));
        // Noted before the load so that the number the player announces for it finds this id.
        let broken = {
            let mut tracker = lock(&output.tracker);
            tracker.loaded_from(
                id,
                wanted.uri.clone(),
                wanted.position_ms,
                wanted.paused,
                free_account::keys_refused(),
            );
            tracker.is_broken()
        };
        if broken {
            // The player's thread ended before this play was noted, so nothing else will answer for it.
            return Err(ErrorCode::Failed);
        }
        output
            .player
            .load(wanted.uri, !wanted.paused, wanted.position_ms);
        Ok(())
    }

    /// Whether Windows' sound output takes a stream now, for a new player. When it is busy or missing, play `id` fails with
    /// the reason and no player is kept, so the next play or Retry asks Windows again and finds the output the listener
    /// picked since. Any other problem leaves it to the player, which tries more formats than this check (and its caught
    /// panic still fails the play).
    ///
    /// A busy output is asked again a few times first: Banana's own player can still be letting go of an output it held
    /// for itself (exclusive mode) when the first Spotify song after a local one comes.
    fn output_ready(&mut self, id: u32) -> bool {
        let mut checked = (self.check_output)();
        for _ in 0..BUSY_TRIES {
            if checked != Err(OutputProblem::Busy) {
                break;
            }
            thread::sleep(BUSY_PAUSE);
            checked = (self.check_output)();
        }
        match checked {
            Ok(()) | Err(OutputProblem::Other) => true,
            Err(problem) => {
                (self.events)(AddonMessage::Playback {
                    id,
                    state: PlaybackState::Failed,
                    position_ms: 0,
                    duration_ms: None,
                    reason: problem.reason(),
                });
                false
            }
        }
    }

    /// The play that waits for its session, when `id` is that play.
    fn waiting(&mut self, id: u32) -> Option<&mut Wanted> {
        self.wanted.as_mut().filter(|wanted| wanted.id == id)
    }

    /// The player, when `id` is the play it has.
    fn current(&self, id: u32) -> Option<&Output> {
        self.output
            .as_ref()
            .filter(|output| lock(&output.tracker).current() == Some(id))
    }

    pub fn pause(&mut self, id: u32) {
        if let Some(wanted) = self.waiting(id) {
            wanted.paused = true;
        } else if let Some(output) = self.current(id) {
            lock(&output.tracker).set_paused(id, true);
            output.player.pause();
        }
    }

    pub fn resume(&mut self, id: u32) {
        if let Some(wanted) = self.waiting(id) {
            wanted.paused = false;
        } else if let Some(output) = self.current(id) {
            lock(&output.tracker).set_paused(id, false);
            output.player.play();
        }
    }

    pub fn seek(&mut self, id: u32, position_ms: u32) {
        if let Some(wanted) = self.waiting(id) {
            wanted.position_ms = position_ms;
        } else if let Some(output) = self.current(id) {
            lock(&output.tracker).set_position(id, position_ms);
            output.player.seek(position_ms);
        }
    }

    pub fn stop(&mut self, id: u32) {
        if self.waiting(id).is_some() {
            self.wanted = None;
        } else if let Some(output) = self.current(id) {
            lock(&output.tracker).stopped();
            output.player.stop();
        }
    }

    /// Stops what plays now, and says nothing more about it.
    fn silence(&self) {
        if let Some(output) = &self.output {
            lock(&output.tracker).stopped();
            output.player.stop();
        }
    }

    pub fn stop_all(&mut self) {
        self.wanted = None;
        if let Some(output) = self.output.take() {
            lock(&output.tracker).stopped();
            output.player.stop();
            // Dropping the player waits for its thread, which can take seconds when it is busy. Neither the thread that
            // reads Banana's messages nor this lock may wait for that. (If no thread can be made, the closure is
            // dropped on the spot, and the output with it.)
            let _ = thread::Builder::new()
                .name("player-drop".into())
                .spawn(move || drop(output));
        }
    }

    /// The most kbps to ask Spotify for. The song playing now goes on as it is; the next one gets a player of its own.
    pub fn set_quality(&mut self, kbps: u16) {
        self.kbps = kbps;
    }

    /// Kept for the next play too: Banana sends it just before `play`.
    pub fn set_volume(&mut self, percent: u8) {
        self.percent = percent.min(100);
        if let Some(output) = &self.output {
            output.mixer.set_volume(volume_percent_to_u16(self.percent));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{SyncSender, sync_channel};

    use librespot_playback::{audio_backend::SinkResult, convert::Converter, decoder::AudioPacket};

    use super::*;

    #[test]
    fn volume_percentage_maps_cleanly_across_bounds() {
        assert_eq!(volume_percent_to_u16(0), 0);
        assert_eq!(volume_percent_to_u16(50), 32768);
        assert_eq!(volume_percent_to_u16(100), u16::MAX);
        assert_eq!(volume_percent_to_u16(200), u16::MAX);
    }

    #[test]
    fn the_quality_becomes_librespot_s_and_anything_else_stays_at_160() {
        for (kbps, expected) in [
            (96, Bitrate::Bitrate96),
            (160, Bitrate::Bitrate160),
            (320, Bitrate::Bitrate320),
            (1_411, Bitrate::Bitrate160),
        ] {
            let same = std::mem::discriminant(&bitrate(kbps)) == std::mem::discriminant(&expected);
            assert!(same, "{kbps}");
        }
    }

    #[test]
    fn a_player_is_set_up_for_the_quality_banana_asked_for() {
        assert_eq!(player_config(96).bitrate, Bitrate::Bitrate96);
        assert_eq!(player_config(160).bitrate, Bitrate::Bitrate160);
        assert_eq!(player_config(320).bitrate, Bitrate::Bitrate320);
    }

    fn uri() -> SpotifyUri {
        SpotifyUri::from_uri("spotify:track:4cOdK2wGLETKBW3PvgPWqT").unwrap()
    }

    fn said(id: u32, state: PlaybackState, position_ms: u32) -> Option<AddonMessage> {
        Some(AddonMessage::Playback {
            id,
            state,
            position_ms,
            duration_ms: None,
            reason: None,
        })
    }

    fn playing(request: u64, position_ms: u32) -> PlayerEvent {
        PlayerEvent::Playing {
            play_request_id: request,
            track_id: uri(),
            position_ms,
        }
    }

    fn numbered(request: u64) -> PlayerEvent {
        PlayerEvent::PlayRequestIdChanged {
            play_request_id: request,
        }
    }

    #[test]
    fn events_carry_the_banana_id_of_the_load_they_belong_to() {
        let mut tracker = PlayTracker::default();
        tracker.loaded(7);
        assert_eq!(tracker.event(&numbered(1)), None);
        assert_eq!(
            tracker.event(&playing(1, 500)),
            said(7, PlaybackState::Playing, 500)
        );
        assert_eq!(
            tracker.event(&PlayerEvent::Seeked {
                play_request_id: 1,
                track_id: uri(),
                position_ms: 900
            }),
            said(7, PlaybackState::Playing, 900)
        );
        // A reload to seek announces the same number and takes no new id.
        assert_eq!(tracker.event(&numbered(1)), None);

        // The next play is asked for while the first one is still ending: its end says nothing.
        tracker.loaded(9);
        let ended = |request| PlayerEvent::EndOfTrack {
            play_request_id: request,
            track_id: uri(),
        };
        assert_eq!(tracker.event(&ended(1)), None);
        assert_eq!(tracker.event(&numbered(2)), None);
        assert_eq!(tracker.event(&ended(1)), None);
        assert_eq!(tracker.event(&ended(2)), said(9, PlaybackState::Ended, 0));

        tracker.stopped();
        assert_eq!(tracker.event(&playing(2, 0)), None);
    }

    const TRACK: &str = "spotify:track:4cOdK2wGLETKBW3PvgPWqT";

    fn playback() -> Playback {
        Playback::new(Arc::new(|_| {}))
    }

    #[test]
    fn controls_for_a_play_that_waits_for_its_session_are_kept_for_its_start() {
        let mut playback = playback();
        assert_eq!(playback.want(1, TRACK, 4_000), Ok(()));
        playback.pause(1);
        playback.seek(1, 9_000);
        let wanted = playback.wanted.as_ref().unwrap();
        assert!(wanted.paused);
        assert_eq!(wanted.position_ms, 9_000);
        // Controls for any other play change nothing.
        playback.resume(2);
        assert!(playback.wanted.as_ref().unwrap().paused);
        playback.resume(1);
        assert!(!playback.wanted.as_ref().unwrap().paused);
        assert!(playback.is_wanted(1));
        assert!(!playback.is_wanted(2));
        assert!(playback.give_up(1));
        assert!(!playback.give_up(1));
        assert!(!playback.is_wanted(1));
    }

    #[test]
    fn a_stopped_or_replaced_play_that_waits_is_not_started_or_answered() {
        let mut playback = playback();
        assert_eq!(playback.want(1, TRACK, 0), Ok(()));
        playback.stop(1);
        assert!(!playback.give_up(1));

        assert_eq!(playback.want(2, TRACK, 0), Ok(()));
        assert_eq!(playback.want(3, TRACK, 0), Ok(()));
        assert!(!playback.give_up(2));
        playback.stop_all();
        assert!(!playback.give_up(3));

        assert_eq!(
            playback.want(4, "spotify:album:4cOdK2wGLETKBW3PvgPWqT", 0),
            Err(ErrorCode::Unsupported)
        );
        assert!(!playback.give_up(4));
    }

    #[test]
    fn a_player_without_an_output_device_fails_the_play_that_waits_for_it() {
        let mut tracker = PlayTracker::default();
        tracker.loaded(3);
        assert!(!tracker.is_broken());
        assert_eq!(tracker.sink_failed(None), said(3, PlaybackState::Failed, 0));
        assert!(tracker.is_broken());
        // It is said once: the play is over, and later events say nothing.
        assert_eq!(tracker.current(), None);
        assert_eq!(tracker.sink_failed(None), None);
        tracker.event(&numbered(1));
        assert_eq!(tracker.event(&playing(1, 0)), None);
    }

    #[test]
    fn a_busy_or_missing_output_fails_the_play_with_its_reason_and_is_asked_again_next_time() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&said);
        let mut playback = Playback::new(Arc::new(move |message| {
            seen.lock().unwrap().push(message);
        }));
        let failed = |id, reason| AddonMessage::Playback {
            id,
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
            reason,
        };
        playback.check_output = || Err(OutputProblem::Busy);
        assert!(!playback.output_ready(1));
        playback.check_output = || Err(OutputProblem::Missing);
        assert!(!playback.output_ready(2));
        // Anything else is left to the player, which tries more formats.
        playback.check_output = || Err(OutputProblem::Other);
        assert!(playback.output_ready(3));
        // The listener picked another output: the next try finds it, and no player was kept from before.
        playback.check_output = || Ok(());
        assert!(playback.output_ready(4));
        assert!(playback.output.is_none());
        // An output that is busy only for a moment, as when Banana's own player lets go of it: the play goes on.
        static CHECKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        playback.check_output = || {
            if CHECKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Err(OutputProblem::Busy)
            } else {
                Ok(())
            }
        };
        assert!(playback.output_ready(5));
        assert_eq!(CHECKS.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            *said.lock().unwrap(),
            vec![
                failed(1, Some(FailReason::OutputBusy)),
                failed(2, Some(FailReason::NoOutput)),
            ]
        );
    }

    #[test]
    fn a_sink_that_fails_on_a_busy_output_says_so() {
        let mut tracker = PlayTracker::default();
        tracker.loaded(6);
        assert_eq!(
            tracker.sink_failed(
                OutputProblem::from_text("BackendSpecificError { description: \"0x8889000A\" }")
                    .reason()
            ),
            Some(AddonMessage::Playback {
                id: 6,
                state: PlaybackState::Failed,
                position_ms: 0,
                duration_ms: None,
                reason: Some(FailReason::OutputBusy),
            })
        );
    }

    #[test]
    fn a_player_that_broke_before_the_play_was_noted_leaves_the_answer_to_the_caller() {
        let mut tracker = PlayTracker::default();
        assert_eq!(tracker.sink_failed(None), None);
        tracker.loaded(5);
        assert!(tracker.is_broken());
    }

    #[test]
    fn a_track_that_cannot_be_decoded_fails_once() {
        let mut tracker = PlayTracker::default();
        tracker.loaded(2);
        tracker.event(&numbered(1));
        tracker.duration = Some((uri(), 200_000));
        tracker.event(&playing(1, 1_000));
        let end = PlayerEvent::EndOfTrack {
            play_request_id: 1,
            track_id: uri(),
        };
        let Some(AddonMessage::Playback { state, .. }) = tracker.event(&end) else {
            panic!("no answer");
        };
        assert_eq!(state, PlaybackState::Failed);
        for _ in 0..1_000 {
            assert_eq!(tracker.event(&end), None);
        }

        // The next play is not affected, and running out near the end is an ordinary end.
        tracker.loaded(3);
        tracker.event(&numbered(2));
        tracker.event(&playing(2, 199_000));
        let Some(AddonMessage::Playback { state, .. }) = tracker.event(&PlayerEvent::EndOfTrack {
            play_request_id: 2,
            track_id: uri(),
        }) else {
            panic!("no answer");
        };
        assert_eq!(state, PlaybackState::Ended);
    }

    #[test]
    fn pause_and_failure_map_to_their_states() {
        let mut tracker = PlayTracker::default();
        tracker.loaded(1);
        tracker.event(&numbered(4));
        assert_eq!(
            tracker.event(&PlayerEvent::Paused {
                play_request_id: 4,
                track_id: uri(),
                position_ms: 5_000
            }),
            said(1, PlaybackState::Paused, 5_000)
        );
        assert_eq!(
            tracker.event(&PlayerEvent::Seeked {
                play_request_id: 4,
                track_id: uri(),
                position_ms: 100
            }),
            said(1, PlaybackState::Paused, 100)
        );
        assert_eq!(
            tracker.event(&PlayerEvent::Unavailable {
                play_request_id: 4,
                track_id: uri()
            }),
            said(1, PlaybackState::Failed, 0)
        );
    }

    fn unavailable(request: u64) -> PlayerEvent {
        PlayerEvent::Unavailable {
            play_request_id: request,
            track_id: uri(),
        }
    }

    #[test]
    fn a_play_that_could_not_be_loaded_is_loaded_again_twice_before_it_fails() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(4, uri(), 2_000, false, 0);
        tracker.event_with(&numbered(1), 0);
        assert_eq!(tracker.event_with(&unavailable(1), 0), None);
        assert_eq!(tracker.take_retry(), Some(4));
        assert_eq!(tracker.take_retry(), None);
        // Banana moved and paused the play in the meantime: the next load starts that way.
        tracker.set_position(4, 9_000);
        tracker.set_paused(4, true);
        assert_eq!(tracker.reload(4), Some((uri(), 9_000, true)));
        tracker.event_with(&numbered(2), 0);
        assert_eq!(tracker.event_with(&unavailable(2), 0), None);
        assert_eq!(tracker.take_retry(), Some(4));
        assert!(tracker.reload(4).is_some());
        tracker.event_with(&numbered(3), 0);
        assert_eq!(
            tracker.event_with(&unavailable(3), 0),
            said(4, PlaybackState::Failed, 0)
        );
        assert_eq!(tracker.take_retry(), None);
        assert_eq!(tracker.current(), None);
    }

    #[test]
    fn a_play_loaded_again_that_starts_is_reported_as_usual() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(5, uri(), 0, false, 0);
        tracker.event_with(&numbered(1), 0);
        assert_eq!(tracker.event_with(&unavailable(1), 0), None);
        assert_eq!(tracker.take_retry(), Some(5));
        assert!(tracker.reload(5).is_some());
        tracker.event_with(&numbered(2), 0);
        assert_eq!(
            tracker.event_with(&playing(2, 0), 0),
            said(5, PlaybackState::Playing, 0)
        );
        // Once it has played, a failure is final.
        assert_eq!(
            tracker.event_with(&unavailable(2), 0),
            said(5, PlaybackState::Failed, 0)
        );
        assert_eq!(tracker.take_retry(), None);
    }

    #[test]
    fn a_refused_key_fails_the_play_at_once_and_says_why() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(6, uri(), 0, false, 3);
        tracker.event_with(&numbered(1), 3);
        assert_eq!(
            tracker.event_with(&unavailable(1), 4),
            Some(AddonMessage::Playback {
                id: 6,
                state: PlaybackState::Failed,
                position_ms: 0,
                duration_ms: None,
                reason: Some(FailReason::KeyRefused),
            })
        );
        assert_eq!(tracker.take_retry(), None);
    }

    #[test]
    fn a_stopped_or_replaced_play_is_not_loaded_again() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(7, uri(), 0, false, 0);
        tracker.event_with(&numbered(1), 0);
        assert_eq!(tracker.event_with(&unavailable(1), 0), None);
        assert_eq!(tracker.take_retry(), Some(7));
        tracker.stopped();
        assert_eq!(tracker.reload(7), None);
        tracker.loaded_from(8, uri(), 0, false, 0);
        assert_eq!(tracker.reload(7), None);
        // Controls for the old play change nothing for the new one.
        tracker.set_paused(7, true);
        tracker.set_position(7, 5_000);
        assert_eq!(tracker.reload(8), Some((uri(), 0, false)));
    }

    #[test]
    fn a_play_that_started_before_its_retry_is_not_loaded_again() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(10, uri(), 0, false, 0);
        tracker.event_with(&numbered(1), 0);
        assert_eq!(tracker.event_with(&unavailable(1), 0), None);
        assert_eq!(tracker.take_retry(), Some(10));
        // A seek during the pause before the retry loaded it under the same number, and it plays.
        tracker.event_with(&numbered(1), 0);
        assert_eq!(
            tracker.event_with(&playing(1, 4_000), 0),
            said(10, PlaybackState::Playing, 4_000)
        );
        assert_eq!(tracker.reload(10), None);
    }

    #[test]
    fn no_new_try_starts_late_in_the_play() {
        let mut tracker = PlayTracker::default();
        tracker.loaded_from(9, uri(), 0, false, 0);
        if let Some(load) = &mut tracker.load {
            load.first = Instant::now()
                .checked_sub(RETRY_WINDOW + Duration::from_secs(1))
                .unwrap();
        }
        tracker.event_with(&numbered(1), 0);
        assert_eq!(
            tracker.event_with(&unavailable(1), 0),
            said(9, PlaybackState::Failed, 0)
        );
        assert_eq!(tracker.take_retry(), None);
    }

    /// A FLAC file of `blocks` blocks of 4,096 frames. Every sample of block `n` is `64 * (n + 1)`, so a block that is
    /// missing, played twice or played at another volume shows.
    fn numbered_flac(blocks: u8) -> Vec<u8> {
        let crc = |bytes: &[u8], bits: u32, polynomial: u32| {
            let top = 1 << (bits - 1);
            bytes.iter().fold(0_u32, |crc, &byte| {
                (0..8).fold(crc ^ (u32::from(byte) << (bits - 8)), |crc, _| {
                    let next = crc << 1;
                    (if crc & top == 0 {
                        next
                    } else {
                        next ^ polynomial
                    }) & ((top << 1) - 1)
                })
            })
        };
        let mut file = b"fLaC\0\0\0\x22\x10\0\x10\0\0\0\0\0\0\0".to_vec();
        let total = u64::from(blocks) * 4096;
        file.extend(((44_100_u64 << 44) | (1 << 41) | (15 << 36) | total).to_be_bytes());
        file.extend([0; 16]);
        let mut tags = vec![0, 0, 0, 0, 3, 0, 0, 0];
        for tag in ["ARTIST=a", "ALBUM=b", "TITLE=c"] {
            tags.extend(u32::try_from(tag.len()).unwrap().to_le_bytes());
            tags.extend(tag.as_bytes());
        }
        file.extend([0x84, 0, 0, u8::try_from(tags.len()).unwrap()]);
        file.extend(tags);
        for block in 0..blocks {
            let mut frame = vec![0xFF, 0xF8, 0xC9, 0x18, block];
            frame.push(u8::try_from(crc(&frame, 8, 0x07)).unwrap());
            let [high, low] = (64 * (u16::from(block) + 1)).to_be_bytes();
            frame.extend([0, high, low, 0, high, low]);
            frame.extend(
                u16::try_from(crc(&frame, 16, 0x8005))
                    .unwrap()
                    .to_be_bytes(),
            );
            file.extend(frame);
        }
        file
    }

    /// Hands every block to the test and waits until it is taken, so the player never runs ahead of the test, however slow
    /// the computer is. A number is the block's place in the song from 1, and `None` says that the player stopped the sink.
    struct HandedOver(SyncSender<Option<u32>>);

    impl Sink for HandedOver {
        fn stop(&mut self) -> SinkResult<()> {
            // The test may be over.
            let _ = self.0.send(None);
            Ok(())
        }

        fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            let place = packet.samples().unwrap()[0] * 32_768.0 / 64.0;
            let _ = self.0.send(Some(place.round() as u32));
            Ok(())
        }
    }

    /// `librespot`'s own player on a file, with a stand-in for the output. True when the next song keeps that player.
    fn next_song_keeps_the_player(change: Option<u16>) -> bool {
        let name = format!("banana-spotify-change-{change:?}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("song.flac"), numbered_flac(120)).unwrap();
        let song = SpotifyUri::from_uri("spotify:local:a:b:c:11").unwrap();

        let said = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&said);
        let mut playback = Playback::new(Arc::new(move |message| {
            seen.lock().unwrap().push(message);
        }));
        // Only a new player asks for the system's output. It hears that there is none, so no real one is ever opened.
        playback.check_output = || Err(OutputProblem::Missing);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _current = runtime.enter();
        let session = Session::new(librespot_core::SessionConfig::default(), None);
        let (blocks, heard) = sync_channel(0);
        let config = PlayerConfig {
            local_file_directories: vec![dir.clone()],
            ..player_config(160)
        };
        playback.output = Some(
            Output::with_sink(
                session.clone(),
                runtime.handle(),
                Arc::clone(&playback.events),
                160,
                config,
                move || Box::new(HandedOver(blocks)),
            )
            .unwrap(),
        );
        let next = || {
            heard
                .recv_timeout(Duration::from_secs(60))
                .expect("the player went silent")
        };
        let start = |playback: &mut Playback, id| {
            assert_eq!(playback.want(id, TRACK, 0), Ok(()));
            // The file instead of a song that only Spotify has.
            playback.wanted.as_mut().unwrap().uri = song.clone();
            assert_eq!(
                playback.start(session.clone(), runtime.handle(), id),
                Ok(())
            );
        };

        start(&mut playback, 1);
        for place in 1..=3 {
            assert_eq!(next(), Some(place));
        }
        if let Some(kbps) = change {
            playback.set_quality(kbps);
        }
        // The song goes on where it was, also after a pause: no block is missing or comes twice.
        for place in 4..=8 {
            assert_eq!(next(), Some(place));
        }
        playback.pause(1);
        let mut place = 9;
        while let Some(block) = next() {
            assert_eq!(block, place);
            place += 1;
        }
        playback.resume(1);
        for place in place..place + 5 {
            assert_eq!(next(), Some(place));
        }

        start(&mut playback, 2);
        let kept = playback.output.is_some();
        if kept {
            // The first song's last blocks and its stop come first.
            while next() != Some(1) {}
            assert!(playback.current(2).is_some());
        }
        let no_output = AddonMessage::Playback {
            id: 2,
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
            reason: Some(FailReason::NoOutput),
        };
        assert_eq!(said.lock().unwrap().contains(&no_output), !kept);
        playback.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
        kept
    }

    #[test]
    fn a_change_of_quality_leaves_the_playing_song_alone_and_gives_the_next_one_a_new_player() {
        assert!(next_song_keeps_the_player(None));
        assert!(next_song_keeps_the_player(Some(160)), "the same quality");
        assert!(!next_song_keeps_the_player(Some(320)));
        assert!(!next_song_keeps_the_player(Some(96)));
    }
}
