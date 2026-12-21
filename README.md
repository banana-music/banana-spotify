Using this code to connect to Spotify is probably forbidden by them and can get your account limited or banned. Needs Spotify Premium. Use at your own risk.

# Banana Spotify add-on (unofficial)

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify through `librespot` using your own Spotify Premium account. It is unofficial, not endorsed by Spotify, and stays off until you turn it on in Banana's Settings.

This repository is in Phase 1 (feasibility spike and protocol scaffold). `addon.json` currently declares only `["account"]`. Target capabilities once live sign-in, search, resolve, and host playback land are `["search", "resolve", "account", "play"]`.

## Phase 1 spike findings (2026-12-21)

### 1. librespot on Windows x64 (Rust 1.97.1)

- **crates.io `0.8.0` (10 Nov 2025) does not compile with a fresh lockfile**: `librespot-core 0.8.0`'s build script fails because `vergen 9.1.0` pulls `vergen-lib 9.1.0` while `vergen-gitcl 1.0.8` still expects `vergen-lib 0.1.6`.
- **`librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64**: we pull only `librespot-core`, `librespot-oauth`, and `librespot-playback` with `default-features = false`, `rustls-tls-webpki-roots`, and `rodio-backend`. Connect CLI and discovery crates are left out.
- **Auth and credential storage design**: `librespot-oauth` handles OAuth2 PKCE sign-in without Banana ever seeing a password. Reusable credentials (`credentials.json`) and optional audio cache files stay strictly under `BANANA_ADDON_DATA` (`credentials/` and `audio/`). `account` `signOut` deletes the stored credentials file.

### 2. Windows audio output

- **Works in a normal Windows process**: `librespot_playback::audio_backend::find(Some("rodio"))` (`rodio 0.21.1` on `cpal 0.16.0` / WASAPI) initialized `AudioFormat::F32`, wrote a 120 ms 440 Hz stereo sine tone, played it, and stopped cleanly.
- **Untested**: audio output from inside a Windows AppContainer (`Banana.Addon.spotify-librespot` with only `internetClient`). This must be tested once the host AppContainer runner is ready. If AppContainer audio fails, the fallback in Banana's spec requires approval before building around it.

### 3. Search and link resolve without Spotify developer app keys

- `https://open.spotify.com/get_access_token?reason=transport&productType=web_player` returns **403 URL Blocked**.
- `https://open.spotify.com/api/token?reason=init&productType=web-player` returns **400 Unauthorized request** (Spotify requires rotating TOTP parameters and blocks unauthenticated scraping).
- `https://open.spotify.com/oembed?url=https://open.spotify.com/track/<id>` returns **200 OK**, but omits the artist name, so it cannot satisfy Banana's required artist credit.
- **Fallback design (no developer keys from Banana)**: once the user signs in with Spotify Premium through `librespot`, use the signed-in session's `login5` token (`Session::login5().auth_token(...)`) to query `api.spotify.com/v1/search` and `api.spotify.com/v1/tracks/{id}`. Unauthenticated search is not claimed.

## What is untested

- Live Spotify Premium OAuth sign-in, session connection, track decryption, and real audio streaming (needs a live Premium account on a local machine).
- Audio output and loopback OAuth redirect inside a Windows AppContainer.

## Build and test

Needs Rust with the MSVC toolchain on Windows x64. All tests run offline.

```
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```
