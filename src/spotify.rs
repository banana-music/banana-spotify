//! Spotify session management under `BANANA_ADDON_DATA`, `login5` token retrieval, the requests for search, artist and
//! album pages and links, track link parsing, and `librespot` backend checks.
//!
//! All credentials and audio cache files stay strictly inside `BANANA_ADDON_DATA`. No password,
//! access token, or secret is ever logged or written outside that directory.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::SessionConfig;
use librespot_core::error::{Error as LibrespotError, ErrorKind};
use librespot_core::session::Session;
use librespot_oauth::DeviceAuthClientBuilder;
use librespot_playback::audio_backend;
use serde::Deserialize;
use tokio::task::JoinHandle;
use url::Url;

use crate::free_account;
use crate::library;
use crate::memory::{KeptPlaylist, Memory, Page, Service};
use crate::pages;
use crate::playlists;
use crate::protocol::{
    Credit, ErrorCode, HomeRow, MAX_CREDITS, MAX_HOME_PICKS, MAX_QUERY_BYTES, MAX_TRACKS,
    MAX_URL_BYTES, Release, ReleaseKind, Track, is_sign_in_url, is_user_code,
};
use crate::search;

/// Environment variable set by Banana pointing to this add-on's writable AppContainer directory.
pub const DATA_DIR_ENV: &str = "BANANA_ADDON_DATA";
const CREDENTIALS_SUBDIR: &str = "credentials";
const AUDIO_SUBDIR: &str = "audio";
const TEMP_SUBDIR: &str = "temp";
const CREDENTIALS_FILE: &str = "credentials.json";
const SPOTIFY_ID_LEN: usize = 22;
const MAX_FIELD_BYTES: usize = 512;
const MAX_DURATION_MS: u64 = 86_400_000;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for Spotify to say what kind of account a new session has. It says so right after the sign-in. When
/// it stays silent the session is used, and [`SpotifyRuntime::status`] still hears of it later.
const ACCOUNT_KIND_TIMEOUT: Duration = Duration::from_secs(3);
const ACCOUNT_KIND_CHECK: Duration = Duration::from_millis(50);
const MAX_AUDIO_CACHE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
/// The most songs the Web API gives for one search.
const WEB_API_SEARCH_LIMIT: &str = "10";
/// How often an answer without any result is asked for again.
const HOLLOW_RETRIES: usize = 2;
const HOLLOW_WAIT: Duration = Duration::from_millis(250);
/// The client token helps but is not needed, so it may not hold up a request for long.
const CLIENT_TOKEN_TIMEOUT: Duration = Duration::from_secs(3);
const JSON: &str = "application/json";
const PROTOBUF: &str = "application/x-protobuf";
const OAUTH_SCOPES: [&str; 1] = ["streaming"];

/// Structured failure returned by Spotify runtime and API calls, ready to map to `AddonMessage::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpotifyFailure {
    pub code: ErrorCode,
    pub retry_after_ms: Option<u64>,
}

impl SpotifyFailure {
    pub const fn offline() -> Self {
        Self {
            code: ErrorCode::Offline,
            retry_after_ms: None,
        }
    }

    pub const fn rate_limited(retry_after_ms: Option<u64>) -> Self {
        Self {
            code: ErrorCode::RateLimited,
            retry_after_ms,
        }
    }

    pub const fn not_found() -> Self {
        Self {
            code: ErrorCode::NotFound,
            retry_after_ms: None,
        }
    }

    pub const fn unsupported() -> Self {
        Self {
            code: ErrorCode::Unsupported,
            retry_after_ms: None,
        }
    }

    pub const fn failed() -> Self {
        Self {
            code: ErrorCode::Failed,
            retry_after_ms: None,
        }
    }

    pub const fn signed_out() -> Self {
        Self {
            code: ErrorCode::SignedOut,
            retry_after_ms: None,
        }
    }

    fn from_librespot(error: &LibrespotError) -> Self {
        match error.kind {
            ErrorKind::Unavailable | ErrorKind::DeadlineExceeded => Self::offline(),
            ErrorKind::ResourceExhausted => Self::rate_limited(None),
            _ => Self::failed(),
        }
    }
}

/// Paths owned by this add-on inside `BANANA_ADDON_DATA`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddonPaths {
    pub root: PathBuf,
    pub credentials_dir: PathBuf,
    pub audio_dir: PathBuf,
    /// Where `librespot` writes each song while it downloads. Its default, `std::env::temp_dir()`, does not exist inside
    /// Banana's sandbox: Windows builds an AppContainer's temp path from `LOCALAPPDATA`, which Banana sets to the
    /// container's own folder, so the path names that folder twice.
    pub temp_dir: PathBuf,
}

impl AddonPaths {
    /// Builds paths from a given absolute root directory.
    pub fn new(root: PathBuf) -> io::Result<Self> {
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "BANANA_ADDON_DATA must be an absolute path",
            ));
        }
        Ok(Self {
            credentials_dir: root.join(CREDENTIALS_SUBDIR),
            audio_dir: root.join(AUDIO_SUBDIR),
            temp_dir: root.join(TEMP_SUBDIR),
            root,
        })
    }

    /// The session settings for this add-on: `librespot`'s defaults with the temp folder inside `BANANA_ADDON_DATA`.
    pub fn session_config(&self) -> SessionConfig {
        SessionConfig {
            tmp_dir: self.temp_dir.clone(),
            ..SessionConfig::default()
        }
    }

    /// Reads `BANANA_ADDON_DATA` from the process environment, if set and absolute.
    pub fn from_env() -> Option<Self> {
        let dir = std::env::var_os(DATA_DIR_ENV)?;
        Self::new(PathBuf::from(dir)).ok()
    }

    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.credentials_dir)?;
        fs::create_dir_all(&self.audio_dir)?;
        fs::create_dir_all(&self.temp_dir)?;
        Ok(())
    }

    /// Builds a `librespot` cache rooted strictly inside `BANANA_ADDON_DATA` with a bounded audio
    /// cache size (128 MiB).
    pub fn librespot_cache(&self) -> io::Result<Cache> {
        self.ensure_dirs()?;
        Cache::new(
            Some(self.credentials_dir.clone()),
            None,
            Some(self.audio_dir.clone()),
            Some(MAX_AUDIO_CACHE_BYTES),
        )
        .map_err(|_| io::Error::other("librespot cache init failed"))
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.credentials_dir.join(CREDENTIALS_FILE)
    }
}

/// Offline-safe handle for checking and clearing cached `librespot` credentials.
#[derive(Clone, Debug)]
pub struct AccountStore {
    paths: Option<AddonPaths>,
}

impl AccountStore {
    pub fn from_env() -> Self {
        Self {
            paths: AddonPaths::from_env(),
        }
    }

    pub fn with_paths(paths: AddonPaths) -> Self {
        Self { paths: Some(paths) }
    }

    pub fn paths(&self) -> Option<&AddonPaths> {
        self.paths.as_ref()
    }

    /// Reads reusable `librespot` credentials from `BANANA_ADDON_DATA`, if present.
    pub fn load_credentials(&self) -> Option<Credentials> {
        let paths = self.paths.as_ref()?;
        if !paths.credentials_file().is_file() {
            return None;
        }
        let cache = paths.librespot_cache().ok()?;
        cache.credentials()
    }

    /// Reads whether reusable `librespot` credentials exist in `BANANA_ADDON_DATA` and returns the
    /// sanitized username when present.
    pub fn cached_username(&self) -> Option<String> {
        let creds = self.load_credentials()?;
        sanitize_display(creds.username.as_deref()?)
    }

    /// Removes stored `librespot` credentials, cached audio files and half-downloaded songs from `BANANA_ADDON_DATA`.
    pub fn clear_credentials(&self) -> io::Result<()> {
        let Some(paths) = &self.paths else {
            return Ok(());
        };
        let file = paths.credentials_file();
        if file.exists() {
            remove_file_if_present(&file)?;
        }
        for dir in [&paths.audio_dir, &paths.temp_dir] {
            if dir.is_dir() {
                remove_dir_contents(dir)?;
            }
        }
        Ok(())
    }
}

fn remove_dir_contents(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            remove_file_if_present(&path)?;
        }
    }
    Ok(())
}

fn sanitize_display(raw: &str) -> Option<String> {
    let cleaned = clean_text(raw)?;
    Some(cleaned.chars().take(60).collect())
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Checks whether the `rodio` local audio backend is compiled into `librespot-playback`.
pub fn audio_backend_available() -> bool {
    audio_backend::find(Some("rodio".to_owned())).is_some()
}

/// Extracts a 22-character base62 Spotify track id from either a `spotify:track:<id>` URI or an
/// `https://open.spotify.com/track/<id>` link (with optional locale prefix like `/intl-en/` and
/// query/fragment stripped). Playlists, albums, artists, and other hosts return `None`.
pub fn parse_track_id(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() || raw.len() > MAX_URL_BYTES || raw.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some(id) = raw.strip_prefix("spotify:track:") {
        return is_base62_id(id).then(|| id.to_owned());
    }
    let with_scheme = match raw.find("://") {
        Some(at) => {
            let scheme = raw[..at].to_ascii_lowercase();
            if scheme != "https" && scheme != "http" {
                return None;
            }
            format!("{scheme}{}", &raw[at..])
        }
        None => format!("https://{raw}"),
    };
    let url = Url::parse(&with_scheme).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "open.spotify.com" {
        return None;
    }
    let parts: Vec<&str> = url
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let id = match parts.as_slice() {
        ["track", id] => *id,
        [locale, "track", id] if locale.starts_with("intl-") => *id,
        _ => return None,
    };
    is_base62_id(id).then(|| id.to_owned())
}

/// The id in `spotify:<kind>:<id>`, or `None` for anything else.
pub(crate) fn base62_of<'a>(uri: &'a str, kind: &str) -> Option<&'a str> {
    let id = uri
        .strip_prefix("spotify:")?
        .strip_prefix(kind)?
        .strip_prefix(':')?;
    is_base62_id(id).then_some(id)
}

fn is_base62_id(value: &str) -> bool {
    value.len() == SPOTIFY_ID_LEN && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Minimal HTTP response used by `SpotifyClient` so tests can run completely offline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

/// One request: a `GET`, or a `POST` when it has a body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    pub body: Option<Vec<u8>>,
    /// The type of the body and of the answer.
    pub content_type: &'static str,
}

/// What a request needs from the signed-in session. Holds secrets, so it is never printed.
#[derive(Clone, Default)]
pub struct Access {
    pub bearer_token: String,
    pub client_token: Option<String>,
    /// Where the metadata service of this session is.
    pub base_url: String,
    /// The listener's country as two capital letters, or empty when the session does not know it yet.
    pub country: String,
}

/// Transport abstraction for requests to Spotify.
pub trait SpotifyHttp {
    fn send(&self, request: &HttpRequest, access: &Access) -> Result<HttpResponse, SpotifyFailure>;
}

/// Live `reqwest` HTTP transport bound to a `tokio` runtime handle, restricted to HTTPS on Spotify's own hosts with a
/// 10-second timeout and 4 MiB response cap.
#[derive(Clone)]
pub struct RealSpotifyHttp {
    client: reqwest::Client,
    handle: tokio::runtime::Handle,
}

impl RealSpotifyHttp {
    pub fn new(handle: tokio::runtime::Handle) -> Result<Self, SpotifyFailure> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| SpotifyFailure::failed())?;
        Ok(Self { client, handle })
    }
}

