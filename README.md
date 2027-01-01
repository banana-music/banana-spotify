Unofficial. Needs Spotify Premium. Your account could be limited or banned.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banana-spotify-hero-dark.png" />
  <img src="docs/assets/banana-spotify-hero-light.png" alt="Banana plus Spotify: an optional add-on that brings Spotify to Banana. Use at your own risk." width="100%" />
</picture>

An optional add-on for [Banana](https://github.com/banana-music/banana) that connects Banana to Spotify using your own Spotify Premium account. Banana works fine without it.

> [!WARNING]
> Use at your own risk. Unofficial and not endorsed by Spotify. Needs Spotify Premium. Your account could be limited or banned.

> [!NOTE]
> Early work. Tested with one Premium account so far. For some accounts Spotify refuses to play songs through this add-on, and the add-on can't fix that. See [Known problems](#known-problems).

## What it does

- Search Spotify from Banana's search bar and open Spotify tracks.
- Open Spotify artist and album pages in Banana, with top songs, albums, singles and EPs, and the albums of others an artist appears on.
- Show your Spotify liked songs in Banana's Liked songs, newest first, read only. Not tried with a real account yet.
- List your Spotify playlists, own and followed, and open one with its songs, read only. Not tried with a real account yet.
- Sign in from Banana's Settings. Banana opens a Spotify window for the add-on it installed. For a copy you put in by hand it shows Spotify's address and a code instead, and your browser opens only when you press Open link.
- Play music with your Premium account inside Banana, with play, pause, resume, stop, seek, and volume controls.
- Keep your sign-in inside the add-on's own sandboxed data folder (`BANANA_ADDON_DATA`). Signing out deletes the stored credentials and cached audio files.

## Install

These steps are for Banana on Windows x64. They are the same in a Banana for Mac that offers this add-on.

1. In Banana, open Settings (the Accounts tab), then the Add-ons group.
2. Find Spotify (unofficial) and press Install.
3. Turn it on. Newly installed add-ons start off.

To remove it, press Uninstall and then Confirm uninstall on the same card. That also deletes its data folder, including your sign-in.

## On a Mac

The add-on can also be [built](#build-and-test) for Macs with Apple silicon, from macOS 15 on. It is the same add-on, with the same risk: it needs Spotify Premium, and your account could be limited or banned.

The sound output opens when a song starts and closes after five seconds with nothing to play, so a paused song doesn't keep the Mac awake.

## Known problems

- For some accounts Spotify refuses the keys that songs need, so search and pages work but nothing plays. This is [librespot issue #1649](https://github.com/librespot-org/librespot/issues/1649), on Spotify's side. This add-on can't fix it.
- The search query, the metadata service, the liked songs list, the playlist service and the profiles are undocumented, so Spotify can break them without notice.
- The add-on plays on the system's default sound output. When another program holds that output for itself, as some sound mixers do, or there is none, nothing plays, and Banana says why. Pick another output in the settings of Windows or macOS, then press Retry.

## What has been tested

- One Premium account, on two PCs: sign-in, search, and artist and album pages.
- Playback on one of those PCs.
- On a Mac only offline: the tests, and sound with nothing but silence. No sign-in and no song yet.
- A Free account only offline. librespot ends the whole process for one. The add-on stops it from doing that, removes the sign-in and reports that it did not work.

## For developers

`addon.json` declares `["search", "resolve", "browse", "browseTracks", "account", "play", "library"]`. Of the `library` lists it answers `likes` and `playlists`, and `unsupported` for the others. `artistTracks` is answered for a `spotify:playlist:<id>` only. The wire messages are described in Banana's `docs/addons.md`.

## Current status

The `account` handler (`status`, `signIn`, `signOut`) keeps reusable `librespot` credentials strictly inside `BANANA_ADDON_DATA` (`credentials/credentials.json` and `audio/`). `signIn` reconnects stored credentials when present. Otherwise it asks Spotify for a device code with `librespot-oauth`, answers at once with `authUrl` and `userCode`, and waits for your approval in the background. `signOut` cancels a waiting sign-in, shuts down any session and deletes stored credentials and cached audio files.

Every request uses the signed-in `librespot` session's `login5` bearer token (`Session::login5().auth_token()`), so Banana needs no Spotify developer app keys. When Spotify answers 401 to a search, to song details or to the token request, the next request signs in again with the stored sign-in, at most once in 5 minutes, and a refusal then shows the account as signed out. A 401 from liked songs or playlists doesn't, because there it can mean the account may only play.

| Needed | Where it comes from |
|---|---|
| Search | The `searchTracks` query on `api-partner.spotify.com/pathfinder`, as in Spotify's own apps. If Spotify refuses that query, `api.spotify.com/v1/search`, which gives at most 10 songs. |
| Artist and album pages | Spotify's metadata service (`extended-metadata` on the session's access point), in two requests: one for the page and one for all its songs and releases. |
| The wide picture of an artist page | The `queryArtistOverview` query on `api-partner.spotify.com/pathfinder`, beside the page and only for a Banana that names `artistBanner`. A page that is ready waits at most 0.6 seconds for it and otherwise goes out without one. |
| Liked songs | The context `spotify:user:<name>:collection` from `context-resolve` on the session's access point, as librespot's `SpClient::get_context` names it, then the songs' details from the metadata service. Pages of 30. The place in the list stays in the add-on's memory; Banana gets only a random handle for it, which works again after a failed page and not after a sign-out. A next answer is followed only on `/context-resolve/v1/` and `/collection/v1/`. |
| Playlists | The account's list from `/playlist/v2/user/<name>/rootlist` and a playlist from `/playlist/v2/playlist/<id>` on the session's access point, the requests librespot's `SpClient::get_rootlist` and `SpClient::get_playlist` make, then the songs' details from the metadata service. The list comes 30 at a time and a playlist's songs 50 at a time, each next page by a random handle as for liked songs. Folders are left out, and a playlist's picture is passed on only when it is on `i.scdn.co`. |
| Names of accounts | The public profile from `/user-profile-view/v3/profile/<name>` on the session's access point, the request librespot's `SpClient::get_user_profile` makes: once for the account at a new sign-in, and once for the owner of a playlist that is opened. A playlist that Banana reads only for its picture (`coverOnly`) asks for none. For a Banana that doesn't name `coverOnly`, which can't say which it is, the add-on reads no profile at all, also not the account's own. A playlist that is ready waits at most 0.6 seconds for it. The list of playlists waits for none and asks for none. The names stay in memory. Without one, the add-on leaves the account's name out and says `Spotify` for an owner. A Banana that doesn't name `coverOnly` gets the usernames. |
| Links | The song's details from the metadata service, as for liked songs. The Web API answers this session's token with 429 from the first request. |

All seven are undocumented and can change without notice, except the Web API search. Whether Spotify gives the liked songs to a sign-in that asked only for `streaming` is not known yet; when it refuses, the add-on answers `unsupported` and playback is not touched. `src/search.rs` holds the hash that names the search query. When Spotify drops that query, the hash needs an update. The same goes for `src/banner.rs`, where only the wide picture is lost until then.

After a 429 the add-on sends nothing more to that service until the time Spotify named, or for 30 seconds. It keeps the last 32 pages in memory for 10 minutes and writes none of them to disk. Signing out empties them.

`BANANA_ADDON_FEATURES` tells the add-on which optional fields this Banana reads. Without it, credited artists, release dates, the albums of others, the wide picture, the reason a play failed, the ISRCs of songs and the names of accounts are left out. A song has its ISRC only where the add-on reads the metadata service anyway (links, pages, liked songs and playlists), never from a search.

Results map to Banana's `Track` contract: tracks without a valid 22-character base62 id, title, or artist are dropped, control characters are stripped, artwork is restricted to `https://i.scdn.co/image/<40 hex digits>`, the one form Banana downloads, duplicates are removed by id, and answers are capped at 50 tracks.

`src/playback.rs` drives a `librespot` player with the `rodio` sink and `SoftMixer`. `playback` messages report `playing`, `paused`, `ended` or `failed` with `positionMs` once a second, and carry the id of the play they belong to. Before it makes a player, `src/output.rs` tries Windows' default output with a stream that is never started, and on a Mac asks macOS who holds the output. When the output is busy (another program holds it; asked again for about a second first) or missing, the play fails with `reason` `outputBusy` or `noOutput`, for a Banana that names `playbackReason` and `outputReason`, and no player is kept, so the next play asks again. Any other problem is left to the player, which tries more formats. On a Mac `RestingSink` opens the output for a song and closes it after a while with nothing to play.

## Connections

Windows does the TLS and judges the certificates (`native-tls`), so the add-on works behind a virus scanner or a work network that reads HTTPS, as long as Windows trusts its certificate.

On a Mac the add-on does the TLS itself (`rustls`) and knows the certificates of Mozilla's list, which are built in. What macOS has for this needs the service that keeps the user's passwords, and Banana's sandbox keeps an add-on away from it. A certificate that a virus scanner or a work network has added to the Mac is unknown to the add-on, so it cannot connect there.

Banana passes the proxy it goes through as `HTTPS_PROXY`. The web requests use it. On Windows `librespot` uses it too, for a plain `http://` proxy without a password. Spotify's own connection for the account and playback isn't HTTPS, so some proxies refuse it. Then the add-on connects once more without the proxy. On a Mac `librespot` never uses the proxy, because its proxy code checks certificates with an old TLS library that has known flaws, so the add-on can't connect on a network that only lets traffic out through a proxy.

## Spike findings (2026-12-21)

- `librespot 0.8.0` from crates.io does not compile on a fresh lockfile (`vergen 9.1.0` and `vergen-lib` mismatch). Pinned `librespot` `dev` at commit `15e02e86c72d96dd39d548e3749f00abe39ffdde` compiles cleanly on Windows x64 (Rust 1.97.1) using only `librespot-core`, `librespot-oauth`, and `librespot-playback` with `rustls-tls-webpki-roots` (since replaced, see Connections) and `rodio-backend`, and without Connect or discovery crates.
- Normal-process Windows audio works with `rodio 0.21.1` on `cpal 0.16.0` / WASAPI (tested with a 120 ms 440 Hz tone). Inside an AppContainer, `cpal 0.16.0` as released ends the process when the sound thread starts, so `vendor/cpal` carries a one-line fix (see `vendor/README.md`).
- Anonymous Spotify web tokens are blocked (`open.spotify.com/get_access_token` returns 403, `open.spotify.com/api/token` returns 400, and `oembed` omits the artist name). Signed-in `librespot` `login5` tokens avoid developer keys.

## Build and test

Building requires Rust (`rust-toolchain.toml` pins 1.97.1), with the MSVC toolchain on Windows x64 or Apple's command line tools on a Mac with Apple silicon. The release tools need Node.js 22. All tests run offline.

```
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
node --test tools/release-tools.test.mjs
```

On a Mac, this builds the program for macOS as a release does. The script checks that it starts and needs nothing that macOS doesn't have:

```
bash scripts/build-macos.sh
```

## Releases

Pushing a tag matching `v<version>` (for example `v0.1.0`) runs `.github/workflows/release.yml` as three jobs, with every GitHub Action pinned to a full commit SHA and the compiler pinned in `rust-toolchain.toml`.

1. The `build` job runs on `windows-latest` with read-only permissions and no secrets. It executes `cargo test --locked`, builds `banana-spotify.exe` in release mode, and uploads only the executable artifact.
2. The `build-macos` job does the same on `macos-15`. `scripts/build-macos.sh` builds and checks `banana-spotify-macos`.
3. The `release` job runs on `windows-latest` in the protected `release-sign` GitHub Environment, and only when both builds passed. It downloads the programs, stages them with `addon.json`, writes a file list for each system (failing on tag/version mismatch or if sizes exceed 64 MiB per file or 128 MiB total), signs the exact bytes of each list with Ed25519 into its `.sig`, verifies the signatures against `BANANA_ADDON_PUBLIC_KEY`, and uploads those eight files plus `THIRD-PARTY-LICENSES.txt` as a draft GitHub release to be published by hand. Banana reads only the files its list names.

| | Windows | macOS |
|---|---|---|
| File list | `banana-addon.json` | `banana-addon-macos.json` |
| Signature | `banana-addon.json.sig` | `banana-addon-macos.json.sig` |
| Manifest, installed as `addon.json` | `addon.json` | `addon-macos.json` |
| Program | `banana-spotify.exe`, installed as `bin/banana-spotify.exe` | `banana-spotify-macos`, installed as `bin/banana-spotify` |

`addon-macos.json` is made from `addon.json` during the release. Only the path of the program differs, so `addon.json` is the one manifest to edit.

The `release-sign` secret `BANANA_ADDON_SIGNING_KEY` holds the 32-byte Ed25519 private seed encoded as 64 hex characters or base64. The `release-sign` variable `BANANA_ADDON_PUBLIC_KEY` holds the matching 32-byte Ed25519 public key in the same format so a mismatched secret fails the job before uploading.

For a local dry run of the Windows files, execute `powershell -File scripts/make-release.ps1` (optionally with `BANANA_ADDON_SIGNING_KEY` and `BANANA_ADDON_PUBLIC_KEY` set to a throwaway test pair). Local dry runs do not pass `--require-public-key`, though `sign-index.mjs` still verifies against `BANANA_ADDON_PUBLIC_KEY` when set. Output lands in `dist/` (gitignored) and nothing is uploaded.

## Licences

[THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt) lists every crate built into the program for Windows or the one for macOS, with its licence text. Each release carries a copy. After a change to `Cargo.lock`, write it again:

```
cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc > target/windows.json
cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin > target/macos.json
node tools/third-party-licenses.mjs target/windows.json target/macos.json THIRD-PARTY-LICENSES.txt
```

CI and the release build fail when the file is out of date.
