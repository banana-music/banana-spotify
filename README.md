Using this code to connect to Spotify is probably forbidden by them and can get your account limited or banned. Needs Spotify Premium. Use at your own risk.

# Banana Spotify add-on (unofficial)

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify through `librespot` using your own Spotify Premium account. It is unofficial, not endorsed by Spotify, and stays off until you turn it on in Banana's Settings.

`addon.json` currently declares `["search", "resolve", "account"]`. The `librespot-playback` controller is already implemented and tested offline in `src/playback.rs`, and `play` will be added to `addon.json` once Banana's host protocol defines the Step 2 playback frames.

## Current status (Phase 2)

- **Account (`status`, `signIn`, `signOut`)**: checks and clears reusable `librespot` credentials strictly inside `BANANA_ADDON_DATA` (`credentials/credentials.json` and `audio/`). `signOut` shuts down any active session and removes the stored credentials file. `signIn` reconnects cached credentials when present and returns `unsupported` when signed out until the host protocol can show an OAuth device code or browser link (see host protocol gaps below). `librespot-oauth` device authorization helpers (`begin_device_auth` / `complete_device_auth`) are ready to wire once that host field lands.
- **Search and resolve**: uses the signed-in `librespot` session's `login5` bearer token (`Session::login5().auth_token()`) to query `api.spotify.com/v1/search?type=track` and `api.spotify.com/v1/tracks/{id}` with zero Spotify developer app keys from Banana. Maps results to Banana's `Track` contract, dropping tracks without a valid base62 id, title, or artist, stripping control characters, restricting artwork to `https://i.scdn.co` or `https://mosaic.scdn.co`, deduplicating by id, and capping results at 50.
- **Playback controller (`src/playback.rs`)**: wraps `librespot-playback` (`Player` + `rodio` sink + `SoftMixer`) for `play`, `pause`, `resume`, `stop`, `seek`, `set_volume`, and mapped playback events (`playing`, `paused`, `stopped`, `ended`, `positionMs`, `durationMs`). Held back from `addon.json` until the host defines the playback wire frames.

## Host protocol gaps needed before end-to-end Spotify use

These are intentionally documented here instead of guessing wire shapes (the host uses `deny_unknown_fields` on every frame):

1. **Interactive sign-in hand-off (`account` `signIn`)**: `AddonMessage::Account` only carries `{ id, signedIn, display?, needs? }` with `needs: "premium"`. Inside a Windows AppContainer with only `internetClient`, the add-on cannot launch the user's browser or reliably accept a loopback OAuth redirect. Smallest protocol addition: add optional `authUrl` (HTTPS string) and `userCode` (short string) fields to `AddonMessage::Account` (or a small `accountAuth { id, url, code? }` message) so Banana can display the code and open the Spotify verification URL while the add-on polls outbound HTTPS via `librespot-oauth` `DeviceAuthClient`.
2. **Step 2 playback frames**: `HostMessage` currently has only `hello`, `search`, `resolve`, `account`, and `shutdown`. Add `play { id, trackId, positionMs? }`, `pause { id }`, `resume { id }`, `stop { id }`, `seek { id, positionMs }`, `volume { id, percent }`, and add-on `playback { state, positionMs, durationMs? }` events so `src/playback.rs` can be wired into stdio and `play` added to `addon.json`.
3. **Non-SoundCloud track identity**: Banana's host track mapper currently accepts only `source == "soundcloud"` and drops other sources until `TrackIdentity::Addon { source, id }` lands.

## Phase 1 spike findings (2026-12-21)

- **crates.io `librespot 0.8.0` does not compile on a fresh lockfile** (`vergen 9.1.0` / `vergen-lib` mismatch). Pinned `librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64 (Rust 1.97.1) using only `librespot-core`, `librespot-oauth`, and `librespot-playback` (`rustls-tls-webpki-roots`, `rodio-backend`, no Connect or discovery crates).
- **Normal-process Windows audio works**: `rodio 0.21.1` on `cpal 0.16.0` / WASAPI played a 120 ms 440 Hz tone cleanly.
- **Anonymous Spotify web tokens are blocked**: `open.spotify.com/get_access_token` returns 403, `open.spotify.com/api/token` returns 400, and `oembed` omits the artist name. Signed-in `librespot` `login5` tokens avoid developer keys completely.

## What is untested

- Live Spotify Premium OAuth sign-in (including whether Spotify accepts device-code authorization on `librespot`'s default client ID or requires PKCE with host-assisted browser redirect).
- Live `login5` token exchange against `api.spotify.com/v1/search` and `v1/tracks/{id}`.
- Live track decryption and audio streaming with a real Spotify Premium account.
- Audio output from inside a Windows AppContainer (`Banana.Addon.spotify-librespot` with only `internetClient`).

## Build and test

Needs Rust with the MSVC toolchain on Windows x64. All tests run offline.

```
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

## Releases

Push a tag matching `v<version>` (for example `v0.1.0`). `.github/workflows/release.yml` runs two separate jobs on `windows-latest` with every GitHub Action pinned to a full commit SHA and a pinned compiler in `rust-toolchain.toml`:

1. **`build` job** (read-only permissions, no secrets): runs `cargo test --locked`, builds `banana-spotify.exe` in release mode, and uploads only the executable artifact.
2. **`release` job** (protected `release-sign` GitHub Environment with required reviewer): starts from a clean checkout, downloads the built executable, stages `bin/banana-spotify.exe` and `addon.json`, writes `banana-addon.json` (failing if the tag does not match `addon.json`'s `version` or if sizes exceed Banana's 64 MiB per-file / 128 MiB total limits), signs the exact index bytes into `banana-addon.json.sig`, verifies the signature against `BANANA_ADDON_PUBLIC_KEY`, and uploads those four files as a **draft** GitHub release (`--draft`) to be published by hand.

- **Signing key format**: the `release-sign` environment secret `BANANA_ADDON_SIGNING_KEY` holds the 32-byte Ed25519 private seed encoded as either 64 hex characters or base64. The `release-sign` environment variable `BANANA_ADDON_PUBLIC_KEY` holds the matching 32-byte Ed25519 public key (64 hex characters or base64) so a mismatched secret fails the job before uploading.
- **Local dry run**: run `powershell -File scripts/make-release.ps1` (optionally with `BANANA_ADDON_SIGNING_KEY` and `BANANA_ADDON_PUBLIC_KEY` set to a throwaway test pair). Local dry runs do not pass `--require-public-key`, though `sign-index.mjs` still verifies against `BANANA_ADDON_PUBLIC_KEY` when set. Output lands in `dist/` (gitignored) and nothing is uploaded.
