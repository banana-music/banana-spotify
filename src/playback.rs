//! `librespot-playback` controller for Spotify Premium audio output.
//!
//! Banana names every play with an id and sends `play`, `pause`, `resume`, `stop`, `seek` and `volume` for it. What the
//! `librespot` player does comes back as `playback` messages with that id (`docs/addons.md` in the host repository).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use librespot_core::{Session, SpotifyUri};
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, PlayerConfig},
    mixer::{Mixer, MixerConfig, softmixer::SoftMixer},
    player::{Player, PlayerEvent},
};
use tokio::runtime::Handle;

use crate::protocol::{AddonMessage, ErrorCode, MAX_DURATION_MS, PlaybackState};
use crate::spotify::parse_track_id;

/// How often the player reports where it is while a track plays.
const POSITION_INTERVAL: Duration = Duration::from_secs(1);

/// A track that stops this far or more before its end did not run out: it could not be decoded any further.
const EARLY_END_MS: u32 = 15_000;

/// Where `playback` messages go.
pub type Events = Arc<dyn Fn(AddonMessage) + Send + Sync>;

/// Converts a 0..=100 percentage to `librespot`'s 0..=65535 mixer scale.
pub fn volume_percent_to_u16(percent: u8) -> u16 {
    let clamped = u32::from(percent.min(100));
    u16::try_from((clamped * u32::from(u16::MAX) + 50) / 100).unwrap_or(u16::MAX)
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
}

impl PlayTracker {
    pub fn loaded(&mut self, id: u32) {
        self.current = Some(id);
        self.loads.push_back(id);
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
    /// that is waiting on it, if there is one; a play asked for later finds `is_broken` instead.
    pub fn sink_failed(&mut self) -> Option<AddonMessage> {
        self.broken = true;
        let id = self.current.take()?;
        Some(AddonMessage::Playback {
            id,
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
        })
    }

    /// The `playback` message for one player event, if it says something about the current play.
    pub fn event(&mut self, event: &PlayerEvent) -> Option<AddonMessage> {
        use PlaybackState::{Ended, Failed, Paused, Playing};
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
        })
    }
}

fn lock(tracker: &Mutex<PlayTracker>) -> MutexGuard<'_, PlayTracker> {
    tracker.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A `librespot` player on one session, with the `rodio` sink and `SoftMixer`.
struct Output {
    session_id: String,
    player: Arc<Player>,
    mixer: Arc<SoftMixer>,
    tracker: Arc<Mutex<PlayTracker>>,
}

impl Output {
    fn new(session: Session, runtime: &Handle, events: Events) -> Result<Self, ErrorCode> {
        let backend = audio_backend::find(Some("rodio".to_owned())).ok_or(ErrorCode::Failed)?;
        let mixer =
            Arc::new(SoftMixer::open(MixerConfig::default()).map_err(|_| ErrorCode::Failed)?);
        let config = PlayerConfig {
            position_update_interval: Some(POSITION_INTERVAL),
            ..PlayerConfig::default()
        };
        let session_id = session.session_id();
        let tracker = Arc::new(Mutex::new(PlayTracker::default()));
        let on_sink = Arc::clone(&tracker);
        let on_sink_events = Arc::clone(&events);
        let player = Player::new(config, session, mixer.get_soft_volume(), move || {
            // The `rodio` sink panics when there is no usable output device, and the player's thread ends with it. Say
            // so before it does: otherwise the play would wait for Banana's answer limit with nothing to show.
            match catch_unwind(AssertUnwindSafe(|| backend(None, AudioFormat::default()))) {
                Ok(sink) => sink,
                Err(panic) => {
                    let message = lock(&on_sink).sink_failed();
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
                let message = {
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
                    message
                };
                if let Some(message) = message {
                    events(message);
                }
            }
        });
        Ok(Self {
            session_id,
            player,
            mixer,
            tracker,
        })
    }
}

/// A play Banana asked for that waits for the session: connecting can take a while, and Banana's controls for the
/// play must not wait with it.
struct Wanted {
    id: u32,
    uri: SpotifyUri,
    position_ms: u32,
    /// Paused (or still to be paused) before the track started.
    paused: bool,
}

/// The add-on's one player. It is made at the first play and made again when the session changes.
///
/// Shared between the thread that reads Banana's messages, which only changes what is playing, and the thread that
/// does the slow work. Every method here is quick.
pub struct Playback {
    events: Events,
    percent: u8,
    output: Option<Output>,
    wanted: Option<Wanted>,
}

impl Playback {
    pub fn new(events: Events) -> Self {
        Self {
            events,
            percent: 100,
            output: None,
            wanted: None,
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
                || output.player.is_invalid()
                || lock(&output.tracker).is_broken()
        }) {
            self.stop_all();
            self.output = Some(Output::new(session, runtime, Arc::clone(&self.events))?);
        }
        let output = self.output.as_ref().ok_or(ErrorCode::Failed)?;
        output.mixer.set_volume(volume_percent_to_u16(self.percent));
        // Noted before the load so that the number the player announces for it finds this id.
        let broken = {
            let mut tracker = lock(&output.tracker);
            tracker.loaded(id);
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
            output.player.pause();
        }
    }

    pub fn resume(&mut self, id: u32) {
        if let Some(wanted) = self.waiting(id) {
            wanted.paused = false;
        } else if let Some(output) = self.current(id) {
            output.player.play();
        }
    }

    pub fn seek(&mut self, id: u32, position_ms: u32) {
        if let Some(wanted) = self.waiting(id) {
            wanted.position_ms = position_ms;
        } else if let Some(output) = self.current(id) {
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
    use super::*;

    #[test]
    fn volume_percentage_maps_cleanly_across_bounds() {
        assert_eq!(volume_percent_to_u16(0), 0);
        assert_eq!(volume_percent_to_u16(50), 32768);
        assert_eq!(volume_percent_to_u16(100), u16::MAX);
        assert_eq!(volume_percent_to_u16(200), u16::MAX);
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
        assert_eq!(tracker.sink_failed(), said(3, PlaybackState::Failed, 0));
        assert!(tracker.is_broken());
        // It is said once: the play is over, and later events say nothing.
        assert_eq!(tracker.current(), None);
        assert_eq!(tracker.sink_failed(), None);
        tracker.event(&numbered(1));
        assert_eq!(tracker.event(&playing(1, 0)), None);
    }

    #[test]
    fn a_player_that_broke_before_the_play_was_noted_leaves_the_answer_to_the_caller() {
        let mut tracker = PlayTracker::default();
        assert_eq!(tracker.sink_failed(), None);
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
}
