Using this code to connect to Spotify is probably forbidden by them and can get your account limited or banned. Needs Spotify Premium. Use at your own risk.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banana-spotify-hero-dark.png" />
  <img src="docs/assets/banana-spotify-hero-light.png" alt="Banana plus Spotify: an optional add-on that brings Spotify to Banana. Use at your own risk." width="100%" />
</picture>

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify using your own Spotify Premium account. Banana works fine without it.

> [!WARNING]
> Use at your own risk. This add-on is unofficial and not endorsed by Spotify. Using it is probably against Spotify's rules and can get your account limited or banned. It requires Spotify Premium.

> [!NOTE]
> Early work. Search, track lookup, and account plumbing are built and tested offline. Interactive sign-in and playback wait on planned additions to Banana's add-on protocol, listed below. No release has been published yet.

## What it will do

- Search Spotify from Banana's search bar and open Spotify tracks.
- Play music with your Premium account inside Banana, with play, pause, resume, stop, seek, and volume controls.
- Keep your sign-in inside the add-on's own sandboxed data folder (`BANANA_ADDON_DATA`). Signing out deletes the stored credentials and cached audio files.

## Install

Once a release is published:

1. In Banana, open Settings (the Accounts tab), then the Add-ons group.
2. Find Spotify (unofficial) and press Install.
3. Turn it on. Newly installed add-ons start off.

Before a release is published, the card shows Not installed with Install, and "Not published yet." appears only after you press Install. To remove it after installing, press Uninstall and then Confirm uninstall on the same card; that also deletes its data folder, including your sign-in.

## For developers

`addon.json` declares `["search", "resolve", "account"]`. The `librespot-playback` controller is already implemented and tested offline in `src/playback.rs`, and `play` will be added to `addon.json` once Banana's host protocol defines the Step 2 playback frames.

## Current status

The `account` handler (`status`, `signIn`, `signOut`) manages reusable `librespot` credentials strictly inside `BANANA_ADDON_DATA` (`credentials/credentials.json` and `audio/`). `signOut` shuts down any active session and deletes stored credentials and cached audio files. `signIn` reconnects cached credentials when present and returns `unsupported` when signed out, because the host protocol does not yet pass an OAuth device code or verification link. The `librespot-oauth` device authorization helpers (`begin_device_auth` and `complete_device_auth`) are ready to wire once that host addition lands.

Search and resolve use the signed-in `librespot` session's `login5` bearer token (`Session::login5().auth_token()`) to query `api.spotify.com/v1/search?type=track` and `api.spotify.com/v1/tracks/{id}` without Spotify developer app keys from Banana. Results map to Banana's `Track` contract: tracks without a valid 22-character base62 id, title, or artist are dropped, control characters are stripped, artwork is restricted to `https://i.scdn.co` or `https://mosaic.scdn.co`, duplicates are removed by id, and answers are capped at 50 tracks.

`src/playback.rs` wraps `librespot-playback` (`Player`, the `rodio` sink, and `SoftMixer`) for `play`, `pause`, `resume`, `stop`, `seek`, and `volume`, mapping player events to `playing`, `paused`, `ended`, and `failed` with `positionMs` and optional `durationMs`. It is held back from `addon.json` until Banana defines the playback wire frames.

## Planned host protocol additions

These additions are planned work, not yet shipped on `main` (both sides currently reject unknown fields):

1. Interactive sign-in hand-off for `account` `signIn`. `AddonMessage::Account` currently carries only `{ id, signedIn, display?, needs? }` with `needs: "premium"`. Inside a Windows AppContainer with only `internetClient`, the add-on cannot launch the browser or reliably receive a loopback OAuth redirect. The planned addition is optional `authUrl` (HTTPS string) and `userCode` (short string) fields on `AddonMessage::Account` so Banana can show the code and open Spotify's verification URL while the add-on polls outbound HTTPS with `librespot-oauth`.
2. Step 2 playback frames. `HostMessage` currently supports only `hello`, `search`, `resolve`, `account`, and `shutdown`. Planned additions cover `play { id, track, positionMs }`, `pause { id }`, `resume { id }`, `stop { id }`, `seek { id, positionMs }`, `volume { id, percent }`, and add-on `playback { state, positionMs, durationMs? }` events so `src/playback.rs` can connect to stdio and `play` can join `addon.json`.
3. Non-SoundCloud track identity. Banana's host track mapper currently accepts only `source == "soundcloud"` and drops other sources until `TrackIdentity::Addon { source, id }` lands.

## Spike findings (2026-12-21)

- `librespot 0.8.0` from crates.io does not compile on a fresh lockfile (`vergen 9.1.0` and `vergen-lib` mismatch). Pinned `librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64 (Rust 1.97.1) using only `librespot-core`, `librespot-oauth`, and `librespot-playback` with `rustls-tls-webpki-roots` and `rodio-backend`, and without Connect or discovery crates.
- Normal-process Windows audio works with `rodio 0.21.1` on `cpal 0.16.0` / WASAPI (tested with a 120 ms 440 Hz tone).
- Anonymous Spotify web tokens are blocked (`open.spotify.com/get_access_token` returns 403, `open.spotify.com/api/token` returns 400, and `oembed` omits the artist name). Signed-in `librespot` `login5` tokens avoid developer keys.

## What is untested

- Live Spotify Premium OAuth sign-in, including whether Spotify accepts device-code authorization on `librespot`'s default client id or needs PKCE with host-assisted browser redirect.
- Live `login5` token exchange against `api.spotify.com/v1/search` and `v1/tracks/{id}`.
- Live track decryption and audio streaming with a real Spotify Premium account.
- Audio output from inside a Windows AppContainer (`Banana.Addon.spotify-librespot` with only `internetClient`).

## Build and test

Building requires Rust with the MSVC toolchain on Windows x64 (`rust-toolchain.toml` pins 1.97.1). All tests run offline.

```
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
node --test tools/release-tools.test.mjs
```

## Releases

Pushing a tag matching `v<version>` (for example `v0.1.0`) runs `.github/workflows/release.yml` as two jobs on `windows-latest`, with every GitHub Action pinned to a full commit SHA and the compiler pinned in `rust-toolchain.toml`.

1. The `build` job runs with read-only permissions and no secrets. It executes `cargo test --locked`, builds `banana-spotify.exe` in release mode, and uploads only the executable artifact.
2. The `release` job runs in the protected `release-sign` GitHub Environment. It downloads the executable, stages `bin/banana-spotify.exe` and `addon.json`, writes `banana-addon.json` (failing on tag/version mismatch or if sizes exceed 64 MiB per file or 128 MiB total), signs the exact index bytes with Ed25519 into `banana-addon.json.sig`, verifies the signature against `BANANA_ADDON_PUBLIC_KEY`, and uploads all four files as a draft GitHub release to be published by hand.

The `release-sign` secret `BANANA_ADDON_SIGNING_KEY` holds the 32-byte Ed25519 private seed encoded as 64 hex characters or base64. The `release-sign` variable `BANANA_ADDON_PUBLIC_KEY` holds the matching 32-byte Ed25519 public key in the same format so a mismatched secret fails the job before uploading.

For a local dry run, execute `powershell -File scripts/make-release.ps1` (optionally with `BANANA_ADDON_SIGNING_KEY` and `BANANA_ADDON_PUBLIC_KEY` set to a throwaway test pair). Local dry runs do not pass `--require-public-key`, though `sign-index.mjs` still verifies against `BANANA_ADDON_PUBLIC_KEY` when set. Output lands in `dist/` (gitignored) and nothing is uploaded.
