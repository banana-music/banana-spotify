//! Spotify session management under `BANANA_ADDON_DATA`, `login5` token retrieval, Spotify Web
//! API search/resolve mapping, track link parsing, and `librespot` backend checks.
//!
//! All credentials and audio cache files stay strictly inside `BANANA_ADDON_DATA`. No password,
//! access token, or secret is ever logged or written outside that directory.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::SessionConfig;
use librespot_core::session::Session;
use librespot_oauth::DeviceAuthClientBuilder;
use librespot_playback::audio_backend;
use serde::Deserialize;
use tokio::task::JoinHandle;
use url::Url;

use crate::protocol::{
    ErrorCode, MAX_QUERY_BYTES, MAX_TRACKS, MAX_URL_BYTES, Track, is_sign_in_url, is_user_code,
};

/// Environment variable set by Banana pointing to this add-on's writable AppContainer directory.
pub const DATA_DIR_ENV: &str = "BANANA_ADDON_DATA";
const CREDENTIALS_SUBDIR: &str = "credentials";
const AUDIO_SUBDIR: &str = "audio";
const CREDENTIALS_FILE: &str = "credentials.json";
const SPOTIFY_ID_LEN: usize = 22;
const MAX_FIELD_BYTES: usize = 512;
const MAX_DURATION_MS: u64 = 86_400_000;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AUDIO_CACHE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
const SPOTIFY_API_HOST: &str = "api.spotify.com";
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
}