/// `url` when it is HTTPS on a `spotify.com` host. The tokens go nowhere else.
fn spotify_url(url: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    let ours = parsed.scheme() == "https"
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed
            .host_str()
            .is_some_and(|host| host.ends_with(".spotify.com"));
    ours.then_some(parsed)
}

impl SpotifyHttp for RealSpotifyHttp {
    fn send(&self, request: &HttpRequest, access: &Access) -> Result<HttpResponse, SpotifyFailure> {
        let url = spotify_url(&request.url).ok_or_else(SpotifyFailure::unsupported)?;
        let mut builder = match &request.body {
            Some(body) => self
                .client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, request.content_type)
                .body(body.clone()),
            None => self.client.get(url),
        }
        .bearer_auth(&access.bearer_token)
        .header(reqwest::header::ACCEPT, request.content_type);
        if let Some(token) = &access.client_token {
            builder = builder.header("client-token", token);
        }
        self.handle.block_on(async {
            let mut response = builder.send().await.map_err(|err| {
                if err.is_connect() || err.is_timeout() {
                    SpotifyFailure::offline()
                } else {
                    SpotifyFailure::failed()
                }
            })?;

            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);

            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|err| {
                if err.is_timeout() {
                    SpotifyFailure::offline()
                } else {
                    SpotifyFailure::failed()
                }
            })? {
                if body.len().saturating_add(chunk.len()) > MAX_HTTP_BODY_BYTES {
                    return Err(SpotifyFailure::failed());
                }
                body.extend_from_slice(&chunk);
            }

            Ok(HttpResponse {
                status,
                retry_after,
                body,
            })
        })
    }
}

/// Asks Spotify and maps its answers. Parameterized by `SpotifyHttp` so all of it can be tested offline.
#[derive(Clone)]
pub struct SpotifyClient<H> {
    http: H,
    memory: Arc<Memory>,
}

impl<H: SpotifyHttp> SpotifyClient<H> {
    pub fn new(http: H) -> Self {
        Self {
            http,
            memory: Arc::default(),
        }
    }

    /// Sends one request, unless the service said to wait. Nothing is sent again on its own after a 429.
    fn ask(
        &self,
        service: Service,
        request: &HttpRequest,
        access: &Access,
    ) -> Result<HttpResponse, SpotifyFailure> {
        self.memory.may_ask(service, Instant::now())?;
        let response = self.http.send(request, access)?;
        if response.status == 429 {
            let wait = parse_retry_after_ms(response.retry_after.as_deref());
            return Err(self.memory.limited(service, wait, Instant::now()));
        }
        Ok(response)
    }

    /// One call for the account's own listening, through the Web API with the sign-in's token: a 200 gives its body, a
    /// refused right (401, 403) is `unsupported` and a wait is `rateLimited`. Nothing is asked again on its own.
    fn history_call(
        &self,
        call: &str,
        url: &str,
        access: &Access,
    ) -> Result<Vec<u8>, SpotifyFailure> {
        let response = match self.ask(Service::WebApi, &json_get(url.to_owned()), access) {
            Ok(response) => response,
            Err(failure) => {
                let waited = failure.code == ErrorCode::RateLimited;
                note_history(
                    call,
                    if waited { 429 } else { 0 },
                    if waited { "wait" } else { "no-answer" },
                );
                return Err(failure);
            }
        };
        note_history(
            call,
            response.status,
            history_reason(response.status, &response.body),
        );
        match response.status {
            200 => Ok(response.body),
            401 | 403 => Err(SpotifyFailure::unsupported()),
            404 => Err(SpotifyFailure::not_found()),
            _ => Err(SpotifyFailure::failed()),
        }
    }

    /// Recently played for Banana's Home: the songs the account played lately, and a row of the albums and playlists they
    /// were played from. A playlist is read for its name and picture, the first few of them only; one that can't be read is
    /// left out of the row.
    pub fn recent(&self, access: &Access) -> Result<(Vec<Track>, Vec<HomeRow>), SpotifyFailure> {
        let body = self.history_call(
            "recent",
            "https://api.spotify.com/v1/me/player/recently-played?limit=50",
            access,
        )?;
        let (tracks, from) = parse_recent_response(&body)?;
        let mut collections = Vec::new();
        let mut read = 0;
        for place in from {
            match place {
                PlayedFrom::Album(release) => collections.push(*release),
                PlayedFrom::Playlist(uri) if read < MAX_PLAYED_PLAYLISTS => {
                    read += 1;
                    let Some(path) = playlists::playlist_path(&uri) else {
                        continue;
                    };
                    let found = self
                        .playlist_service(&path, access)
                        .and_then(|body| playlists::parse_playlist(&body, &uri));
                    if let Ok(found) = found {
                        collections.push(found.release);
                    }
                }
                PlayedFrom::Playlist(_) => {}
            }
        }
        collections.truncate(MAX_HOME_PICKS);
        let rows = if collections.is_empty() {
            Vec::new()
        } else {
            vec![HomeRow {
                title: PLAYED_FROM_TITLE.to_owned(),
                collections,
            }]
        };
        Ok((tracks, rows))
    }

    /// Most played for Banana's Home: the songs the account played most over about the last six months.
    pub fn top(&self, access: &Access) -> Result<Vec<Track>, SpotifyFailure> {
        let body = self.history_call(
            "top",
            "https://api.spotify.com/v1/me/top/tracks?limit=50&time_range=medium_term",
            access,
        )?;
        parse_top_response(&body)
    }

    /// Searches songs the way Spotify's apps do, and through the Web API when Spotify does not take that query.
    pub fn search(&self, query: &str, access: &Access) -> Result<Vec<Track>, SpotifyFailure> {
        let trimmed = validate_query(query)?;
        if !self.memory.search_refused(Instant::now()) {
            let request = HttpRequest {
                url: search::PATHFINDER_URL.to_owned(),
                body: Some(search::request_body(trimmed)),
                content_type: JSON,
            };
            for attempt in 0..=HOLLOW_RETRIES {
                if attempt > 0 {
                    thread::sleep(HOLLOW_WAIT);
                }
                let response = self.ask(Service::Search, &request, access)?;
                match response.status {
                    200 => {
                        if let Some(tracks) = search::parse(&response.body)? {
                            return Ok(tracks);
                        }
                    }
                    400 | 403 | 404 | 412 => {
                        self.memory.refuse_search(Instant::now());
                        break;
                    }
                    _ => return Err(SpotifyFailure::failed()),
                }
            }
        }
        self.search_web_api(trimmed, access)
    }

    fn search_web_api(&self, query: &str, access: &Access) -> Result<Vec<Track>, SpotifyFailure> {
        let url = Url::parse_with_params(
            "https://api.spotify.com/v1/search",
            [
                ("type", "track"),
                ("q", query),
                ("limit", WEB_API_SEARCH_LIMIT),
            ],
        )
        .map_err(|_| SpotifyFailure::failed())?;
        let response = self.ask(Service::WebApi, &json_get(url.into()), access)?;
        match response.status {
            200 => parse_search_response(&response.body),
            404 => Err(SpotifyFailure::not_found()),
            _ => Err(SpotifyFailure::failed()),
        }
    }

    /// The song a Spotify link names, from the metadata service, like liked songs. The Web API answers this session's
    /// token with 429 from the first request. A song that did not come, or that cannot play in the listener's country,
    /// is `notFound`.
    pub fn resolve(&self, input: &str, access: &Access) -> Result<Vec<Track>, SpotifyFailure> {
        let track_id = parse_track_id(input).ok_or_else(SpotifyFailure::unsupported)?;
        let songs = self.songs(&[format!("spotify:track:{track_id}")], access)?;
        if songs.is_empty() {
            return Err(SpotifyFailure::not_found());
        }
        Ok(songs)
    }

    /// The page of `spotify:artist:<id>` or `spotify:album:<id>`: one request for the page itself, and one for all its
    /// songs and releases together. `account` is [`Memory::account`] from when the page was asked for.
    pub fn page(&self, uri: &str, account: u64, access: &Access) -> Result<Page, SpotifyFailure> {
        if let Some(page) = self.memory.page(uri, Instant::now()) {
            return Ok(page);
        }
        let outline = pages::outline(uri, &self.metadata(&[uri.to_owned()], access)?, access)?;
        let wanted = outline.wanted();
        let details = if wanted.is_empty() {
            pages::Answers::default()
        } else {
            self.metadata(&wanted, access)?
        };
        let page = outline.fill(&details, access);
        self.memory.keep(account, uri, &page, Instant::now());
        Ok(page)
    }

    /// One page of the account's liked songs, the handle of the page after it, and whether the list goes on past what the
    /// add-on can reach. `cursor` is the `next` of the page before, or none for the first; `account` is
    /// [`Memory::account`]. A handle works again after a failure, and none from before a sign-out does.
    pub fn likes(
        &self,
        cursor: Option<&str>,
        account: u64,
        username: &str,
        access: &Access,
    ) -> Result<(Vec<Track>, Option<String>, bool), SpotifyFailure> {
        let (path, skip) = match cursor {
            None => (
                library::first_path(username).ok_or_else(SpotifyFailure::failed)?,
                0,
            ),
            // A handle that names nothing was made up, pushed out by newer ones or made before a sign-out. That is not a
            // sign-out now: the answer is `notFound`, and Banana starts the list again.
            Some(handle) => {
                let place = library::is_handle(handle)
                    .then(|| self.memory.cursor(handle))
                    .flatten()
                    .filter(|place| place.account == account)
                    .ok_or_else(SpotifyFailure::not_found)?;
                (place.path, place.skip)
            }
        };
        // The first page reads the list again; the pages after it come from the answer kept then, while it is young.
        let kept = cursor.and_then(|_| self.memory.kept_likes(&path, Instant::now()));
        let listing = match kept {
            Some(listing) => listing,
            None => {
                let listing = Arc::new(self.likes_answer(&path, cursor.is_none(), access)?);
                self.memory
                    .keep_likes(account, &path, Arc::clone(&listing), Instant::now());
                listing
            }
        };
        let (uris, next, unreachable) = library::cut(&listing, account, &path, skip);
        // The place stays here; Banana gets a handle for it. Without one the list cannot go on, and says so.
        let (next, unreachable) = match next.map(|place| self.memory.hand_out(place)) {
            Some(Some(handle)) => (Some(handle), unreachable),
            Some(None) => (None, true),
            None => (None, unreachable),
        };
        let tracks = if uris.is_empty() {
            Vec::new()
        } else {
            pages::liked(&uris, &self.metadata(&uris, access)?, access)
        };
        Ok((tracks, next, unreachable))
    }

    /// One answer of the account's liked songs, at `path`.
    fn likes_answer(
        &self,
        path: &str,
        first: bool,
        access: &Access,
    ) -> Result<library::Listing, SpotifyFailure> {
        let url = Url::parse(&access.base_url)
            .and_then(|base| base.join(path))
            .map_err(|_| SpotifyFailure::failed())?;
        let response = self.ask(Service::Metadata, &json_get(url.into()), access)?;
        match response.status {
            200 => library::parse(&response.body),
            // An account that never liked a song may have no list at all.
            404 if first => Ok(library::Listing::default()),
            // A next answer that is gone: the list ends here, and says it is not whole.
            404 => Ok(library::Listing {
                unreachable: true,
                ..library::Listing::default()
            }),
            // The session may play but not read the account's library.
            401 | 403 => Err(SpotifyFailure::unsupported()),
            _ => Err(SpotifyFailure::failed()),
        }
    }

