//! `librespot-playback` controller for Spotify Premium audio output.
//!
//! Banana names every play with an id and sends `play`, `pause`, `resume`, `stop`, `seek` and `volume` for it. What the
//! `librespot` player does comes back as `playback` messages with that id (`docs/addons.md` in the host repository).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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
        let player = Player::new(config, session, mixer.get_soft_volume(), move || {
            backend(None, AudioFormat::default())
        });
        let tracker = Arc::new(Mutex::new(PlayTracker::default()));
        let mut incoming = player.get_player_event_channel();
        let seen = Arc::clone(&tracker);
        runtime.spawn(async move {
            while let Some(event) = incoming.recv().await {
                let message = lock(&seen).event(&event);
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

/// The add-on's one player. It is made at the first play and made again when the session changes.
pub struct Playback {
    events: Events,
    percent: u8,
    output: Option<Output>,
}

impl Playback {
    pub fn new(events: Events) -> Self {
        Self {
            events,
            percent: 100,
            output: None,
        }
    }

    /// Loads and starts `track_id_or_uri` as play `id`.
    pub fn play(
        &mut self,
        session: Session,
        runtime: &Handle,
        id: u32,
        track_id_or_uri: &str,
        position_ms: u32,
    ) -> Result<(), ErrorCode> {
        let track = parse_track_id(track_id_or_uri).ok_or(ErrorCode::Unsupported)?;
        let uri = SpotifyUri::from_uri(&format!("spotify:track:{track}"))
            .map_err(|_| ErrorCode::Unsupported)?;
        if self.output.as_ref().is_none_or(|output| {
            output.session_id != session.session_id() || output.player.is_invalid()
        }) {
            self.stop_all();
            self.output = Some(Output::new(session, runtime, Arc::clone(&self.events))?);
        }
        let output = self.output.as_ref().ok_or(ErrorCode::Failed)?;
        output.mixer.set_volume(volume_percent_to_u16(self.percent));
        // Noted before the load so that the number the player announces for it finds this id.
        lock(&output.tracker).loaded(id);
        output.player.load(uri, true, position_ms);
        Ok(())
    }

    /// The player, when `id` is the play it has.
    fn current(&self, id: u32) -> Option<&Output> {
        self.output
            .as_ref()
            .filter(|output| lock(&output.tracker).current() == Some(id))
    }

    pub fn pause(&self, id: u32) {
        if let Some(output) = self.current(id) {
            output.player.pause();
        }
    }

    pub fn resume(&self, id: u32) {
        if let Some(output) = self.current(id) {
            output.player.play();
        }
    }

    pub fn seek(&self, id: u32, position_ms: u32) {
        if let Some(output) = self.current(id) {
            output.player.seek(position_ms);
        }
    }

    pub fn stop(&mut self, id: u32) {
        if let Some(output) = self.current(id) {
            lock(&output.tracker).stopped();
            output.player.stop();
        }
    }

    pub fn stop_all(&mut self) {
        if let Some(output) = self.output.take() {
            lock(&output.tracker).stopped();
            output.player.stop();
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
