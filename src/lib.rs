//! Spotify add-on for Banana: stdio protocol frames, credential storage under `BANANA_ADDON_DATA`,
//! Spotify track link validation, and `librespot` playback backend integration.
//!
//! This crate is standalone and shares no code with `banana-music/banana`. The stdio protocol mirrors
//! `docs/addons.md` in the host repository and is verified against golden frames in tests.

pub mod protocol;
pub mod spotify;
