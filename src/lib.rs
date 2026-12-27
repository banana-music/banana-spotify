//! Spotify add-on for Banana: stdio protocol frames, credential storage under `BANANA_ADDON_DATA`,
//! `librespot` login5-backed search, resolve and liked songs, and the `librespot-playback` controller.
//!
//! This crate is standalone and shares no code with `banana-music/banana`. The stdio protocol mirrors
//! `docs/addons.md` in the host repository and is verified against golden frames in tests.

pub mod banner;
pub mod free_account;
pub mod library;
pub mod memory;
pub mod output;
pub mod pages;
pub mod people;
pub mod playback;
pub mod playlists;
pub mod protocol;
pub mod search;
pub mod spotify;