/// Paths owned by this add-on inside `BANANA_ADDON_DATA`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddonPaths {
    pub root: PathBuf,
    pub credentials_dir: PathBuf,
    pub audio_dir: PathBuf,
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
            root,
        })
    }

    /// Reads `BANANA_ADDON_DATA` from the process environment, if set and absolute.
    pub fn from_env() -> Option<Self> {
        let dir = std::env::var_os(DATA_DIR_ENV)?;
        Self::new(PathBuf::from(dir)).ok()
    }

    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.credentials_dir)?;
        fs::create_dir_all(&self.audio_dir)?;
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

    /// Removes stored `librespot` credentials and cached audio files from `BANANA_ADDON_DATA`.
    pub fn clear_credentials(&self) -> io::Result<()> {
        let Some(paths) = &self.paths else {
            return Ok(());
        };
        let file = paths.credentials_file();
        if file.exists() {
            remove_file_if_present(&file)?;
        }
        if paths.audio_dir.is_dir() {
            remove_dir_contents(&paths.audio_dir)?;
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

/// Transport abstraction for Spotify Web API `GET` requests.
pub trait SpotifyHttp {
    fn get(&self, url: &str, bearer_token: &str) -> Result<HttpResponse, SpotifyFailure>;
}

/// Live `reqwest` HTTP transport bound to a `tokio` runtime handle, restricted to HTTPS on
/// `api.spotify.com` with a 10-second timeout and 4 MiB response cap.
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

impl SpotifyHttp for RealSpotifyHttp {
    fn get(&self, url: &str, bearer_token: &str) -> Result<HttpResponse, SpotifyFailure> {
        let parsed = Url::parse(url).map_err(|_| SpotifyFailure::unsupported())?;
        if parsed.scheme() != "https" || parsed.host_str() != Some(SPOTIFY_API_HOST) {
            return Err(SpotifyFailure::unsupported());
        }
        self.handle.block_on(async {
            let mut response = self
                .client
                .get(parsed)
                .bearer_auth(bearer_token)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|err| {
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
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| SpotifyFailure::failed())?
            {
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

/// Spotify Web API client parameterized by `SpotifyHttp` so search and resolve mapping can be
/// unit-tested offline.
#[derive(Clone, Debug)]
pub struct SpotifyClient<H> {
    http: H,
}

impl<H: SpotifyHttp> SpotifyClient<H> {
    pub fn new(http: H) -> Self {
        Self { http }
    }

    pub fn search(&self, query: &str, bearer_token: &str) -> Result<Vec<Track>, SpotifyFailure> {
        let trimmed = validate_query(query)?;
        let limit = MAX_TRACKS.to_string();
        let url = Url::parse_with_params(
            "https://api.spotify.com/v1/search",
            [("type", "track"), ("q", trimmed), ("limit", limit.as_str())],
        )
        .map_err(|_| SpotifyFailure::failed())?;

        let response = self.http.get(url.as_str(), bearer_token)?;
        match response.status {
            200 => parse_search_response(&response.body),
            429 => Err(SpotifyFailure::rate_limited(parse_retry_after_ms(
                response.retry_after.as_deref(),
            ))),
            404 => Err(SpotifyFailure::not_found()),
            _ => Err(SpotifyFailure::failed()),
        }
    }

    pub fn resolve(&self, input: &str, bearer_token: &str) -> Result<Vec<Track>, SpotifyFailure> {
        let track_id = parse_track_id(input).ok_or_else(SpotifyFailure::unsupported)?;
        let url = format!("https://api.spotify.com/v1/tracks/{track_id}");

        let response = self.http.get(&url, bearer_token)?;
        match response.status {
            200 => {
                let track =
                    parse_track_response(&response.body)?.ok_or_else(SpotifyFailure::not_found)?;
                Ok(vec![track])
            }
            404 => Err(SpotifyFailure::not_found()),
            429 => Err(SpotifyFailure::rate_limited(parse_retry_after_ms(
                response.retry_after.as_deref(),
            ))),
            _ => Err(SpotifyFailure::failed()),
        }
    }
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
    name: Option<String>,
}

#[derive(Deserialize)]
struct ApiAlbum {
    name: Option<String>,
    #[serde(default)]
    images: Vec<ApiImage>,
}

#[derive(Deserialize)]
struct ApiImage {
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

/// Parses a Spotify `/v1/tracks/{id}` JSON body into a single Banana `Track`, or `Ok(None)` when
/// required fields are missing or invalid.
pub fn parse_track_response(body: &[u8]) -> Result<Option<Track>, SpotifyFailure> {
    let item: ApiTrack = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    Ok(map_api_track(item))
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
    let artists: Vec<String> = item
        .artists
        .into_iter()
        .filter_map(|artist| artist.name.as_deref().and_then(clean_text))
        .collect();
    if artists.is_empty() {
        return None;
    }
    let artist = truncate_utf8(&artists.join(", "), MAX_FIELD_BYTES);
    if artist.is_empty() {
        return None;
    }

    let (album, artwork_url) = match item.album {
        Some(album) => (
            album.name.as_deref().and_then(clean_text),
            pick_artwork_url(&album.images),
        ),
        None => (None, None),
    };

    let duration_ms = item
        .duration_ms
        .filter(|ms| (1..=MAX_DURATION_MS).contains(ms))
        .and_then(|ms| u32::try_from(ms).ok());

    Some(Track {
        id: format!("spotify:track:{raw_id}"),
        title,
        artist,
        album,
        duration_ms,
        permalink: Some(format!("https://open.spotify.com/track/{raw_id}")),
        artwork_url,
    })
}

fn clean_text(raw: &str) -> Option<String> {
    let filtered: String = raw
        .chars()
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

fn pick_artwork_url(images: &[ApiImage]) -> Option<String> {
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
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "i.scdn.co" && host != "mosaic.scdn.co" {
        return None;
    }
    Some(parsed.to_string())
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

/// A sign-in the user has not finished yet. The task ends with a connected session, or without one.
struct PendingSignIn {
    url: String,
    code: Option<String>,
    task: JoinHandle<Option<Session>>,
}

/// Live runtime coordinating `librespot` `Session`, `login5` token exchange, device sign-in and Spotify Web API
/// search/resolve for the stdio loop.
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
            let session = self.connected_session()?;
            return Ok(AccountView::signed_in(sanitize_display(
                &session.username(),
            )));
        }
        let cache = self.cache()?;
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
            let session = Session::new(SessionConfig::default(), Some(cache));
            let credentials = Credentials::with_access_token(token.access_token);
            tokio::time::timeout(SESSION_TIMEOUT, session.connect(credentials, true))
                .await
                .ok()?
                .ok()?;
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
        self.account.clear_credentials()
    }

    /// Searches Spotify tracks using the signed-in `librespot` session's `login5` bearer token.
    pub fn search(&mut self, query: &str) -> Result<Vec<Track>, SpotifyFailure> {
        let trimmed = validate_query(query)?;
        let token = self.login5_access_token()?;
        self.client.search(trimmed, &token)
    }

    /// Resolves a Spotify track link or URI using the signed-in `librespot` session's `login5`
    /// bearer token.
    pub fn resolve(&mut self, url: &str) -> Result<Vec<Track>, SpotifyFailure> {
        let _ = parse_track_id(url).ok_or_else(SpotifyFailure::unsupported)?;
        let token = self.login5_access_token()?;
        self.client.resolve(url, &token)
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
        if let Some(session) = &self.session
            && !session.is_invalid()
        {
            return Ok(session.clone());
        }
        let credentials = self
            .account
            .load_credentials()
            .ok_or_else(SpotifyFailure::failed)?;
        let cache = self.cache()?;
        // `Session::new` needs the runtime to be current.
        let session = {
            let _runtime = self.rt.enter();
            Session::new(SessionConfig::default(), Some(cache))
        };
        self.rt
            .block_on(async {
                tokio::time::timeout(SESSION_TIMEOUT, session.connect(credentials, false)).await
            })
            .map_err(|_| SpotifyFailure::offline())?
            .map_err(|_| SpotifyFailure::failed())?;
        self.replace_session(session.clone());
        Ok(session)
    }

    fn login5_access_token(&mut self) -> Result<String, SpotifyFailure> {
        let session = self.connected_session()?;
        let token = self
            .rt
            .block_on(async {
                tokio::time::timeout(SESSION_TIMEOUT, session.login5().auth_token()).await
            })
            .map_err(|_| SpotifyFailure::offline())?
            .map_err(|_| SpotifyFailure::failed())?;
        Ok(token.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeHttp {
        response: Result<HttpResponse, SpotifyFailure>,
        last_url: RefCell<Option<String>>,
        last_token: RefCell<Option<String>>,
    }

    impl FakeHttp {
        fn ok(body: &str) -> Self {
            Self {
                response: Ok(HttpResponse {
                    status: 200,
                    retry_after: None,
                    body: body.as_bytes().to_vec(),
                }),
                last_url: RefCell::new(None),
                last_token: RefCell::new(None),
            }
        }

        fn status(status: u16, retry_after: Option<&str>) -> Self {
            Self {
                response: Ok(HttpResponse {
                    status,
                    retry_after: retry_after.map(str::to_owned),
                    body: Vec::new(),
                }),
                last_url: RefCell::new(None),
                last_token: RefCell::new(None),
            }
        }

        fn err(failure: SpotifyFailure) -> Self {
            Self {
                response: Err(failure),
                last_url: RefCell::new(None),
                last_token: RefCell::new(None),
            }
        }
    }

    impl SpotifyHttp for FakeHttp {
        fn get(&self, url: &str, bearer_token: &str) -> Result<HttpResponse, SpotifyFailure> {
            *self.last_url.borrow_mut() = Some(url.to_owned());
            *self.last_token.borrow_mut() = Some(bearer_token.to_owned());
            self.response.clone()
        }
    }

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
    fn addon_paths_reject_relative_roots_and_clear_credentials_inside_root() {
        assert!(AddonPaths::new(PathBuf::from("relative/path")).is_err());

        let dir = std::env::temp_dir().join(format!("banana-spotify-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        paths.ensure_dirs().unwrap();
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
                        "artists": [{"name": "Rick Astley"}, {"name": "Extra"}],
                        "album": {
                            "name": "Whenever You Need Somebody",
                            "images": [
                                {"url": "https://evil.example/art.jpg", "width": 300},
                                {"url": "https://i.scdn.co/image/ab67616d00001e02small", "width": 300},
                                {"url": "https://i.scdn.co/image/ab67616d0000b273large", "width": 640}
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
                artwork_url: Some("https://i.scdn.co/image/ab67616d00001e02small".into()),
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
    fn client_search_and_resolve_validate_inputs_and_map_http_errors() {
        let ok_http = FakeHttp::ok(
            r#"{"tracks":{"items":[{"id":"4cOdK2wGLETKBW3PvgPWqT","name":"Song","artists":[{"name":"Band"}]}]}}"#,
        );
        let client = SpotifyClient::new(ok_http);
        let found = client.search("  daft punk ", "tok-123").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            client.http.last_url.borrow().as_deref(),
            Some("https://api.spotify.com/v1/search?type=track&q=daft+punk&limit=50")
        );
        assert_eq!(client.http.last_token.borrow().as_deref(), Some("tok-123"));

        // Blank or overlong query fails before touching HTTP.
        let untouched = FakeHttp::status(500, None);
        let c = SpotifyClient::new(untouched);
        assert_eq!(c.search("   ", "tok"), Err(SpotifyFailure::unsupported()));
        assert_eq!(
            c.search(&"a".repeat(MAX_QUERY_BYTES + 1), "tok"),
            Err(SpotifyFailure::unsupported())
        );
        assert_eq!(
            c.resolve(
                "https://open.spotify.com/playlist/4cOdK2wGLETKBW3PvgPWqT",
                "tok"
            ),
            Err(SpotifyFailure::unsupported())
        );
        assert!(c.http.last_url.borrow().is_none());

        // HTTP status mapping.
        let limited = SpotifyClient::new(FakeHttp::status(429, Some("7")));
        assert_eq!(
            limited.search("song", "tok"),
            Err(SpotifyFailure::rate_limited(Some(7_000)))
        );

        let missing = SpotifyClient::new(FakeHttp::status(404, None));
        assert_eq!(
            missing.resolve("spotify:track:4cOdK2wGLETKBW3PvgPWqT", "tok"),
            Err(SpotifyFailure::not_found())
        );

        let offline = SpotifyClient::new(FakeHttp::err(SpotifyFailure::offline()));
        assert_eq!(
            offline.search("song", "tok"),
            Err(SpotifyFailure::offline())
        );

        // Resolve happy path.
        let track_http = FakeHttp::ok(
            r#"{"id":"4cOdK2wGLETKBW3PvgPWqT","name":"Track","artists":[{"name":"Artist"}],"duration_ms":180000}"#,
        );
        let resolver = SpotifyClient::new(track_http);
        let resolved = resolver
            .resolve(
                "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=xyz",
                "tok-9",
            )
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, "spotify:track:4cOdK2wGLETKBW3PvgPWqT");
        assert_eq!(
            resolver.http.last_url.borrow().as_deref(),
            Some("https://api.spotify.com/v1/tracks/4cOdK2wGLETKBW3PvgPWqT")
        );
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

        // Validation errors return Unsupported even when signed out.
        assert_eq!(runtime.search("   "), Err(SpotifyFailure::unsupported()));
        assert_eq!(
            runtime.resolve("https://example.com/track/4cOdK2wGLETKBW3PvgPWqT"),
            Err(SpotifyFailure::unsupported())
        );

        // Valid signed-out requests fail honestly without a token.
        assert_eq!(runtime.search("test"), Err(SpotifyFailure::failed()));
        assert_eq!(
            runtime.resolve("spotify:track:4cOdK2wGLETKBW3PvgPWqT"),
            Err(SpotifyFailure::failed())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