    /// The place a handle names, when it is one of this sign-in's and `fits` its path. A handle that does not is answered
    /// `notFound`, as for liked songs, and Banana starts the list again.
    fn place(
        &self,
        handle: &str,
        account: u64,
        fits: impl Fn(&str) -> bool,
    ) -> Result<library::Cursor, SpotifyFailure> {
        library::is_handle(handle)
            .then(|| self.memory.cursor(handle))
            .flatten()
            .filter(|place| place.account == account && fits(&place.path))
            .ok_or_else(SpotifyFailure::not_found)
    }

    /// One `GET` on the playlist service. 404 is `notFound`; 401 and 403 mean the session may play but not read the
    /// account's library.
    fn playlist_service(&self, path: &str, access: &Access) -> Result<Vec<u8>, SpotifyFailure> {
        let url = Url::parse(&access.base_url)
            .and_then(|base| base.join(path))
            .map_err(|_| SpotifyFailure::failed())?;
        // The answer is read as protobuf, so it is asked for as protobuf, as librespot asks for playlists.
        let request = HttpRequest {
            url: url.into(),
            body: None,
            content_type: PROTOBUF,
        };
        // The test build notes which list it was, the answer's number and its kind: never the path, a name or an id.
        let call = if path.contains("/rootlist") {
            "rootlist"
        } else {
            "playlist"
        };
        let response = match self.ask(Service::Metadata, &request, access) {
            Ok(response) => response,
            Err(failure) => {
                note_history(call, 0, "no-answer");
                return Err(failure);
            }
        };
        note_history(call, response.status, body_kind(&response.body));
        match response.status {
            200 => Ok(response.body),
            404 => Err(SpotifyFailure::not_found()),
            401 | 403 => Err(SpotifyFailure::unsupported()),
            _ => Err(SpotifyFailure::failed()),
        }
    }

    /// One page of the account's playlists, own and followed, in the account's order, and the handle of the page after.
    pub fn playlists(
        &self,
        cursor: Option<&str>,
        account: u64,
        username: &str,
        access: &Access,
    ) -> Result<(Vec<Release>, Option<String>, bool), SpotifyFailure> {
        let path = match cursor {
            None => playlists::rootlist_path(username, 0).ok_or_else(SpotifyFailure::failed)?,
            Some(handle) => {
                self.place(handle, account, |path| {
                    playlists::rootlist_from(path)
                        .and_then(|from| playlists::rootlist_path(username, from))
                        .as_deref()
                        == Some(path)
                })?
                .path
            }
        };
        let from = playlists::rootlist_from(&path).ok_or_else(SpotifyFailure::failed)?;
        let list = playlists::parse_rootlist(&self.playlist_service(&path, access)?, from)?;
        let mut incomplete = list.incomplete;
        let next = match list.next {
            Some(from) => {
                let path =
                    playlists::rootlist_path(username, from).ok_or_else(SpotifyFailure::failed)?;
                let handle = self.memory.hand_out(library::Cursor {
                    account,
                    skip: 0,
                    path,
                });
                incomplete |= handle.is_none();
                handle
            }
            None => None,
        };
        Ok((list.playlists, next, incomplete))
    }

    /// A playlist's page: what it is and its first songs. The rest come a page at a time ([`Self::playlist_tracks`]).
    pub fn playlist(
        &self,
        uri: &str,
        access: &Access,
    ) -> Result<(Release, Vec<Track>), SpotifyFailure> {
        let path = playlists::playlist_path(uri).ok_or_else(SpotifyFailure::unsupported)?;
        let found = playlists::parse_playlist(&self.playlist_service(&path, access)?, uri)?;
        let (first, _) = playlists::cut(&found.tracks, 0);
        Ok((found.release, self.songs(&first, access)?))
    }

    /// One page of a playlist's songs, the handle of the page after, and whether the playlist holds more than Spotify
    /// listed.
    pub fn playlist_tracks(
        &self,
        uri: &str,
        cursor: Option<&str>,
        account: u64,
        access: &Access,
    ) -> Result<(Vec<Track>, Option<String>, bool), SpotifyFailure> {
        let path = playlists::playlist_path(uri).ok_or_else(SpotifyFailure::unsupported)?;
        let skip = match cursor {
            None => 0,
            Some(handle) => self.place(handle, account, |kept| kept == path)?.skip,
        };
        // The first page reads the playlist; the pages after it take the songs kept from then, so a long playlist is
        // downloaded once and not once a page. A playlist whose songs are no longer kept is read again.
        let kept = cursor.and_then(|_| self.memory.kept_playlist(&path));
        let found = match kept {
            Some(found) => found,
            None => {
                let read = playlists::parse_playlist(&self.playlist_service(&path, access)?, uri)?;
                let found = Arc::new(KeptPlaylist {
                    tracks: read.tracks,
                    incomplete: read.incomplete,
                });
                self.memory
                    .keep_playlist(account, &path, Arc::clone(&found));
                found
            }
        };
        let (page, sent) = playlists::cut(&found.tracks, skip);
        let mut incomplete = found.incomplete;
        let next = if sent < found.tracks.len() {
            let handle = self.memory.hand_out(library::Cursor {
                account,
                skip: sent,
                path,
            });
            incomplete |= handle.is_none();
            handle
        } else {
            None
        };
        Ok((self.songs(&page, access)?, next, incomplete))
    }

    /// The songs of `uris` that can play, in order. One request, or none for none.
    fn songs(&self, uris: &[String], access: &Access) -> Result<Vec<Track>, SpotifyFailure> {
        if uris.is_empty() {
            return Ok(Vec::new());
        }
        Ok(pages::liked(uris, &self.metadata(uris, access)?, access))
    }

    fn metadata(&self, uris: &[String], access: &Access) -> Result<pages::Answers, SpotifyFailure> {
        let mut url = Url::parse(&access.base_url).map_err(|_| SpotifyFailure::failed())?;
        url.set_path("/extended-metadata/v0/extended-metadata");
        url.query_pairs_mut()
            .append_pair("product", "0")
            .append_pair("country", &access.country);
        let request = HttpRequest {
            url: url.into(),
            body: Some(pages::request_body(uris)?),
            content_type: PROTOBUF,
        };
        let response = self.ask(Service::Metadata, &request, access)?;
        match response.status {
            200 => pages::Answers::parse(&response.body),
            404 => Err(SpotifyFailure::not_found()),
            _ => Err(SpotifyFailure::failed()),
        }
    }
}

fn json_get(url: String) -> HttpRequest {
    HttpRequest {
        url,
        body: None,
        content_type: JSON,
    }
}

/// Whether `uri` names a page this add-on has.
pub fn is_page_uri(uri: &str, kind: &str) -> bool {
    base62_of(uri, kind).is_some()
}

/// Validates a search query against `SPEC.md` section 6 rules (`1..=120` trimmed UTF-8 bytes).
pub fn validate_query(query: &str) -> Result<&str, SpotifyFailure> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_QUERY_BYTES {
        return Err(SpotifyFailure::unsupported());
    }
    Ok(trimmed)
}

/// Parses an integer `Retry-After` header in seconds into milliseconds, capped at 1 hour.
pub fn parse_retry_after_ms(header: Option<&str>) -> Option<u64> {
    let raw = header?.trim();
    let secs: u64 = raw.parse().ok()?;
    if secs == 0 {
        return None;
    }
    Some(secs.saturating_mul(1000).min(MAX_RETRY_AFTER_MS))
}

#[derive(Deserialize)]
struct ApiSearchEnvelope {
    tracks: Option<ApiTracksPage>,
}

#[derive(Deserialize)]
struct ApiTracksPage {
    #[serde(default)]
    items: Vec<Option<ApiTrack>>,
}

#[derive(Deserialize)]
struct ApiTrack {
    id: Option<String>,
    name: Option<String>,
    #[serde(default)]
    artists: Vec<ApiArtist>,
    album: Option<ApiAlbum>,
    duration_ms: Option<u64>,
    #[serde(default)]
    is_local: bool,
}

#[derive(Deserialize)]
struct ApiArtist {
    id: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct ApiAlbum {
    #[serde(default)]
    id: Option<String>,
    name: Option<String>,
    #[serde(default)]
    album_type: Option<String>,
    #[serde(default)]
    artists: Vec<ApiArtist>,
    #[serde(default)]
    images: Vec<ApiImage>,
}

/// `/v1/me/player/recently-played`: the songs played lately, newest first, each with where it was played from.
#[derive(Deserialize)]
struct ApiRecentPage {
    #[serde(default)]
    items: Vec<ApiPlayed>,
}

#[derive(Deserialize)]
struct ApiPlayed {
    track: Option<ApiTrack>,
    context: Option<ApiContext>,
}

#[derive(Deserialize)]
struct ApiContext {
    #[serde(rename = "type")]
    kind: Option<String>,
    uri: Option<String>,
}

/// Where songs of Recently played were played from, in the order they were played last: an album as its songs name it,
/// or a playlist still to be read for its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayedFrom {
    Album(Box<Release>),
    Playlist(String),
}

/// The most albums and playlists of Recently played, and of those the playlists read for their names.
pub const MAX_PLAYED_FROM: usize = 10;
pub const MAX_PLAYED_PLAYLISTS: usize = 4;
/// The title of the row of albums and playlists on Banana's Home.
pub const PLAYED_FROM_TITLE: &str = "Albums and playlists you played";

/// Parses `/v1/me/player/recently-played`: the songs, each once, newest first, and the albums and playlists they were
/// played from, each once, in the same order. A song played from an artist's page, the liked songs or nowhere counts only
/// as a song.
pub fn parse_recent_response(body: &[u8]) -> Result<(Vec<Track>, Vec<PlayedFrom>), SpotifyFailure> {
    let page: ApiRecentPage = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let (mut seen, mut places) = (HashSet::new(), HashSet::new());
    let (mut tracks, mut from) = (Vec::new(), Vec::new());
    for played in page.items {
        let Some(item) = played.track else { continue };
        let context = played
            .context
            .and_then(|context| Some((context.kind?, context.uri?)));
        let album = match &context {
            Some((kind, uri)) if kind == "album" => item
                .album
                .as_ref()
                .and_then(album_release)
                .filter(|release| &release.id == uri),
            _ => None,
        };
        let playlist = match &context {
            Some((kind, uri)) if kind == "playlist" && base62_of(uri, "playlist").is_some() => {
                Some(uri.clone())
            }
            _ => None,
        };
        let Some(track) = map_api_track(item) else {
            continue;
        };
        if seen.insert(track.id.clone()) && tracks.len() < MAX_TRACKS {
            tracks.push(track);
        }
        let place = album
            .map(|release| PlayedFrom::Album(Box::new(release)))
            .or(playlist.map(PlayedFrom::Playlist));
        if let Some(place) = place {
            let key = match &place {
                PlayedFrom::Album(release) => release.id.clone(),
                PlayedFrom::Playlist(uri) => uri.clone(),
            };
            if from.len() < MAX_PLAYED_FROM && places.insert(key) {
                from.push(place);
            }
        }
    }
    Ok((tracks, from))
}

