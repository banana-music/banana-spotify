Using this code to connect to Spotify is probably forbidden by them and can get your account limited or banned. Needs Spotify Premium. Use at your own risk.

# Banana Spotify add-on (unofficial)

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify through `librespot` using your own Spotify Premium account. It is unofficial, not endorsed by Spotify, and stays off until you turn it on in Banana's Settings.

It searches Spotify, signs you in from Banana's Settings and plays through your computer's audio. It needs a Banana build with add-on sign-in and playback.

## What it does

- **Sign in**: Banana asks the add-on to sign in. The add-on asks Spotify for a device code, and Settings shows the address and code. The browser opens only when you press Open link. Credentials are stored inside `BANANA_ADDON_DATA` (`credentials/credentials.json`), and Sign out removes them and the audio cache.
- **Search and resolve**: uses the signed-in `librespot` session's `login5` token against `api.spotify.com/v1/search?type=track` and `api.spotify.com/v1/tracks/{id}`, with no Spotify developer keys. Tracks without a valid id, title or artist are dropped, control characters are removed, artwork is limited to `https://i.scdn.co` and `https://mosaic.scdn.co`, and results are capped at 50.
- **Playback**: `play`, `pause`, `resume`, `stop`, `seek` and `volume` drive a `librespot` player with the `rodio` sink. `playback` messages report `playing`, `paused`, `ended` or `failed` with the position once a second. Every message carries the id of the play it belongs to.

## Phase 1 spike findings (2026-12-21)

- **crates.io `librespot 0.8.0` does not compile on a fresh lockfile** (`vergen 9.1.0` / `vergen-lib` mismatch). Pinned `librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64 (Rust 1.97.1) using only `librespot-core`, `librespot-oauth`, and `librespot-playback` (`rustls-tls-webpki-roots`, `rodio-backend`, no Connect or discovery crates).
- **Normal-process Windows audio works**: `rodio 0.21.1` on `cpal 0.16.0` / WASAPI played a 120 ms 440 Hz tone cleanly.
- **Anonymous Spotify web tokens are blocked**: `open.spotify.com/get_access_token` returns 403, `open.spotify.com/api/token` returns 400, and `oembed` omits the artist name. Signed-in `librespot` `login5` tokens avoid developer keys completely.

## What is untested

- Live Spotify Premium sign-in, including whether Spotify accepts device codes for `librespot`'s default client ID. If it does not, Sign in shows that it did not work, and a different flow is needed.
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
