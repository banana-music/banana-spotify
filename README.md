Unofficial. Needs Spotify Premium. Your account could be limited or banned.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banana-spotify-hero-dark.png" />
  <img src="docs/assets/banana-spotify-hero-light.png" alt="Banana plus Spotify: an optional add-on that brings Spotify to Banana. Use at your own risk." width="100%" />
</picture>

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify using your own Spotify Premium account. Banana works fine without it.

> [!WARNING]
> Use at your own risk. Unofficial and not endorsed by Spotify. Needs Spotify Premium. Your account could be limited or banned.

> [!NOTE]
> Early work. Search, artist and album pages, track lookup, sign-in and playback are built and tested offline, not yet with a real Premium account. It needs a Banana build with add-on sign-in and playback. No release has been published yet.

## What it does

- Search Spotify from Banana's search bar and open Spotify tracks.
- Open Spotify artist and album pages in Banana, with top songs, albums, singles and EPs, and the albums of others an artist appears on.
- Sign in from Banana's Settings. Banana opens a Spotify window for the add-on it installed. For a copy you put in by hand it shows Spotify's address and a code instead, and your browser opens only when you press Open link.
- Play music with your Premium account inside Banana, with play, pause, resume, stop, seek, and volume controls.
- Keep your sign-in inside the add-on's own sandboxed data folder (`BANANA_ADDON_DATA`). Signing out deletes the stored credentials and cached audio files.

## Install

Once a release is published:

1. In Banana, open Settings (the Accounts tab), then the Add-ons group.
2. Find Spotify (unofficial) and press Install.
3. Turn it on. Newly installed add-ons start off.

Before a release is published, the card shows Not installed with Install, and "Not published yet." appears only after you press Install. To remove it after installing, press Uninstall and then Confirm uninstall on the same card; that also deletes its data folder, including your sign-in.

## For developers

`addon.json` declares `["search", "resolve", "browse", "account", "play"]`. The wire messages are described in Banana's `docs/addons.md`.

## Current status

The `account` handler (`status`, `signIn`, `signOut`) keeps reusable `librespot` credentials strictly inside `BANANA_ADDON_DATA` (`credentials/credentials.json` and `audio/`). `signIn` reconnects stored credentials when present. Otherwise it asks Spotify for a device code with `librespot-oauth`, answers at once with `authUrl` and `userCode`, and waits for your approval in the background. `signOut` cancels a waiting sign-in, shuts down any session and deletes stored credentials and cached audio files.

Every request uses the signed-in `librespot` session's `login5` bearer token (`Session::login5().auth_token()`), so Banana needs no Spotify developer app keys.

| Needed | Where it comes from |
|---|---|
| Search | The `searchTracks` query on `api-partner.spotify.com/pathfinder`, as in Spotify's own apps. If Spotify refuses that query, `api.spotify.com/v1/search`, which gives at most 10 songs. |
| Artist and album pages | Spotify's metadata service (`extended-metadata` on the session's access point), in two requests: one for the page and one for all its songs and releases. |
| Links | `api.spotify.com/v1/tracks/{id}` |

The first two are undocumented and can change without notice. `src/search.rs` holds the hash that names the search query. When Spotify drops that query, the hash needs an update.

After a 429 the add-on sends nothing more to that service until the time Spotify named, or for 30 seconds. It keeps the last 32 pages in memory for 10 minutes and writes none of them to disk. Signing out empties them.

`BANANA_ADDON_FEATURES` tells the add-on which optional fields this Banana reads. Without it, credited artists, release dates and the albums of others are left out.

Results map to Banana's `Track` contract: tracks without a valid 22-character base62 id, title, or artist are dropped, control characters are stripped, artwork is restricted to `https://i.scdn.co` or `https://mosaic.scdn.co`, duplicates are removed by id, and answers are capped at 50 tracks.

`src/playback.rs` drives a `librespot` player with the `rodio` sink and `SoftMixer`. `playback` messages report `playing`, `paused`, `ended` or `failed` with `positionMs` once a second, and carry the id of the play they belong to.

## Spike findings (2026-12-21)

- `librespot 0.8.0` from crates.io does not compile on a fresh lockfile (`vergen 9.1.0` and `vergen-lib` mismatch). Pinned `librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64 (Rust 1.97.1) using only `librespot-core`, `librespot-oauth`, and `librespot-playback` with `rustls-tls-webpki-roots` and `rodio-backend`, and without Connect or discovery crates.
- Normal-process Windows audio works with `rodio 0.21.1` on `cpal 0.16.0` / WASAPI (tested with a 120 ms 440 Hz tone). Inside an AppContainer, `cpal 0.16.0` as released ends the process when the sound thread starts, so `vendor/cpal` carries a one-line fix (see `vendor/README.md`).
- Anonymous Spotify web tokens are blocked (`open.spotify.com/get_access_token` returns 403, `open.spotify.com/api/token` returns 400, and `oembed` omits the artist name). Signed-in `librespot` `login5` tokens avoid developer keys.

## What is untested

- Live Spotify Premium sign-in, including whether Spotify accepts device codes for `librespot`'s default client id. If it does not, sign-in needs a different flow.
- Live `login5` token exchange, and whether each service in the table above answers this add-on.
- Artist and album pages with real data. The tests use answers made by hand from librespot's message definitions.
- What happens with a Free account. librespot ends the whole process for one. The add-on stops it from doing that, removes the sign-in and reports that it did not work. That is tested offline only.
- Live track decryption and audio streaming with a real Spotify Premium account.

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