/// Parses `/v1/me/top/tracks`: the songs the account played most, each once, most played first.
pub fn parse_top_response(body: &[u8]) -> Result<Vec<Track>, SpotifyFailure> {
    let page: ApiTracksPage = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let mut seen = HashSet::new();
    Ok(page
        .items
        .into_iter()
        .flatten()
        .filter_map(map_api_track)
        .filter(|track| seen.insert(track.id.clone()))
        .take(MAX_TRACKS)
        .collect())
}

/// An album as a song of it names it.
fn album_release(album: &ApiAlbum) -> Option<Release> {
    let id = album.id.as_deref().filter(|id| is_base62_id(id))?;
    let title = clean_text(album.name.as_deref()?)?;
    let (artist, artists) = joined_credits(album.artists.iter().map(|artist| {
        let uri = artist.id.as_ref().map(|id| format!("spotify:artist:{id}"));
        (uri, artist.name.as_deref().unwrap_or(""))
    }))?;
    Some(Release {
        id: format!("spotify:album:{id}"),
        title,
        kind: match album.album_type.as_deref() {
            Some("single") => ReleaseKind::Single,
            _ => ReleaseKind::Album,
        },
        artist,
        artist_permalink: None,
        permalink: format!("https://open.spotify.com/album/{id}"),
        artwork_url: pick_artwork_url(&album.images),
        release_year: None,
        release_date: None,
        track_count: None,
        appears_on: false,
        artists,
    })
}

/// Why Spotify answered a call for the account's own listening as it did, as one fixed word, for the test build's log.
pub fn history_reason(status: u16, body: &[u8]) -> &'static str {
    match status {
        200 => "ok",
        401 => "signed-out",
        403 if String::from_utf8_lossy(body)
            .to_ascii_lowercase()
            .contains("scope") =>
        {
            "missing-scope"
        }
        403 => "forbidden",
        429 => "wait",
        _ => "other",
    }
}

/// In the test build only (feature `home-check`): one line for a call, with its time, its name, the status and the reason
/// word, in `home-check.log` in the add-on's own folder. No token, account, song, artist or playlist name is written.
#[cfg(feature = "home-check")]
fn note_history(call: &str, status: u16, reason: &str) {
    use std::io::Write;
    let Some(dir) = std::env::var_os(DATA_DIR_ENV) else {
        return;
    };
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(&dir).join("home-check.log"))
    {
        let _ = writeln!(file, "{secs} {call} {status} {reason}");
    }
}
#[cfg(not(feature = "home-check"))]
fn note_history(_call: &str, _status: u16, _reason: &str) {}

/// In the test build only: what kind of answer the playlist service sent, as one word for the log. It answers whether
/// Spotify sends the playlists as protobuf, which is how they are read.
#[cfg(feature = "home-check")]
fn body_kind(body: &[u8]) -> &'static str {
    use librespot_protocol::playlist4_external::SelectedListContent;
    use protobuf::Message;
    match body.iter().find(|byte| !byte.is_ascii_whitespace()) {
        None => "empty",
        Some(b'{' | b'[') => "json",
        Some(_) if SelectedListContent::parse_from_bytes(body).is_ok() => "protobuf",
        Some(_) => "other",
    }
}
#[cfg(not(feature = "home-check"))]
fn body_kind(_body: &[u8]) -> &'static str {
    ""
}

#[derive(Deserialize)]
pub(crate) struct ApiImage {
    url: Option<String>,
    width: Option<u32>,
}

/// Parses a Spotify `/v1/search?type=track` JSON body into Banana's `Track` list, applying the
/// host drop rules (valid base62 id, non-empty title and artist, optional album/artwork/duration,
/// deduplication by id, and 50-track cap).
pub fn parse_search_response(body: &[u8]) -> Result<Vec<Track>, SpotifyFailure> {
    let envelope: ApiSearchEnvelope =
        serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let Some(page) = envelope.tracks else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    let mut tracks = Vec::new();
    for item in page.items.into_iter().flatten() {
        if let Some(track) = map_api_track(item)
            && seen.insert(track.id.clone())
        {
            tracks.push(track);
            if tracks.len() == MAX_TRACKS {
                break;
            }
        }
    }
    Ok(tracks)
}

fn map_api_track(item: ApiTrack) -> Option<Track> {
    if item.is_local {
        return None;
    }
    let raw_id = item.id?;
    if !is_base62_id(&raw_id) {
        return None;
    }
    let title = clean_text(item.name.as_deref()?)?;
    let (artist, artists) = joined_credits(item.artists.iter().map(|artist| {
        let uri = artist.id.as_ref().map(|id| format!("spotify:artist:{id}"));
        (uri, artist.name.as_deref().unwrap_or(""))
    }))?;

    let (album, artwork_url) = match item.album {
        Some(album) => (
            album.name.as_deref().and_then(clean_text),
            pick_artwork_url(&album.images),
        ),
        None => (None, None),
    };

    let duration_ms = item.duration_ms.and_then(sanitize_duration);

    Some(Track {
        id: format!("spotify:track:{raw_id}"),
        title,
        artist,
        album,
        duration_ms,
        permalink: Some(format!("https://open.spotify.com/track/{raw_id}")),
        artwork_url,
        artists,
    })
}

pub(crate) fn sanitize_duration(ms: u64) -> Option<u32> {
    (1..=MAX_DURATION_MS)
        .contains(&ms)
        .then(|| u32::try_from(ms).ok())
        .flatten()
}

/// The credit of a song or release from its artists' references and names: all the names as one text, and those that have
/// a page of their own. `None` without a single name.
pub(crate) fn joined_credits<'a>(
    artists: impl Iterator<Item = (Option<String>, &'a str)>,
) -> Option<(String, Vec<Credit>)> {
    let named: Vec<(Option<String>, String)> = artists
        .filter_map(|(uri, name)| Some((uri, clean_text(name)?)))
        .collect();
    let names: Vec<&str> = named.iter().map(|(_, name)| name.as_str()).collect();
    let all = truncate_utf8(&names.join(", "), MAX_FIELD_BYTES);
    let credits = named
        .into_iter()
        .filter_map(|(uri, name)| {
            let id = uri.filter(|uri| base62_of(uri, "artist").is_some())?;
            Some(Credit { id, name })
        })
        .take(MAX_CREDITS)
        .collect();
    (!all.is_empty()).then_some((all, credits))
}

/// Characters that change how text around them is shown without showing themselves: direction overrides and isolates,
/// zero-width spaces, the soft hyphen and the byte order mark. A name anyone can write (a playlist's) must not turn the
/// text after it around in Banana, so they are left out. The zero-width non-joiner and joiner (U+200C, U+200D) stay: they
/// hold joined emoji together and are part of how Persian and Indic names are spelled.
fn is_hidden_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

pub(crate) fn clean_text(raw: &str) -> Option<String> {
    let filtered: String = raw
        .chars()
        .filter(|c| !is_hidden_format(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_utf8(&collapsed, MAX_FIELD_BYTES))
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].trim_end().to_owned()
}

pub(crate) fn pick_artwork_url(images: &[ApiImage]) -> Option<String> {
    let mut candidates: Vec<(u32, String)> = images
        .iter()
        .filter_map(|img| {
            let url = sanitize_artwork_url(img.url.as_deref()?)?;
            let dist = img.width.map_or(u32::MAX, |w| w.abs_diff(300));
            Some((dist, url))
        })
        .collect();
    candidates.sort_by_key(|(dist, _)| *dist);
    candidates.into_iter().next().map(|(_, url)| url)
}

fn sanitize_artwork_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FIELD_BYTES {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    // Banana downloads Spotify pictures of one form only, so nothing else is sent. A playlist's mosaic is on another server.
    crate::playlists::scdn_image(parsed.as_str())
}

/// The account as one `account` answer describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountView {
    pub signed_in: bool,
    pub display: Option<String>,
    /// While a sign-in waits for the user: the address to visit and the code to enter there.
    pub link: Option<(String, Option<String>)>,
}

impl AccountView {
    fn signed_in(display: Option<String>) -> Self {
        Self {
            signed_in: true,
            display,
            link: None,
        }
    }

    fn waiting(url: String, code: Option<String>) -> Self {
        Self {
            signed_in: false,
            display: None,
            link: Some((url, code)),
        }
    }
}

/// Connects `session`, and waits until it is known whether the account has Premium. Nothing but a sign-in works
/// without it, so such a session is shut down and counts as a failure.
async fn connect(
    session: &Session,
    credentials: Credentials,
    store: bool,
) -> Result<(), SpotifyFailure> {
    free_account::forget();
    tokio::time::timeout(SESSION_TIMEOUT, session.connect(credentials, store))
        .await
        .map_err(|_| SpotifyFailure::offline())?
        .map_err(|error| {
            if sign_in_refused(&error) {
                SpotifyFailure::signed_out()
            } else {
                SpotifyFailure::from_librespot(&error)
            }
        })?;
    let known = async {
        while !free_account::seen() && session.get_user_attribute("type").is_none() {
            tokio::time::sleep(ACCOUNT_KIND_CHECK).await;
        }
    };
    let _ = tokio::time::timeout(ACCOUNT_KIND_TIMEOUT, known).await;
    if free_account::seen() {
        session.shutdown();
        return Err(SpotifyFailure::failed());
    }
    Ok(())
}

/// The reasons a login names when Spotify no longer takes the sign-in itself: it was revoked, or the password changed.
const REFUSED_SIGN_IN: [&str; 2] = ["Bad credentials", "Could not validate credentials"];

/// Whether Spotify refused the sign-in itself. librespot reports a refused login as `PermissionDenied` with its reason in
/// the text, because its own error type is private. Other refusals, such as another access point or a travel restriction,
/// say nothing about the sign-in, so they keep it.
fn sign_in_refused(error: &LibrespotError) -> bool {
    error.kind == ErrorKind::PermissionDenied && {
        let reason = error.error.to_string();
        REFUSED_SIGN_IN.iter().any(|end| reason.ends_with(end))
    }
}

/// A sign-in the user has not finished yet. The task ends with a connected session, or without one.
struct PendingSignIn {
    url: String,
    code: Option<String>,
    task: JoinHandle<Option<Session>>,
}

/// The requests that only need the session, each on a thread of its own so that a slow one holds up nothing else.
#[derive(Clone)]
pub struct Lookups {
    client: SpotifyClient<RealSpotifyHttp>,
    session: Session,
    handle: tokio::runtime::Handle,
    account: u64,
}

impl Lookups {
    pub fn search(&self, query: &str) -> Result<Vec<Track>, SpotifyFailure> {
        self.client.search(query, &self.access(false)?)
    }

