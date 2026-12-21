//! `librespot-playback` controller for Spotify Premium audio output.
//!
//! Implements `play`, `pause`, `resume`, `stop`, `seek`, `volume`, and `PlayerEvent` mapping to
//! Banana's SPEC section 6 playback states (`playing`, `paused`, `ended`, `failed`). Host wire
//! frames for playback are not yet defined in host PR #168, so this module is compiled and tested
//! offline now and will be wired into `src/main.rs` once Step 2 lands on the host side.

use std::sync::Arc;

use librespot_core::{Session, SpotifyUri};
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, PlayerConfig},
    mixer::{Mixer, MixerConfig, softmixer::SoftMixer},
    player::{Player, PlayerEvent, PlayerEventChannel},
};
use serde::Serialize;

use crate::protocol::ErrorCode;
use crate::spotify::parse_track_id;

/// Playback states specified in SPEC section 6.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PlaybackState {
    Playing,
    Paused,
    Ended,
    Failed,
}

/// Normalized playback event ready to emit once Step 2 host wire frames exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackEvent {
    pub state: PlaybackState,
    pub position_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
}

/// Converts a 0..=100 percentage to `librespot`'s 0..=65535 mixer scale.
pub fn volume_percent_to_u16(percent: u8) -> u16 {
    let clamped = u32::from(percent.min(100));
    u16::try_from((clamped * u32::from(u16::MAX) + 50) / 100).unwrap_or(u16::MAX)
}

/// Maps a `librespot` [`PlayerEvent`] into Banana's SPEC section 6 playback event, if applicable.
pub fn map_player_event(event: &PlayerEvent) -> Option<PlaybackEvent> {
    match event {
        PlayerEvent::Playing { position_ms, .. } => Some(PlaybackEvent {
            state: PlaybackState::Playing,
            position_ms: *position_ms,
            duration_ms: None,
        }),
        PlayerEvent::Paused { position_ms, .. } => Some(PlaybackEvent {
            state: PlaybackState::Paused,
            position_ms: *position_ms,
            duration_ms: None,
        }),
        PlayerEvent::EndOfTrack { .. } => Some(PlaybackEvent {
            state: PlaybackState::Ended,
            position_ms: 0,
            duration_ms: None,
        }),
        PlayerEvent::Unavailable { .. } => Some(PlaybackEvent {
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
        }),
        PlayerEvent::TrackChanged { audio_item } => Some(PlaybackEvent {
            state: PlaybackState::Playing,
            position_ms: 0,
            duration_ms: Some(audio_item.duration_ms),
        }),
        _ => None,
    }
}

/// Live `librespot` player backed by the `rodio` local audio sink and `SoftMixer`.
pub struct SpotifyPlayer {
    player: Arc<Player>,
    mixer: Arc<SoftMixer>,
}

impl SpotifyPlayer {
    /// Initializes a `librespot` player on `session` using the `rodio` backend.
    pub fn new(session: Session) -> Result<Self, ErrorCode> {
        let backend = audio_backend::find(Some("rodio".to_owned())).ok_or(ErrorCode::Failed)?;
        let mixer =
            Arc::new(SoftMixer::open(MixerConfig::default()).map_err(|_| ErrorCode::Failed)?);
        let player = Player::new(
            PlayerConfig::default(),
            session,
            mixer.get_soft_volume(),
            move || backend(None, AudioFormat::default()),
        );
        Ok(Self { player, mixer })
    }

    pub fn play(&self, track_id_or_uri: &str, position_ms: u32) -> Result<(), ErrorCode> {
        let id = parse_track_id(track_id_or_uri).ok_or(ErrorCode::Unsupported)?;
        let uri = SpotifyUri::from_uri(&format!("spotify:track:{id}"))
            .map_err(|_| ErrorCode::Unsupported)?;
        self.player.load(uri, true, position_ms);
        Ok(())
    }

    pub fn pause(&self) {
        self.player.pause();
    }

    pub fn resume(&self) {
        self.player.play();
    }

    pub fn stop(&self) {
        self.player.stop();
    }

    pub fn seek(&self, position_ms: u32) {
        self.player.seek(position_ms);
    }

    pub fn set_volume(&self, percent: u8) {
        self.mixer.set_volume(volume_percent_to_u16(percent));
    }

    pub fn events(&self) -> PlayerEventChannel {
        self.player.get_player_event_channel()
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

    #[test]
    fn player_events_map_to_spec_playback_states() {
        let track_id = SpotifyUri::from_uri("spotify:track:4cOdK2wGLETKBW3PvgPWqT").unwrap();
        assert_eq!(
            map_player_event(&PlayerEvent::Playing {
                play_request_id: 1,
                track_id: track_id.clone(),
                position_ms: 12_345,
            }),
            Some(PlaybackEvent {
                state: PlaybackState::Playing,
                position_ms: 12_345,
                duration_ms: None,
            })
        );
        assert_eq!(
            map_player_event(&PlayerEvent::Paused {
                play_request_id: 1,
                track_id: track_id.clone(),
                position_ms: 5_000,
            }),
            Some(PlaybackEvent {
                state: PlaybackState::Paused,
                position_ms: 5_000,
                duration_ms: None,
            })
        );
        assert_eq!(
            map_player_event(&PlayerEvent::EndOfTrack {
                play_request_id: 1,
                track_id: track_id.clone(),
            }),
            Some(PlaybackEvent {
                state: PlaybackState::Ended,
                position_ms: 0,
                duration_ms: None,
            })
        );
        assert_eq!(
            map_player_event(&PlayerEvent::Unavailable {
                play_request_id: 1,
                track_id,
            }),
            Some(PlaybackEvent {
                state: PlaybackState::Failed,
                position_ms: 0,
                duration_ms: None,
            })
        );
    }
}