    pub fn resolve(&self, url: &str) -> Result<Vec<Track>, SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        self.client.resolve(url, &self.access(true)?)
    }

    pub fn page(&self, uri: &str) -> Result<Page, SpotifyFailure> {
        // Not even a token is asked for while Spotify wants quiet.
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        self.client.page(uri, self.account, &self.access(true)?)
    }

    /// One page of the account's liked songs: see [`SpotifyClient::likes`].
    pub fn likes(
        &self,
        cursor: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>, bool), SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        let access = self.access(true)?;
        self.client
            .likes(cursor, self.account, &self.session.username(), &access)
    }

    /// Recently played for Banana's Home: see [`SpotifyClient::recent`].
    pub fn recent(&self) -> Result<(Vec<Track>, Vec<HomeRow>), SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::WebApi, Instant::now())?;
        self.client.recent(&self.access(true)?)
    }

    /// Most played for Banana's Home: see [`SpotifyClient::top`].
    pub fn top(&self) -> Result<Vec<Track>, SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::WebApi, Instant::now())?;
        self.client.top(&self.access(false)?)
    }

    /// One page of the account's playlists: see [`SpotifyClient::playlists`].
    pub fn playlists(
        &self,
        cursor: Option<&str>,
    ) -> Result<(Vec<Release>, Option<String>, bool), SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        let access = self.access(true)?;
        self.client
            .playlists(cursor, self.account, &self.session.username(), &access)
    }

    /// A playlist's page: see [`SpotifyClient::playlist`].
    pub fn playlist(&self, uri: &str) -> Result<(Release, Vec<Track>), SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        self.client.playlist(uri, &self.access(true)?)
    }

    /// One page of a playlist's songs: see [`SpotifyClient::playlist_tracks`].
    pub fn playlist_tracks(
        &self,
        uri: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>, bool), SpotifyFailure> {
        self.client
            .memory
            .may_ask(Service::Metadata, Instant::now())?;
        let access = self.access(true)?;
        self.client
            .playlist_tracks(uri, cursor, self.account, &access)
    }

    /// The tokens librespot keeps for the session, and with `metadata` also where its metadata service is.
    fn access(&self, metadata: bool) -> Result<Access, SpotifyFailure> {
        let ask = async {
            let token = self.session.login5().auth_token().await;
            let token = token.map_err(|error| SpotifyFailure::from_librespot(&error))?;
            let spclient = self.session.spclient();
            let client_token = tokio::time::timeout(CLIENT_TOKEN_TIMEOUT, spclient.client_token())
                .await
                .ok()
                .and_then(Result::ok);
            let base_url = if metadata {
                let found = spclient.base_url().await;
                found.map_err(|error| SpotifyFailure::from_librespot(&error))?
            } else {
                String::new()
            };
            Ok(Access {
                bearer_token: token.access_token,
                client_token,
                base_url,
                country: self.session.country(),
            })
        };
        self.handle
            .block_on(async { tokio::time::timeout(SESSION_TIMEOUT, ask).await })
            .map_err(|_| SpotifyFailure::offline())?
    }
}

/// Live runtime coordinating `librespot` `Session`, `login5` token exchange, device sign-in and the [`Lookups`] for
/// the stdio loop.
pub struct SpotifyRuntime {
    /// Multi-threaded on purpose: the session and the sign-in keep working while the main thread waits for Banana.
    rt: tokio::runtime::Runtime,
    account: AccountStore,
    client: SpotifyClient<RealSpotifyHttp>,
    session: Option<Session>,
    pending: Option<PendingSignIn>,
}

impl SpotifyRuntime {
    pub fn from_env() -> Result<Self, String> {
        Self::with_account_store(AccountStore::from_env())
    }

    pub fn with_account_store(account: AccountStore) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| format!("tokio runtime init: {err}"))?;
        let http = RealSpotifyHttp::new(rt.handle().clone())
            .map_err(|_| "http client init failed".to_string())?;
        Ok(Self {
            rt,
            account,
            client: SpotifyClient::new(http),
            session: None,
            pending: None,
        })
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// Returns `(signed_in, display_name)` using the live session when active, otherwise checking
    /// reusable `librespot` credentials stored inside `BANANA_ADDON_DATA`.
    pub fn account_status(&self) -> (bool, Option<String>) {
        if let Some(session) = &self.session
            && !session.is_invalid()
        {
            return (true, sanitize_display(&session.username()));
        }
        match self.account.cached_username() {
            Some(display) => (true, Some(display)),
            None => (false, None),
        }
    }

    /// What a `status` question gets: a finished sign-in is picked up here.
    pub fn status(&mut self) -> AccountView {
        self.finish_sign_in();
        self.drop_free_account();
        if let Some(pending) = &self.pending {
            return AccountView::waiting(pending.url.clone(), pending.code.clone());
        }
        let (signed_in, display) = self.account_status();
        AccountView {
            signed_in,
            display,
            link: None,
        }
    }

    /// Signs in without waiting for the user. With stored credentials it reconnects; otherwise it asks Spotify for a
    /// code (outbound HTTPS only, so it works inside an AppContainer), returns the address and code to show, and
    /// finishes in the background once the user approves.
    pub fn sign_in(&mut self) -> Result<AccountView, SpotifyFailure> {
        let now = self.status();
        if now.link.is_some() {
            return Ok(now);
        }
        if self.account.load_credentials().is_some() {
            match self.connected_session() {
                Ok(session) => {
                    return Ok(AccountView::signed_in(sanitize_display(
                        &session.username(),
                    )));
                }
                // Spotify refused the stored sign-in, which is forgotten now: a new one starts below.
                Err(failure) if failure.code == ErrorCode::SignedOut => {}
                Err(failure) => return Err(failure),
            }
        }
        let cache = self.cache()?;
        let config = self.session_config()?;
        let client_id = SessionConfig::default().client_id;
        let oauth = DeviceAuthClientBuilder::new(&client_id, OAUTH_SCOPES.to_vec())
            .build()
            .map_err(|_| SpotifyFailure::failed())?;
        let auth = self
            .rt
            .block_on(async {
                tokio::time::timeout(SESSION_TIMEOUT, oauth.request_device_code_async()).await
            })
            .map_err(|_| SpotifyFailure::offline())?
            .map_err(|_| SpotifyFailure::failed())?;
        let url = auth.url().to_owned();
        if !is_sign_in_url(&url) {
            return Err(SpotifyFailure::failed());
        }
        let code = Some(auth.user_code().to_owned()).filter(|code| is_user_code(code));
        let task = self.rt.spawn(async move {
            let token = oauth.poll_for_token_async(&auth).await.ok()?;
            let session = Session::new(config, Some(cache));
            let credentials = Credentials::with_access_token(token.access_token);
            connect(&session, credentials, true).await.ok()?;
            Some(session)
        });
        self.pending = Some(PendingSignIn {
            url: url.clone(),
            code: code.clone(),
            task,
        });
        Ok(AccountView::waiting(url, code))
    }

    fn finish_sign_in(&mut self) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.task.is_finished())
        {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        if let Ok(Some(session)) = self.rt.block_on(pending.task) {
            self.replace_session(session);
        }
    }

    /// Signs out an account that Spotify said has no Premium. `librespot` stored its credentials before that was known,
    /// and with them every later start would try it again. True when there was one.
    fn drop_free_account(&mut self) -> bool {
        // A sign-in still under way is judged when it has finished.
        if self.pending.is_some() || !free_account::seen() {
            return false;
        }
        // Tried again at the next question when the file cannot be removed now.
        if self.sign_out().is_ok() {
            free_account::forget();
        }
        true
    }

    /// Drops a waiting sign-in, shuts down any active session and removes stored credentials from
    /// `BANANA_ADDON_DATA`.
    pub fn sign_out(&mut self) -> io::Result<()> {
        if let Some(pending) = self.pending.take() {
            pending.task.abort();
            // Waits until the task is really gone, so it cannot save credentials after they are removed.
            if let Ok(Some(session)) = self.rt.block_on(pending.task) {
                session.shutdown();
            }
        }
        if let Some(session) = self.session.take() {
            session.shutdown();
        }
        self.client.memory.sign_out();
        self.account.clear_credentials()
    }

    /// The page of `uri` when it was loaded a moment ago.
    pub fn kept_page(&self, uri: &str) -> Option<Page> {
        self.client.memory.page(uri, Instant::now())
    }

    /// Searches, links and pages for the signed-in session, connecting it first when needed.
    pub fn lookups(&mut self) -> Result<Lookups, SpotifyFailure> {
        let session = self.connected_session()?;
        Ok(Lookups {
            account: self.client.memory.account(),
            client: self.client.clone(),
            session,
            handle: self.handle(),
        })
    }

    fn session_config(&self) -> Result<SessionConfig, SpotifyFailure> {
        Ok(self
            .account
            .paths()
            .ok_or_else(SpotifyFailure::failed)?
            .session_config())
    }

    fn cache(&self) -> Result<Cache, SpotifyFailure> {
        self.account
            .paths()
            .ok_or_else(SpotifyFailure::failed)?
            .librespot_cache()
            .map_err(|_| SpotifyFailure::failed())
    }

    fn replace_session(&mut self, session: Session) {
        if let Some(previous) = self.session.replace(session) {
            previous.shutdown();
        }
    }

    /// The live session, connecting again from stored credentials when there is none.
    pub fn connected_session(&mut self) -> Result<Session, SpotifyFailure> {
        // A sign-in the user has just approved has its session already: connecting again would make a second one.
        self.finish_sign_in();
        if self.drop_free_account() {
            return Err(SpotifyFailure::failed());
        }
        if let Some(session) = &self.session
            && !session.is_invalid()
        {
            return Ok(session.clone());
        }
        // Nobody is signed in: that is what Banana is told, so it can offer a sign-in.
        let credentials = self
            .account
            .load_credentials()
            .ok_or_else(SpotifyFailure::signed_out)?;
        let cache = self.cache()?;
        let config = self.session_config()?;
        // `Session::new` needs the runtime to be current.
        let session = {
            let _runtime = self.rt.enter();
            Session::new(config, Some(cache))
        };
        let connected = self.rt.block_on(connect(&session, credentials, false));
        if self.drop_free_account() {
            return Err(SpotifyFailure::failed());
        }
        connected.map_err(|failure| self.reconnect_failed(failure))?;
        self.replace_session(session.clone());
        Ok(session)
    }

    /// What a failed reconnect from the stored sign-in gives. When Spotify refused the sign-in itself, it is forgotten, so
    /// the account shows signed out and a new sign-in can start. Any other failure keeps it for the next try.
    fn reconnect_failed(&mut self, failure: SpotifyFailure) -> SpotifyFailure {
        // When the file cannot be removed now, the next reconnect is refused again and tries again.
        if failure.code == ErrorCode::SignedOut && self.sign_out().is_err() {
            return SpotifyFailure::failed();
        }
        failure
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Answers in the order given and notes what was asked.
    #[derive(Default)]
    struct FakeHttp {
        answers: RefCell<VecDeque<Result<HttpResponse, SpotifyFailure>>>,
        asked: RefCell<Vec<(HttpRequest, String)>>,
    }

    impl FakeHttp {
        fn then(self, status: u16, body: impl Into<Vec<u8>>) -> Self {
            self.with(Ok(HttpResponse {
                status,
                retry_after: None,
                body: body.into(),
            }))
        }

        fn limited(self, retry_after: Option<&str>) -> Self {
            self.with(Ok(HttpResponse {
                status: 429,
                retry_after: retry_after.map(str::to_owned),
                body: Vec::new(),
            }))
        }

        fn with(self, answer: Result<HttpResponse, SpotifyFailure>) -> Self {
            self.answers.borrow_mut().push_back(answer);
            self
        }

        fn urls(&self) -> Vec<String> {
            let asked = self.asked.borrow();
            asked
                .iter()
                .map(|(request, _)| request.url.clone())
                .collect()
        }
    }

    impl SpotifyHttp for FakeHttp {
        fn send(
            &self,
            request: &HttpRequest,
            access: &Access,
        ) -> Result<HttpResponse, SpotifyFailure> {
            self.asked
                .borrow_mut()
                .push((request.clone(), access.bearer_token.clone()));
            let answer = self.answers.borrow_mut().pop_front();
            answer.unwrap_or_else(|| panic!("nothing more was expected: {}", request.url))
        }
    }

    fn access() -> Access {
        Access {
            bearer_token: "made-up".into(),
            client_token: None,
            base_url: "https://gew1-spclient.spotify.com:443".into(),
            country: "PL".into(),
        }
    }

    fn no_details() -> Vec<u8> {
        use librespot_protocol::extended_metadata::BatchedExtensionResponse;
        use protobuf::Message;
        BatchedExtensionResponse::default()
            .write_to_bytes()
            .unwrap()
    }

    fn played(n: usize, context: Option<(&str, String)>) -> serde_json::Value {
        let album = format!("{n:0>22}").replacen('0', "A", 1);
        serde_json::json!({
            "track": {"id": format!("{n:0>22}"), "name": format!("Song {n}"), "duration_ms": 200000,
                      "artists": [{"id": "MadeUpArtist0000000001", "name": "Band"}],
                      "album": {"id": album, "name": format!("Album {n}"), "album_type": "album",
                                "artists": [{"id": "MadeUpArtist0000000001", "name": "Band"}], "images": []}},
            "played_at": "2026-12-24T12:00:00Z",
            "context": context.map(|(kind, uri)| serde_json::json!({"type": kind, "uri": uri}))
        })
    }
    fn album_of(n: usize) -> String {
        format!(
            "spotify:album:{}",
            format!("{n:0>22}").replacen('0', "A", 1)
        )
    }

    #[test]
    fn recently_played_gives_its_songs_once_and_the_albums_and_playlists_they_came_from() {
        use crate::playlists::tests::{named, playlist};
        let body = serde_json::json!({"items": [
            played(1, Some(("album", album_of(1)))),
            played(2, Some(("playlist", playlist(7)))),
            played(1, Some(("album", album_of(1)))),
            played(3, Some(("artist", "spotify:artist:MadeUpArtist0000000001".into()))),
            played(4, Some(("playlist", playlist(8)))),
            played(5, None),
        ]});
        let http = FakeHttp::default()
            .then(200, body.to_string())
            .then(200, named("Road Mix"))
            .then(404, "");
        let client = SpotifyClient::new(http);
        let (tracks, rows) = client.recent(&access()).unwrap();
        let titles: Vec<_> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Song 1", "Song 2", "Song 3", "Song 4", "Song 5"],
            "each song once, newest first"
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, PLAYED_FROM_TITLE);
        let row: Vec<_> = rows[0]
            .collections
            .iter()
            .map(|c| (c.title.as_str(), c.kind))
            .collect();
        assert_eq!(
            row,
            [
                ("Album 1", ReleaseKind::Album),
                ("Road Mix", ReleaseKind::Playlist)
            ],
            "the album once; a playlist that can't be read is left out; an artist page is no row entry"
        );
        assert_eq!(rows[0].collections[0].artist_permalink, None);
        let urls = client.http.urls();
        assert_eq!(
            urls[0],
            "https://api.spotify.com/v1/me/player/recently-played?limit=50"
        );
        assert_eq!(urls.len(), 3, "the two playlists, and nothing else");
    }

    #[test]
    fn most_played_and_what_a_refused_right_or_a_wait_gives() {
        let top = serde_json::json!({"items": [played(9, None)["track"], played(9, None)["track"], played(8, None)["track"]]});
        let http = FakeHttp::default()
            .then(200, top.to_string())
            .then(
                403,
                r#"{"error":{"status":403,"message":"Insufficient client scope"}}"#,
            )
            .then(401, "");
        let client = SpotifyClient::new(http);
        let songs = client.top(&access()).unwrap();
        assert_eq!(
            songs.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["Song 9", "Song 8"]
        );
        assert_eq!(
            client.http.urls()[0],
            "https://api.spotify.com/v1/me/top/tracks?limit=50&time_range=medium_term"
        );
        assert_eq!(
            client.top(&access()).unwrap_err().code,
            ErrorCode::Unsupported
        );
        assert_eq!(
            client.recent(&access()).unwrap_err().code,
            ErrorCode::Unsupported
        );
        assert_eq!(history_reason(200, b""), "ok");
        assert_eq!(
            history_reason(403, br#"{"error":{"message":"Insufficient client scope"}}"#),
            "missing-scope"
        );
        assert_eq!(history_reason(403, b"{}"), "forbidden");
        assert_eq!(history_reason(429, b""), "wait");
        assert_eq!(history_reason(401, b""), "signed-out");
        assert_eq!(history_reason(500, b""), "other");
    }

    #[test]
    fn a_wait_for_the_web_api_is_kept_and_nothing_is_asked_meanwhile() {
        let http = FakeHttp::default().then(429, "");
        let client = SpotifyClient::new(http);
        assert_eq!(
            client.top(&access()).unwrap_err().code,
            ErrorCode::RateLimited
        );
        assert_eq!(
            client.recent(&access()).unwrap_err().code,
            ErrorCode::RateLimited
        );
        assert_eq!(
            client.http.urls().len(),
            1,
            "not asked again while Spotify wants quiet"
        );
    }

    #[test]
    fn the_playlists_come_a_page_at_a_time_and_a_handle_only_goes_on_with_its_own_list() {
        use crate::playlists::tests::{answer, meta, playlist};
        let uris: Vec<String> = (1..=30).map(playlist).collect();
        let metas = || {
            (1..=30)
                .map(|n| meta(&format!("P{n}"), "nate", n, &[]))
                .collect()
        };
        let http = FakeHttp::default()
            .then(200, answer(&uris, metas(), 45))
            .then(
                200,
                answer(
                    &uris[..15],
                    (1..=15)
                        .map(|n| meta(&format!("Q{n}"), "nate", 1, &[]))
                        .collect(),
                    45,
                ),
            )
            .then(403, "");
        let client = SpotifyClient::new(http);
        let account = client.memory.account();
        let (first, next, incomplete) = client.playlists(None, account, "nate", &access()).unwrap();
        assert_eq!(first.len(), 30);
        assert!(!incomplete);
        let handle = next.expect("45 playlists make two pages");
        assert!(!handle.contains("nate") && !handle.contains("rootlist"));
        let (second, next, _) = client
            .playlists(Some(&handle), account, "nate", &access())
            .unwrap();
        assert_eq!(second.len(), 15);
        assert_eq!(next, None);
        let urls = client.http.urls();
        assert!(urls[0].ends_with("/playlist/v2/user/nate/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from=0&length=30"), "{}", urls[0]);
        assert!(urls[1].ends_with("&from=30&length=30"), "{}", urls[1]);
        // The answer is read as protobuf, so it is asked for as protobuf (Accept), never as JSON.
        assert!(
            client
                .http
                .asked
                .borrow()
                .iter()
                .all(|(request, _)| request.content_type == PROTOBUF && request.body.is_none())
        );
        // A session that may play but not read the library says so.
        let refused = client
            .playlists(None, account, "nate", &access())
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unsupported);
        // A handle of another account's list, or of a playlist's songs, names nothing here, and nothing is asked.
        let other = client
            .memory
            .hand_out(library::Cursor {
                account,
                skip: 0,
                path: crate::playlists::rootlist_path("someone", 30).unwrap(),
            })
            .unwrap();
        let songs = client
            .memory
            .hand_out(library::Cursor {
                account,
                skip: 50,
                path: "/playlist/v2/playlist/0000000000000000000001".into(),
            })
            .unwrap();
        for wrong in [other, songs] {
            let failed = client
                .playlists(Some(&wrong), account, "nate", &access())
                .unwrap_err();
            assert_eq!(failed.code, ErrorCode::NotFound);
        }
        assert_eq!(client.http.urls().len(), 3);
    }

    #[test]
    fn a_playlist_comes_with_its_first_fifty_songs_and_the_rest_by_handle() {
        use crate::playlists::tests::{answer, playlist};
        use librespot_protocol::playlist4_external::{ListAttributes, SelectedListContent};
        use protobuf::Message;
        let songs: Vec<String> = (1..=60)
            .map(|n| format!("spotify:track:{n:0>22}"))
            .collect();
        let body = {
            let mut list =
                SelectedListContent::parse_from_bytes(&answer(&songs, Vec::new(), 60)).unwrap();
            let mut attributes = ListAttributes::new();
            attributes.set_name("Drive".into());
            list.attributes = Some(attributes).into();
            list.set_owner_username("nate".into());
            list.write_to_bytes().unwrap()
        };
        let http = FakeHttp::default()
            .then(200, body.clone())
            .then(200, no_details())
            .then(200, body)
            .then(200, no_details())
            // The second page takes the songs kept from the first: only their details are asked for.
            .then(200, no_details())
            .then(404, "");
        let client = SpotifyClient::new(http);
        let account = client.memory.account();
        let uri = playlist(1);
        let (release, _) = client.playlist(&uri, &access()).unwrap();
        assert_eq!(
            (release.title.as_str(), release.track_count),
            ("Drive", Some(60))
        );
        assert_eq!(release.kind, crate::protocol::ReleaseKind::Playlist);
        let (_, next, incomplete) = client
            .playlist_tracks(&uri, None, account, &access())
            .unwrap();
        assert!(!incomplete);
        let handle = next.expect("60 songs make two pages");
        // The handle is for this playlist only.
        let elsewhere = client
            .playlist_tracks(&playlist(2), Some(&handle), account, &access())
            .unwrap_err();
        assert_eq!(elsewhere.code, ErrorCode::NotFound);
        let (_, next, _) = client
            .playlist_tracks(&uri, Some(&handle), account, &access())
            .unwrap();
        assert_eq!(next, None, "the last ten");
        let gone = client.playlist(&playlist(3), &access()).unwrap_err();
        assert_eq!(gone.code, ErrorCode::NotFound);
        let urls = client.http.urls();
        assert_eq!(
            urls.len(),
            6,
            "nothing is asked for a handle of another playlist, and the playlist is read once for its pages"
        );
        assert!(urls[4].contains("/extended-metadata/"), "{}", urls[4]);
        assert!(
            urls[0].ends_with("/playlist/v2/playlist/0000000000000000000001"),
            "{}",
            urls[0]
        );
        // The songs' details are asked for fifty at a time.
        let asked = client.http.asked.borrow();
        let details = |i: usize| {
            use librespot_protocol::extended_metadata::BatchedEntityRequest;
            BatchedEntityRequest::parse_from_bytes(asked[i].0.body.as_ref().unwrap())
                .unwrap()
                .entity_request
                .len()
        };
        assert_eq!((details(1), details(3), details(4)), (50, 50, 10));
        // A sign-out lets the kept songs go with the handles.
        let path = "/playlist/v2/playlist/0000000000000000000001";
        assert!(client.memory.kept_playlist(path).is_some());
        client.memory.sign_out();
        assert!(client.memory.kept_playlist(path).is_none());
    }

    #[test]
    fn a_name_cannot_turn_the_text_around_it() {
        assert_eq!(
            clean_text("Mix\u{202E}gnalb\u{202C} 2024").as_deref(),
            Some("Mixgnalb 2024")
        );
        assert_eq!(
            clean_text("\u{2067}Road\u{2069}\u{200B}\u{FEFF} trip\u{00AD}s").as_deref(),
            Some("Road trips")
        );
        assert_eq!(clean_text("\u{200B}\u{202E}"), None, "nothing left to show");
        // The joiners stay: a family emoji and a Persian word with a zero-width non-joiner keep their spelling.
        let family = "Mix \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(clean_text(family).as_deref(), Some(family));
        let persian = "\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}";
        assert_eq!(clean_text(persian).as_deref(), Some(persian));
        assert_eq!(clean_text("Café: été").as_deref(), Some("Café: été"));
    }

    #[test]
    fn only_the_one_form_of_a_spotify_picture_is_passed_on() {
        let images = |url: &str| {
            vec![ApiImage {
                url: Some(url.into()),
                width: Some(300),
            }]
        };
        let good = "https://i.scdn.co/image/ab67616d00001e02000000000000000000000001";
        assert_eq!(pick_artwork_url(&images(good)).as_deref(), Some(good));
        for bad in [
            "https://mosaic.scdn.co/640/ab67616d0000b273000000000000000000000002",
            "https://i.scdn.co/image/ab67616d00001e02small",
            "https://i.scdn.co:443/image/ab67616d00001e02000000000000000000000001x",
        ] {
            assert_eq!(pick_artwork_url(&images(bad)), None, "{bad}");
        }
    }

    #[test]
    fn a_page_of_likes_that_failed_can_be_asked_for_again_with_the_same_handle() {
        use librespot_protocol::extended_metadata::BatchedExtensionResponse;
        use protobuf::Message;
        let songs: Vec<String> = (1..=31)
            .map(|n| format!(r#"{{"uri":"spotify:track:{n:0>22}"}}"#))
            .collect();
        let context = format!(r#"{{"pages":[{{"tracks":[{}]}}]}}"#, songs.join(","));
        let nothing = BatchedExtensionResponse::default()
            .write_to_bytes()
            .unwrap();
        let http = FakeHttp::default()
            .then(200, context)
            .then(200, nothing.clone())
            // Page 2 comes from the list read for page 1. Its details fail twice, then Spotify asks to wait, then they
            // come, twice.
            .with(Err(SpotifyFailure::offline()))
            .then(500, "")
            .limited(Some("1"))
            .then(200, nothing.clone())
            .then(200, nothing);
        let client = SpotifyClient::new(http);
        let account = client.memory.account();
        let (_, next, _) = client.likes(None, account, "nate", &access()).unwrap();
        let handle = next.expect("31 songs make two pages");
        assert!(!handle.contains("nate"));
        let code = |result: Result<_, SpotifyFailure>| result.map(|_| ()).unwrap_err().code;
        let page2 = || client.likes(Some(&handle), account, "nate", &access());
        assert_eq!(code(page2()), ErrorCode::Offline);
        assert_eq!(code(page2()), ErrorCode::Failed);
        assert_eq!(code(page2()), ErrorCode::RateLimited);
        // Spotify said to wait a second; the handle is still good afterwards.
        client
            .memory
            .limited(Service::Metadata, Some(0), Instant::now());
        thread::sleep(Duration::from_millis(5));
        let first = page2().unwrap();
        let second = page2().unwrap();
        assert_eq!(first, second, "the same songs each time");
        assert_eq!(first.1, None);
        // A handle that names nothing is not a sign-out.
        let made_up = client.likes(Some(&"0".repeat(32)), account, "nate", &access());
        assert_eq!(code(made_up), ErrorCode::NotFound);
        client.memory.sign_out();
        assert_eq!(code(page2()), ErrorCode::NotFound, "nor after a sign-out");
        let urls = client.http.urls();
        assert_eq!(
            urls.len(),
            7,
            "the list is read once, and nothing is asked for a handle that names nothing"
        );
        assert!(
            urls[1..]
                .iter()
                .all(|url| url.contains("/extended-metadata/"))
        );
    }

    #[test]
    fn liked_songs_are_downloaded_once_for_all_their_pages() {
        use librespot_protocol::extended_metadata::{
            BatchedEntityRequest, BatchedExtensionResponse,
        };
        use protobuf::Message;
        let songs: Vec<String> = (1..=70)
            .map(|n| format!(r#"{{"uri":"spotify:track:{n:0>22}"}}"#))
            .collect();
        let context = format!(
            r#"{{"pages":[{{"tracks":[{}],"next_page_url":"hm://context-resolve/v1/p/2"}}]}}"#,
            songs.join(",")
        );
        let nothing = BatchedExtensionResponse::default()
            .write_to_bytes()
            .unwrap();
        let http = FakeHttp::default()
            .then(200, context.clone())
            .then(200, nothing.clone())
            .then(200, nothing.clone())
            .then(200, nothing.clone())
            // The next answer is gone by the time it is asked for.
            .then(404, "")
            // Opening the list again reads it again.
            .then(200, context)
            .then(200, nothing);
        let client = SpotifyClient::new(http);
        let account = client.memory.account();
        let likes =
            |cursor: Option<&str>| client.likes(cursor, account, "nate", &access()).unwrap();
        let (_, next, incomplete) = likes(None);
        assert!(!incomplete);
        let (_, next, _) = likes(next.as_deref());
        let (_, next, incomplete) = likes(next.as_deref());
        assert!(!incomplete);
        assert!(next.is_some(), "the next answer");
        let (songs, next, incomplete) = likes(next.as_deref());
        assert!(songs.is_empty() && next.is_none());
        assert!(incomplete, "a list that cannot be read to the end says so");
        likes(None);
        let urls = client.http.urls();
        let collection = "/context-resolve/v1/spotify:user:nate:collection";
        assert_eq!(urls.len(), 7, "{urls:?}");
        assert!(urls[0].ends_with(collection), "{}", urls[0]);
        assert!(
            urls[1..4]
                .iter()
                .all(|url| url.contains("/extended-metadata/"))
        );
        assert!(urls[4].ends_with("/context-resolve/v1/p/2"), "{}", urls[4]);
        assert!(urls[5].ends_with(collection), "{}", urls[5]);
        // Thirty songs' details at a time, the last ten on their own.
        let asked = client.http.asked.borrow();
        let details = |i: usize| {
            BatchedEntityRequest::parse_from_bytes(asked[i].0.body.as_ref().unwrap())
                .unwrap()
                .entity_request
                .len()
        };
        assert_eq!((details(1), details(2), details(3)), (30, 30, 10));
    }

    const PATHFINDER_SONG: &str = r#"{"data":{"searchV2":{"tracksV2":{"items":[{"item":{"data":{
        "uri":"spotify:track:4cOdK2wGLETKBW3PvgPWqT","name":"Song",
        "artists":{"items":[{"uri":"spotify:artist:0gxyHStUsqpMadRV0Di1Qt","profile":{"name":"Band"}}]}}}}]}}}}"#;
    const WEB_API_SONG: &str = r#"{"tracks":{"items":[{"id":"4cOdK2wGLETKBW3PvgPWqT","name":"Song",
        "artists":[{"id":"0gxyHStUsqpMadRV0Di1Qt","name":"Band"}]}]}}"#;
    const HOLLOW: &str = r#"{"data":{"searchV2":null}}"#;
    const WEB_API_SEARCH: &str =
        "https://api.spotify.com/v1/search?type=track&q=daft+punk&limit=10";

    #[test]
    fn parses_canonical_spotify_track_links_and_uris_only() {
        let id = "4cOdK2wGLETKBW3PvgPWqT";
        for good in [
            format!("spotify:track:{id}"),
            format!("https://open.spotify.com/track/{id}"),
            format!("https://open.spotify.com/track/{id}?si=abc123#t=10"),
            format!("https://open.spotify.com/intl-en/track/{id}/"),
            format!("open.spotify.com/track/{id}"),
        ] {
            assert_eq!(parse_track_id(&good).as_deref(), Some(id), "{good}");
        }
        for bad in [
            "",
            "spotify:album:4cOdK2wGLETKBW3PvgPWqT",
            "spotify:track:short",
            "https://open.spotify.com/playlist/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com/album/4cOdK2wGLETKBW3PvgPWqT",
            "https://open.spotify.com.evil.test/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://user@open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "javascript:alert(1)",
        ] {
            assert_eq!(parse_track_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn rodio_audio_backend_is_registered() {
        assert!(audio_backend_available());
    }

    #[test]
    fn only_a_login_spotify_refused_for_its_sign_in_counts_as_signed_out() {
        let login = |reason: &str| io::Error::other(format!("Login failed with reason: {reason}"));
        for refused in ["Bad credentials", "Could not validate credentials"] {
            assert!(sign_in_refused(&LibrespotError::permission_denied(login(
                refused
            ))));
        }
        for kept in [
            "Try another access point",
            "Travel restriction",
            "Premium account required",
        ] {
            assert!(
                !sign_in_refused(&LibrespotError::permission_denied(login(kept))),
                "{kept}"
            );
        }
        assert!(!sign_in_refused(&LibrespotError::unavailable(login(
            "Bad credentials"
        ))));
    }

    #[test]
    fn a_stored_sign_in_spotify_refused_is_forgotten_and_shows_signed_out() {
        let dir =
            std::env::temp_dir().join(format!("banana-spotify-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        // Made up here, never a real sign-in.
        let made_up = Credentials::with_password("nate", "made-up");
        paths.librespot_cache().unwrap().save_credentials(&made_up);
        let mut runtime =
            SpotifyRuntime::with_account_store(AccountStore::with_paths(paths.clone())).unwrap();
        assert!(runtime.account_status().0);
        // Offline or a slow access point: the sign-in stays for the next try.
        assert_eq!(
            runtime.reconnect_failed(SpotifyFailure::offline()),
            SpotifyFailure::offline()
        );
        assert!(runtime.account_status().0);
        assert!(paths.credentials_file().is_file());
        // Refused: it is forgotten, and Banana is told the account is signed out.
        assert_eq!(
            runtime.reconnect_failed(SpotifyFailure::signed_out()),
            SpotifyFailure::signed_out()
        );
        assert_eq!(runtime.account_status(), (false, None));
        assert!(!paths.credentials_file().exists());
        // With nobody signed in, every request says so, not just that it failed.
        let nobody = runtime.lookups().map(|_| ()).unwrap_err();
        assert_eq!(nobody, SpotifyFailure::signed_out());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn addon_paths_reject_relative_roots_and_clear_credentials_inside_root() {
        assert!(AddonPaths::new(PathBuf::from("relative/path")).is_err());

        let dir = std::env::temp_dir().join(format!("banana-spotify-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        paths.ensure_dirs().unwrap();
        // librespot downloads into the add-on's own folder, never into `std::env::temp_dir()`.
        assert_eq!(paths.session_config().tmp_dir, dir.join("temp"));
        assert!(paths.temp_dir.is_dir());
        let store = AccountStore::with_paths(paths.clone());
        assert_eq!(store.cached_username(), None);

        fs::write(paths.credentials_file(), b"{}").unwrap();
        let audio_blob = paths.audio_dir.join("cached.ogg");
        fs::write(&audio_blob, b"audio").unwrap();
        assert!(paths.credentials_file().is_file());
        assert!(audio_blob.is_file());
        store.clear_credentials().unwrap();
        assert!(!paths.credentials_file().exists());
        assert!(!audio_blob.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_response_maps_fields_drops_invalid_rows_dedups_and_caps_at_50() {
        let json = r#"{
            "tracks": {
                "items": [
                    {
                        "id": "4cOdK2wGLETKBW3PvgPWqT",
                        "name": "Never Gonna\nGive You Up",
                        "artists": [{"id": "0gxyHStUsqpMadRV0Di1Qt", "name": "Rick Astley"}, {"name": "Extra"}],
                        "album": {
                            "name": "Whenever You Need Somebody",
                            "images": [
                                {"url": "https://evil.example/art.jpg", "width": 300},
                                {"url": "https://i.scdn.co/image/ab67616d00001e02000000000000000000000001", "width": 300},
                                {"url": "https://i.scdn.co/image/ab67616d0000b273000000000000000000000002", "width": 640}
                            ]
                        },
                        "duration_ms": 213573,
                        "is_local": false
                    },
                    {
                        "id": "4cOdK2wGLETKBW3PvgPWqT",
                        "name": "Duplicate ID should drop",
                        "artists": [{"name": "Rick Astley"}]
                    },
                    {
                        "id": "1111111111111111111111",
                        "name": "Missing Artist",
                        "artists": []
                    },
                    {
                        "id": "2222222222222222222222",
                        "name": "Local File Track",
                        "artists": [{"name": "Someone"}],
                        "is_local": true
                    },
                    {
                        "id": "not-22-chars",
                        "name": "Bad ID",
                        "artists": [{"name": "Someone"}]
                    },
                    null
                ]
            }
        }"#;

        let tracks = parse_search_response(json.as_bytes()).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0],
            Track {
                id: "spotify:track:4cOdK2wGLETKBW3PvgPWqT".into(),
                title: "Never Gonna Give You Up".into(),
                artist: "Rick Astley, Extra".into(),
                album: Some("Whenever You Need Somebody".into()),
                duration_ms: Some(213_573),
                permalink: Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT".into()),
                artwork_url: Some(
                    "https://i.scdn.co/image/ab67616d00001e02000000000000000000000001".into()
                ),
                artists: vec![Credit {
                    id: "spotify:artist:0gxyHStUsqpMadRV0Di1Qt".into(),
                    name: "Rick Astley".into(),
                }],
            }
        );

        // Verify 50-track cap with 60 unique valid tracks.
        let mut items = Vec::new();
        for i in 0..60 {
            let id = format!("00000000000000000000{i:02}");
            items.push(format!(
                r#"{{"id":"{id}","name":"Track {i}","artists":[{{"name":"Artist {i}"}}]}}"#
            ));
        }
        let big = format!(r#"{{"tracks":{{"items":[{}]}}}}"#, items.join(","));
        let capped = parse_search_response(big.as_bytes()).unwrap();
        assert_eq!(capped.len(), MAX_TRACKS);
    }

    #[test]
    fn search_asks_the_apps_service_first() {
        let client = SpotifyClient::new(FakeHttp::default().then(200, PATHFINDER_SONG));
        let found = client.search("  daft punk ", &access()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].artists.len(), 1);
        let asked = client.http.asked.borrow();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0.url, search::PATHFINDER_URL);
        assert_eq!(asked[0].0.body, Some(search::request_body("daft punk")));
        assert_eq!(asked[0].1, "made-up");

        // A blank or overlong query asks nothing.
        for bad in ["   ", &"a".repeat(MAX_QUERY_BYTES + 1)] {
            assert_eq!(
                client.search(bad, &access()),
                Err(SpotifyFailure::unsupported())
            );
        }
    }

    #[test]
    fn a_refused_query_falls_back_to_the_web_api_and_is_not_tried_again() {
        let http = FakeHttp::default()
            .then(412, "")
            .then(200, WEB_API_SONG)
            .then(200, WEB_API_SONG);
        let client = SpotifyClient::new(http);
        for _ in 0..2 {
            let found = client.search("daft punk", &access()).unwrap();
            assert_eq!(found[0].artists[0].name, "Band");
        }
        assert_eq!(
            client.http.urls(),
            [search::PATHFINDER_URL, WEB_API_SEARCH, WEB_API_SEARCH]
        );
    }

    #[test]
    fn a_hollow_answer_is_asked_for_again() {
        let http = FakeHttp::default()
            .then(200, HOLLOW)
            .then(200, PATHFINDER_SONG);
        let client = SpotifyClient::new(http);
        assert_eq!(client.search("daft punk", &access()).unwrap().len(), 1);

        let http = FakeHttp::default()
            .then(200, HOLLOW)
            .then(200, HOLLOW)
            .then(200, HOLLOW)
            .then(200, WEB_API_SONG);
        let client = SpotifyClient::new(http);
        assert_eq!(client.search("daft punk", &access()).unwrap().len(), 1);
        assert_eq!(client.http.urls()[3], WEB_API_SEARCH);
    }

    #[test]
    fn after_a_429_nothing_goes_out_and_no_other_way_is_tried() {
        let client = SpotifyClient::new(FakeHttp::default().limited(Some("7")));
        assert_eq!(
            client.search("song", &access()),
            Err(SpotifyFailure::rate_limited(Some(7_000)))
        );
        let again = client.search("song", &access()).unwrap_err();
        assert_eq!(again.code, ErrorCode::RateLimited);
        assert!(again.retry_after_ms.is_some_and(|ms| ms <= 7_000));
        assert_eq!(client.http.urls().len(), 1);
    }

    #[test]
    fn a_song_link_is_read_from_the_metadata_service_and_never_the_web_api() {
        use crate::pages::tests::album_songs_answer;
        use librespot_protocol::extended_metadata::BatchedExtensionResponse;
        use protobuf::Message;
        let id = "0000000000000000000001";
        let nothing = BatchedExtensionResponse::default()
            .write_to_bytes()
            .unwrap();
        let http = FakeHttp::default()
            .then(200, album_songs_answer())
            // The song did not come, or cannot play in the listener's country.
            .then(200, nothing)
            .then(404, "")
            .then(500, "")
            .with(Err(SpotifyFailure::offline()));
        let client = SpotifyClient::new(http);
        let link = format!("https://open.spotify.com/track/{id}?si=xyz");
        let resolved = client.resolve(&link, &access()).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, format!("spotify:track:{id}"));
        assert_eq!(resolved[0].title, "Two");
        let urls = client.http.urls();
        assert!(urls[0].contains("/extended-metadata/"), "{}", urls[0]);
        for expected in [
            SpotifyFailure::not_found(),
            SpotifyFailure::not_found(),
            SpotifyFailure::failed(),
            SpotifyFailure::offline(),
        ] {
            assert_eq!(client.resolve(&link, &access()), Err(expected));
        }
        let playlist = format!("https://open.spotify.com/playlist/{id}");
        assert_eq!(
            client.resolve(&playlist, &access()),
            Err(SpotifyFailure::unsupported())
        );
        let urls = client.http.urls();
        assert_eq!(
            urls.len(),
            5,
            "nothing is asked for a link that is not a song"
        );
        assert!(urls.iter().all(|url| !url.contains("api.spotify.com")));
    }

    #[test]
    fn tokens_go_to_spotify_over_https_only() {
        for good in [
            search::PATHFINDER_URL,
            WEB_API_SEARCH,
            "https://gew1-spclient.spotify.com:443/extended-metadata/v0/extended-metadata",
        ] {
            assert!(spotify_url(good).is_some(), "{good}");
        }
        for bad in [
            "http://api.spotify.com/v1/search",
            "https://spotify.com.evil.test/",
            "https://evilspotify.com/",
            "https://api.spotify.com:8443/",
            "https://user@api.spotify.com/",
            "file:///C:/x",
        ] {
            assert!(spotify_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_page_takes_two_requests_and_is_kept_until_sign_out() {
        use crate::pages::tests::{ALBUM, ARTIST, album_answer, album_songs_answer, artist_answer};
        let http = FakeHttp::default()
            .then(200, album_answer())
            .then(200, album_songs_answer())
            .then(200, album_answer())
            .limited(None)
            .then(404, "");
        let client = SpotifyClient::new(http);
        let account = client.memory.account();
        let page = client.page(ALBUM, account, &access()).unwrap();
        assert_eq!(client.page(ALBUM, account, &access()), Ok(page));
        assert_eq!(
            client.http.urls(),
            ["https://gew1-spclient.spotify.com/extended-metadata/v0/extended-metadata?product=0&country=PL";
                2]
        );

        client.memory.sign_out();
        let account = client.memory.account();
        assert_eq!(
            client.page(ALBUM, account, &access()),
            Err(SpotifyFailure::rate_limited(Some(30_000)))
        );
        // Only the metadata service asked for quiet.
        assert_eq!(
            client.page(ARTIST, account, &access()).unwrap_err().code,
            ErrorCode::RateLimited
        );
        assert_eq!(client.http.urls().len(), 4);

        let client = SpotifyClient::new(FakeHttp::default().then(404, ""));
        assert_eq!(
            client.page(ARTIST, 0, &access()),
            Err(SpotifyFailure::not_found())
        );
        // An artist without songs or releases needs no second request.
        let client = SpotifyClient::new(FakeHttp::default().then(200, artist_answer(&[], &[])));
        assert!(client.page(ARTIST, 0, &access()).is_ok());
    }

    /// A waiting sign-in is shown until it ends, and signing out drops it.
    #[test]
    fn a_waiting_sign_in_is_reported_until_it_ends_or_is_cancelled() {
        let dir = std::env::temp_dir().join(format!("banana-spotify-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        let mut runtime =
            SpotifyRuntime::with_account_store(AccountStore::with_paths(paths)).unwrap();
        let waiting = |runtime: &mut SpotifyRuntime, task| {
            runtime.pending = Some(PendingSignIn {
                url: "https://spotify.com/pair".into(),
                code: Some("ABCD".into()),
                task,
            });
        };

        let task = runtime.rt.spawn(std::future::pending());
        waiting(&mut runtime, task);
        let view = AccountView::waiting("https://spotify.com/pair".into(), Some("ABCD".into()));
        assert_eq!(runtime.status(), view);
        assert_eq!(runtime.sign_in(), Ok(view));
        runtime.sign_out().unwrap();
        assert_eq!(runtime.status().link, None);

        // A sign-in that failed leaves the user signed out.
        let task = runtime.rt.spawn(async { None });
        waiting(&mut runtime, task);
        while !runtime.pending.as_ref().unwrap().task.is_finished() {
            std::thread::yield_now();
        }
        let status = runtime.status();
        assert_eq!((status.signed_in, status.link), (false, None));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_is_made_inside_the_runtime() {
        let runtime = SpotifyRuntime::with_account_store(AccountStore { paths: None }).unwrap();
        let _runtime = runtime.rt.enter();
        Session::new(SessionConfig::default(), None).shutdown();
    }

    #[test]
    fn runtime_handles_signed_out_account_and_validation_offline() {
        let dir = std::env::temp_dir().join(format!("banana-spotify-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        let mut runtime = SpotifyRuntime::with_account_store(AccountStore::with_paths(paths))
            .expect("runtime builds offline");

        assert_eq!(runtime.account_status(), (false, None));
        assert_eq!(
            runtime.status(),
            AccountView {
                signed_in: false,
                display: None,
                link: None
            }
        );
        runtime.sign_out().unwrap();
        // The runtime drives its own timers from `Handle::block_on`, which the HTTP transport uses.
        runtime
            .handle()
            .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });

        // Signed out there is no session to ask with, and Banana is told so.
        assert_eq!(runtime.lookups().err(), Some(SpotifyFailure::signed_out()));
        assert_eq!(
            runtime.kept_page("spotify:artist:0gxyHStUsqpMadRV0Di1Qt"),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
