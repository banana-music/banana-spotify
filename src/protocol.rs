//! The stdio protocol between Banana and this add-on.
//!
//! Each frame is a 4-byte little-endian length followed by UTF-8 JSON: one object with a `type`.
//! Host frames are at most 64 KiB and add-on frames at most 1 MiB. Unknown types and unknown fields
//! are refused in both directions. Mirrors `docs/addons.md` in `banana-music/banana`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};

pub const PROTOCOL: u32 = 1;
pub const MAX_TO_ADDON: usize = 64 * 1024;
pub const MAX_FROM_ADDON: usize = 1024 * 1024;
pub const MAX_TRACKS: usize = 50;
pub const MAX_COLLECTIONS: usize = 50;
/// The most releases of others an artist's page may hold, beside [`MAX_COLLECTIONS`] of the artist's own.
pub const MAX_APPEARS_ON: usize = 20;
/// The most credited artists on one track or release.
pub const MAX_CREDITS: usize = 20;
pub const MAX_QUERY_BYTES: usize = 120;
pub const MAX_URL_BYTES: usize = 500;
pub const MAX_USER_CODE_CHARS: usize = 32;
pub const MAX_DURATION_MS: u32 = 24 * 60 * 60 * 1000;
pub const CAPABILITIES: [&str; 7] = [
    "search",
    "resolve",
    "browse",
    "browseTracks",
    "account",
    "play",
    "library",
];
/// The longest `next` cursor Banana takes back.
pub const MAX_CURSOR_BYTES: usize = 400;

/// Whether `value` is a cursor Banana takes: printable ASCII without quotes or angle brackets.
pub fn is_cursor(value: &str) -> bool {
    (1..=MAX_CURSOR_BYTES).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>' | b'"' | b'\''))
}

/// The optional fields the Banana that started this add-on reads. Banana names them in `BANANA_ADDON_FEATURES`, one word
/// each. A Banana that does not know a field refuses the whole message, so it only goes out when its word is there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    pub artists: bool,
    pub release_date: bool,
    pub appears_on: bool,
    /// `reason` on a failed play.
    pub playback_reason: bool,
    /// `bannerUrl` on the artist of an `artist` answer.
    pub artist_banner: bool,
    /// The reasons `outputBusy` and `noOutput` on a failed play, with `playback_reason`.
    pub output_reason: bool,
    /// `isrc` on a track: Listen together finds the same recording on another service by it.
    pub isrc: bool,
    /// `coverOnly` on this add-on's `hello`, and with it on a `collection` request for a picture alone.
    pub cover_only: bool,
    /// `quality` on this add-on's `hello`, and with it the message of that name.
    pub quality: bool,
}

impl Features {
    pub fn from_env() -> Self {
        Self::parse(&std::env::var("BANANA_ADDON_FEATURES").unwrap_or_default())
    }

    pub fn parse(words: &str) -> Self {
        let has = |word| words.split_ascii_whitespace().any(|one| one == word);
        Self {
            artists: has("artists"),
            release_date: has("releaseDate"),
            appears_on: has("appearsOn"),
            playback_reason: has("playbackReason"),
            artist_banner: has("artistBanner"),
            output_reason: has("outputReason"),
            isrc: has("isrc"),
            cover_only: has("coverOnly"),
            quality: has("quality"),
        }
    }

    /// Whether a `collection` request with this `coverOnly` is for a page the user opened. A Banana without the word reads
    /// pictures with the same request as pages, so there none counts as opened.
    pub fn is_opened(self, cover_only: bool) -> bool {
        self.cover_only && !cover_only
    }
}

/// Whether `url` is a sign-in address Banana accepts: HTTPS, a plain host name and URL characters only.
pub fn is_sign_in_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    url.len() <= MAX_URL_BYTES
        && url
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/?#=&%+".contains(&b))
        && host.contains('.')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// Whether `code` is a user code Banana accepts.
pub fn is_user_code(code: &str) -> bool {
    (1..=MAX_USER_CODE_CHARS).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b' ')
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Banana to the add-on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HostMessage {
    Hello {
        protocol: u32,
        banana: String,
    },
    Search {
        id: u32,
        query: String,
    },
    Resolve {
        id: u32,
        url: String,
    },
    /// An artist's page. The reference is `spotify:artist:<id>`.
    Artist {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
    },
    /// An album's or a playlist's page. The reference is `spotify:album:<id>` or `spotify:playlist:<id>`. With `cover_only`
    /// Banana wants its picture alone and nobody opened it. An older Banana never says so: see [`Features::is_opened`].
    Collection {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
        #[serde(default)]
        cover_only: bool,
    },
    /// One page of the songs of a page, a playlist's here. `cursor` is the `next` of the page before.
    ArtistTracks {
        id: u32,
        #[serde(rename = "ref")]
        target: String,
        #[serde(default)]
        cursor: Option<String>,
    },
    Account {
        id: u32,
        action: AccountAction,
    },
    /// One page of a list of the signed-in account. `cursor` is the `next` of the page before.
    Library {
        id: u32,
        list: LibraryList,
        #[serde(default)]
        cursor: Option<String>,
    },
    /// Start a track. `id` names this play: every later playback message and event carries it.
    Play {
        id: u32,
        track: String,
        position_ms: u32,
    },
    Pause {
        id: u32,
    },
    Resume {
        id: u32,
    },
    Stop {
        id: u32,
    },
    Seek {
        id: u32,
        position_ms: u32,
    },
    Volume {
        id: u32,
        percent: u8,
    },
    /// The most kbps to ask Spotify for, from the next play on: 96, 160 or 320. Only a Banana that names `quality` sends it.
    Quality {
        kbps: u16,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlaybackState {
    Playing,
    Paused,
    Ended,
    Failed,
}

/// Why a play failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FailReason {
    /// Spotify refused the song's key. Banana can then play the account's songs another way.
    KeyRefused,
    /// The system's sound output is held by another program for itself, so nothing else can play on it.
    OutputBusy,
    /// The system has no sound output.
    NoOutput,
}

impl FailReason {
    /// Whether a Banana that reads `features` knows this reason.
    fn known_to(self, features: Features) -> bool {
        match self {
            Self::KeyRefused => features.playback_reason,
            Self::OutputBusy | Self::NoOutput => features.playback_reason && features.output_reason,
        }
    }
}

/// The lists Banana can ask for. This add-on has liked songs and the account's playlists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LibraryList {
    Likes,
    Playlists,
    LikedPlaylists,
    Following,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountAction {
    Status,
    SignIn,
    SignOut,
}

/// A credited artist: `spotify:artist:<id>`, which opens their page, and the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Credit {
    pub id: String,
    pub name: String,
}

/// The artist of an `artist` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// The wide picture at the top of the artist's page. Needs `artist_banner` in [`Features`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReleaseKind {
    Album,
    Ep,
    Single,
    /// Only in a `collection` answer for a playlist and in the list of the account's playlists.
    Playlist,
}

/// An album, EP or single: one of an artist's releases, or the subject of a `collection` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub kind: ReleaseKind,
    pub artist: String,
    /// Only in a `collection` answer. Banana refuses it in an artist's releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_permalink: Option<String>,
    pub permalink: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<String>,
    /// Needs `release_date` in [`Features`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    /// On an artist's page: someone else's release that this artist is on. Needs `appears_on` in [`Features`]; without
    /// it such a release is left out, because it would pass for the artist's own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub appears_on: bool,
    /// Needs `artists` in [`Features`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<Credit>,
}

/// One track of an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Track {
    /// The recording's ISRC, as twelve upper-case letters and digits, where the metadata service gives it. Needs `isrc`
    /// in [`Features`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permalink: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    /// Needs `artists` in [`Features`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<Credit>,
}

/// An ISRC in the one form Banana takes: two letters, three letters or digits, seven digits, upper case, no hyphens.
pub fn clean_isrc(raw: &str) -> Option<String> {
    let code: String = raw
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let bytes = code.as_bytes();
    let fine = bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && bytes[5..].iter().all(u8::is_ascii_digit);
    fine.then_some(code)
}

/// The add-on to Banana.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AddonMessage {
    Hello {
        protocol: u32,
        capabilities: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Asks Banana for `coverOnly` on its `collection` requests. Needs `cover_only` in [`Features`].
        #[serde(default, skip_serializing_if = "is_false")]
        cover_only: bool,
        /// Asks Banana for `quality`. Needs `quality` in [`Features`].
        #[serde(default, skip_serializing_if = "is_false")]
        quality: bool,
    },
    Results {
        id: u32,
        tracks: Vec<Track>,
    },
    Artist {
        id: u32,
        artist: Artist,
        tracks: Vec<Track>,
        collections: Vec<Release>,
    },
    Collection {
        id: u32,
        collection: Release,
        tracks: Vec<Track>,
    },
    Account {
        id: u32,
        signed_in: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needs: Option<AccountNeed>,
        /// Where the user finishes signing in, while a sign-in waits for them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth_url: Option<String>,
        /// The code to enter there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_code: Option<String>,
    },
    /// A page of liked songs, newest first, or of the account's playlists. `next` asks for the page after; it is left out
    /// after the last one.
    Library {
        id: u32,
        tracks: Vec<Track>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        collections: Vec<Release>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        /// The list goes on past what the add-on could reach.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        incomplete: bool,
    },
    /// A page of the songs of a playlist. `next` and `incomplete` are as in `Library`.
    ArtistTracks {
        id: u32,
        tracks: Vec<Track>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        incomplete: bool,
    },
    /// What the play `id` is doing.
    Playback {
        id: u32,
        state: PlaybackState,
        position_ms: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u32>,
        /// Why a play failed, when the add-on knows. Needs `playback_reason` in [`Features`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<FailReason>,
    },
    Error {
        id: u32,
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountNeed {
    Premium,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    Offline,
    RateLimited,
    NotFound,
    Unsupported,
    Failed,
    /// Only in answer to `library`: nobody is signed in, or Spotify no longer takes the sign-in.
    SignedOut,
}

fn tracks_fit(tracks: &[Track]) -> bool {
    tracks.len() <= MAX_TRACKS
        && tracks
            .iter()
            .all(|track| track.artists.len() <= MAX_CREDITS)
}

impl AddonMessage {
    /// The same message without the optional fields this Banana does not read.
    pub fn for_features(mut self, features: Features) -> Self {
        if let Self::Hello {
            cover_only,
            quality,
            ..
        } = &mut self
        {
            *cover_only &= features.cover_only;
            *quality &= features.quality;
        }
        if let Self::Playback { reason, .. } = &mut self {
            *reason = reason.filter(|reason| reason.known_to(features));
        }
        if let Self::Artist {
            artist,
            collections,
            ..
        } = &mut self
        {
            if !features.appears_on {
                collections.retain(|one| !one.appears_on);
            }
            if !features.artist_banner {
                artist.banner_url = None;
            }
        }
        let (tracks, releases): (&mut [Track], &mut [Release]) = match &mut self {
            Self::Results { tracks, .. } | Self::ArtistTracks { tracks, .. } => (tracks, &mut []),
            Self::Library {
                tracks,
                collections,
                ..
            } => (tracks, collections),
            Self::Artist {
                tracks,
                collections,
                ..
            } => (tracks, collections),
            Self::Collection {
                collection, tracks, ..
            } => (tracks, std::slice::from_mut(collection)),
            _ => return self,
        };
        if !features.isrc {
            tracks.iter_mut().for_each(|track| track.isrc = None);
        }
        if !features.artists {
            tracks.iter_mut().for_each(|track| track.artists.clear());
            releases.iter_mut().for_each(|one| one.artists.clear());
        }
        if !features.release_date {
            releases.iter_mut().for_each(|one| one.release_date = None);
        }
        self
    }

    pub fn is_bounded(&self) -> bool {
        match self {
            Self::Hello {
                protocol,
                capabilities,
                name,
                ..
            } => {
                *protocol == PROTOCOL
                    && capabilities.len() <= 8
                    && capabilities
                        .iter()
                        .all(|c| CAPABILITIES.contains(&c.as_str()))
                    && name.as_ref().is_none_or(|n| n.chars().count() <= 60)
            }
            Self::Results { tracks, .. } => tracks_fit(tracks),
            Self::Library {
                tracks,
                collections,
                next,
                ..
            } => {
                tracks_fit(tracks)
                    && collections.len() <= MAX_COLLECTIONS
                    && collections.iter().all(|one| {
                        one.kind == ReleaseKind::Playlist
                            && !one.appears_on
                            && one.artists.is_empty()
                    })
                    && next.as_deref().is_none_or(is_cursor)
            }
            Self::ArtistTracks { tracks, next, .. } => {
                tracks_fit(tracks) && next.as_deref().is_none_or(is_cursor)
            }
            Self::Artist {
                tracks,
                collections,
                ..
            } => {
                let guest = collections.iter().filter(|one| one.appears_on).count();
                tracks_fit(tracks)
                    && guest <= MAX_APPEARS_ON
                    && collections.len() - guest <= MAX_COLLECTIONS
                    && collections
                        .iter()
                        .all(|one| one.artists.len() <= MAX_CREDITS)
            }
            Self::Collection {
                collection, tracks, ..
            } => tracks_fit(tracks) && collection.artists.len() <= MAX_CREDITS,
            Self::Account {
                signed_in,
                display,
                auth_url,
                user_code,
                ..
            } => {
                display.as_ref().is_none_or(|d| d.chars().count() <= 60)
                    && auth_url.as_deref().is_none_or(is_sign_in_url)
                    && user_code.as_deref().is_none_or(is_user_code)
                    && (user_code.is_none() || auth_url.is_some())
                    && !(*signed_in && auth_url.is_some())
            }
            Self::Playback {
                position_ms,
                duration_ms,
                ..
            } => {
                *position_ms <= MAX_DURATION_MS
                    && duration_ms.is_none_or(|duration| duration <= MAX_DURATION_MS)
            }
            Self::Error { .. } => true,
        }
    }
}

pub fn decode_addon(body: &[u8]) -> Result<AddonMessage, FrameError> {
    let message: AddonMessage = serde_json::from_slice(body).map_err(|_| FrameError::Malformed)?;
    if message.is_bounded() {
        Ok(message)
    } else {
        Err(FrameError::Malformed)
    }
}

/// Decodes one host frame body, checking exact keys on every variant including unit `shutdown`.
pub fn decode_host(body: &[u8]) -> Result<HostMessage, FrameError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| FrameError::Malformed)?;
    let object = value.as_object().ok_or(FrameError::Malformed)?;
    let expected: &[&str] = match object.get("type").and_then(serde_json::Value::as_str) {
        Some("hello") => &["type", "protocol", "banana"],
        Some("search") => &["type", "id", "query"],
        Some("resolve") => &["type", "id", "url"],
        Some("collection") if object.contains_key("coverOnly") => {
            &["type", "id", "ref", "coverOnly"]
        }
        Some("artist" | "collection") => &["type", "id", "ref"],
        Some("account") => &["type", "id", "action"],
        Some("artistTracks") if object.contains_key("cursor") => &["type", "id", "ref", "cursor"],
        Some("artistTracks") => &["type", "id", "ref"],
        Some("library") if object.contains_key("cursor") => &["type", "id", "list", "cursor"],
        Some("library") => &["type", "id", "list"],
        Some("play") => &["type", "id", "track", "positionMs"],
        Some("pause" | "resume" | "stop") => &["type", "id"],
        Some("seek") => &["type", "id", "positionMs"],
        Some("volume") => &["type", "id", "percent"],
        Some("quality") => &["type", "kbps"],
        Some("shutdown") => &["type"],
        _ => return Err(FrameError::Malformed),
    };
    if object.len() != expected.len() || !object.keys().all(|k| expected.contains(&k.as_str())) {
        return Err(FrameError::Malformed);
    }
    serde_json::from_value(value).map_err(|_| FrameError::Malformed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    Broken,
    TooLarge,
    Malformed,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broken => f.write_str("broken frame"),
            Self::TooLarge => f.write_str("frame too large"),
            Self::Malformed => f.write_str("malformed message"),
        }
    }
}

pub fn encode_frame(message: &AddonMessage) -> Result<Vec<u8>, FrameError> {
    if !message.is_bounded() {
        return Err(FrameError::Malformed);
    }
    let body = serde_json::to_vec(message).map_err(|_| FrameError::Malformed)?;
    if body.len() > MAX_FROM_ADDON {
        return Err(FrameError::TooLarge);
    }
    let length = u32::try_from(body.len()).map_err(|_| FrameError::TooLarge)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    max: usize,
}

impl<R: Read> FrameReader<R> {
    pub fn new(inner: R, max: usize) -> Self {
        Self { inner, max }
    }

    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        let mut length = [0u8; 4];
        let mut filled = 0;
        while filled < length.len() {
            match self.inner.read(&mut length[filled..]) {
                Ok(0) if filled == 0 => return Ok(None),
                Ok(0) => return Err(FrameError::Broken),
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(FrameError::Broken),
            }
        }
        let length = u32::from_le_bytes(length) as usize;
        if length > self.max {
            return Err(FrameError::TooLarge);
        }
        let mut body = vec![0u8; length];
        self.inner
            .read_exact(&mut body)
            .map_err(|_| FrameError::Broken)?;
        Ok(Some(body))
    }
}

pub fn write_frame(writer: &mut impl Write, frame: &[u8]) -> io::Result<()> {
    writer.write_all(frame)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(body: &str) -> Vec<u8> {
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        frame
    }

    #[test]
    fn host_golden_frames_decode_cleanly() {
        assert_eq!(
            decode_host(br#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#).unwrap(),
            HostMessage::Hello {
                protocol: 1,
                banana: "0.1.0".into(),
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"account","id":3,"action":"status"}"#).unwrap(),
            HostMessage::Account {
                id: 3,
                action: AccountAction::Status,
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"account","id":4,"action":"signOut"}"#).unwrap(),
            HostMessage::Account {
                id: 4,
                action: AccountAction::SignOut,
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"shutdown"}"#).unwrap(),
            HostMessage::Shutdown
        );
    }

    #[test]
    fn only_a_banana_that_marks_its_cover_reads_is_told_and_believed() {
        let hello = AddonMessage::Hello {
            protocol: PROTOCOL,
            capabilities: vec!["browse".into()],
            name: None,
            cover_only: true,
            quality: true,
        };
        let sent = |words| {
            let frame = encode_frame(&hello.clone().for_features(Features::parse(words)));
            String::from_utf8(frame.unwrap()[4..].to_vec()).unwrap()
        };
        assert_eq!(
            sent("artists coverOnly"),
            r#"{"type":"hello","protocol":1,"capabilities":["browse"],"coverOnly":true}"#
        );
        assert_eq!(
            sent("quality"),
            r#"{"type":"hello","protocol":1,"capabilities":["browse"],"quality":true}"#
        );
        // A Banana that does not know the field would stop the add-on for it.
        for older in ["", "artists releaseDate outputReason"] {
            assert_eq!(
                sent(older),
                r#"{"type":"hello","protocol":1,"capabilities":["browse"]}"#
            );
            assert!(
                !Features::parse(older).is_opened(false),
                "it may be a cover"
            );
        }
        let marks = Features::parse("coverOnly");
        assert!(marks.is_opened(false));
        assert!(!marks.is_opened(true));
    }

    #[test]
    fn the_quality_is_one_number_and_nothing_else() {
        assert_eq!(
            decode_host(br#"{"type":"quality","kbps":320}"#).unwrap(),
            HostMessage::Quality { kbps: 320 }
        );
        for bad in [
            &br#"{"type":"quality"}"#[..],
            br#"{"type":"quality","kbps":"320"}"#,
            br#"{"type":"quality","id":1,"kbps":320}"#,
        ] {
            assert_eq!(decode_host(bad), Err(FrameError::Malformed));
        }
    }

    #[test]
    fn addon_hello_and_account_golden_frames_match_host_contract() {
        let hello = AddonMessage::Hello {
            protocol: PROTOCOL,
            capabilities: vec!["account".into()],
            name: Some("Spotify (unofficial)".into()),
            cover_only: false,
            quality: false,
        };
        let expected = r#"{"type":"hello","protocol":1,"capabilities":["account"],"name":"Spotify (unofficial)"}"#;
        assert_eq!(encode_frame(&hello).unwrap(), framed(expected));
        assert_eq!(decode_addon(expected.as_bytes()).unwrap(), hello);

        let account = AddonMessage::Account {
            id: 3,
            signed_in: false,
            display: None,
            needs: Some(AccountNeed::Premium),
            auth_url: None,
            user_code: None,
        };
        let expected_account = r#"{"type":"account","id":3,"signedIn":false,"needs":"premium"}"#;
        assert_eq!(encode_frame(&account).unwrap(), framed(expected_account));
        assert_eq!(decode_addon(expected_account.as_bytes()).unwrap(), account);
    }

    #[test]
    fn an_isrc_goes_out_only_in_its_one_form_and_only_to_a_banana_that_reads_it() {
        assert_eq!(
            clean_isrc("us-rc1-17-00001").as_deref(),
            Some("USRC11700001")
        );
        assert_eq!(clean_isrc("USRC1170000"), None);
        assert_eq!(clean_isrc("1SRC11700001"), None);
        let song = Track {
            isrc: Some("USRC11700001".into()),
            id: "spotify:track:4cOdK2wGLETKBW3PvgPWqT".into(),
            title: "Song".into(),
            artist: "Band".into(),
            album: None,
            duration_ms: Some(1000),
            permalink: None,
            artwork_url: None,
            artists: Vec::new(),
        };
        let results = || AddonMessage::Results {
            id: 1,
            tracks: vec![song.clone()],
        };
        let older = results().for_features(Features::parse("artists"));
        let AddonMessage::Results { tracks, .. } = older else {
            unreachable!()
        };
        assert_eq!(tracks[0].isrc, None, "a Banana without the word gets none");
        let newer = results().for_features(Features::parse("artists isrc"));
        let AddonMessage::Results { tracks, .. } = newer else {
            unreachable!()
        };
        assert_eq!(tracks[0].isrc.as_deref(), Some("USRC11700001"));
    }

    #[test]
    fn playback_and_sign_in_frames_match_host_contract() {
        assert_eq!(
            decode_host(br#"{"type":"play","id":9,"track":"spotify:track:x","positionMs":1500}"#)
                .unwrap(),
            HostMessage::Play {
                id: 9,
                track: "spotify:track:x".into(),
                position_ms: 1500
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"volume","id":9,"percent":40}"#).unwrap(),
            HostMessage::Volume { id: 9, percent: 40 }
        );
        for bad in [
            r#"{"type":"play","id":9,"track":"x"}"#,
            r#"{"type":"pause","id":9,"positionMs":1}"#,
            r#"{"type":"volume","id":9,"percent":400}"#,
        ] {
            assert_eq!(
                decode_host(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }

        let playing = AddonMessage::Playback {
            id: 9,
            state: PlaybackState::Playing,
            position_ms: 10,
            duration_ms: None,
            reason: None,
        };
        assert_eq!(
            encode_frame(&playing).unwrap(),
            framed(r#"{"type":"playback","id":9,"state":"playing","positionMs":10}"#)
        );
        // The reason goes only to a Banana that reads it: an older one refuses the whole message.
        let refused = AddonMessage::Playback {
            id: 9,
            state: PlaybackState::Failed,
            position_ms: 0,
            duration_ms: None,
            reason: Some(FailReason::KeyRefused),
        };
        assert_eq!(
            encode_frame(
                &refused
                    .clone()
                    .for_features(Features::parse("playbackReason"))
            )
            .unwrap(),
            framed(
                r#"{"type":"playback","id":9,"state":"failed","positionMs":0,"reason":"keyRefused"}"#
            )
        );
        assert_eq!(
            encode_frame(&refused.for_features(Features::parse("artists releaseDate"))).unwrap(),
            framed(r#"{"type":"playback","id":9,"state":"failed","positionMs":0}"#)
        );
        // The output reasons go only to a Banana that names them too.
        for (reason, word) in [
            (FailReason::OutputBusy, "outputBusy"),
            (FailReason::NoOutput, "noOutput"),
        ] {
            let failed = AddonMessage::Playback {
                id: 9,
                state: PlaybackState::Failed,
                position_ms: 0,
                duration_ms: None,
                reason: Some(reason),
            };
            assert_eq!(
                encode_frame(
                    &failed
                        .clone()
                        .for_features(Features::parse("playbackReason outputReason"))
                )
                .unwrap(),
                framed(&format!(
                    r#"{{"type":"playback","id":9,"state":"failed","positionMs":0,"reason":"{word}"}}"#
                ))
            );
            for older in ["playbackReason", "outputReason", ""] {
                assert_eq!(
                    encode_frame(&failed.clone().for_features(Features::parse(older))).unwrap(),
                    framed(r#"{"type":"playback","id":9,"state":"failed","positionMs":0}"#),
                    "{older}"
                );
            }
        }
        let waiting = AddonMessage::Account {
            id: 2,
            signed_in: false,
            display: None,
            needs: None,
            auth_url: Some("https://spotify.com/pair?code=ABCD".into()),
            user_code: Some("ABCD".into()),
        };
        assert_eq!(
            encode_frame(&waiting).unwrap(),
            framed(
                r#"{"type":"account","id":2,"signedIn":false,"authUrl":"https://spotify.com/pair?code=ABCD","userCode":"ABCD"}"#
            )
        );
        assert!(!is_sign_in_url("http://spotify.com/pair"));
        assert!(!is_sign_in_url("https://spotify.com@evil.test/"));
    }

    #[test]
    fn page_frames_match_host_contract() {
        let id = "0OdUWJ0sBjDrqHygGUXeCF";
        assert_eq!(
            decode_host(
                br#"{"type":"artist","id":5,"ref":"spotify:artist:0OdUWJ0sBjDrqHygGUXeCF"}"#
            )
            .unwrap(),
            HostMessage::Artist {
                id: 5,
                target: format!("spotify:artist:{id}")
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"collection","id":6,"ref":"x"}"#).unwrap(),
            HostMessage::Collection {
                id: 6,
                target: "x".into(),
                cover_only: false,
            },
            "from a Banana that does not know the field"
        );
        assert_eq!(
            decode_host(br#"{"type":"collection","id":6,"ref":"x","coverOnly":true}"#).unwrap(),
            HostMessage::Collection {
                id: 6,
                target: "x".into(),
                cover_only: true,
            }
        );
        assert!(decode_host(br#"{"type":"artist","id":5,"ref":"x","more":1}"#).is_err());

        let band = Credit {
            id: format!("spotify:artist:{id}"),
            name: "Band".into(),
        };
        let release = Release {
            id: "spotify:album:4aawyAB9vmqN3uQ7FjRGTy".into(),
            title: "First".into(),
            kind: ReleaseKind::Ep,
            artist: "Band".into(),
            artist_permalink: None,
            permalink: "https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy".into(),
            artwork_url: None,
            release_year: Some("2024".into()),
            release_date: Some("2024-05-17".into()),
            track_count: Some(4),
            appears_on: false,
            artists: vec![band.clone()],
        };
        let guest = Release {
            appears_on: true,
            ..release.clone()
        };
        let page = AddonMessage::Artist {
            id: 5,
            artist: Artist {
                id: band.id.clone(),
                name: "Band".into(),
                permalink: format!("https://open.spotify.com/artist/{id}"),
                avatar_url: None,
                banner_url: None,
            },
            tracks: Vec::new(),
            collections: vec![release],
        };
        let mut with_guest = page.clone();
        if let AddonMessage::Artist { collections, .. } = &mut with_guest {
            collections.push(guest);
        }
        // A Banana that does not know the mark would show the release as the artist's own.
        let marks = Features::parse("artists releaseDate appearsOn");
        assert_eq!(with_guest.clone().for_features(marks), with_guest);
        let frame = encode_frame(&with_guest).unwrap();
        let body = String::from_utf8(frame[4..].to_vec()).unwrap();
        assert_eq!(
            body.matches(r#""trackCount":4,"appearsOn":true,"#).count(),
            1
        );
        let all = Features::parse("artists other releaseDate");
        assert_eq!(with_guest.for_features(all), page);
        assert_eq!(page.clone().for_features(all), page);
        // The wide picture too goes only to a Banana that names it.
        let mut wide = page.clone();
        if let AddonMessage::Artist { artist, .. } = &mut wide {
            artist.banner_url = Some("https://i.scdn.co/image/ab6761860000eab1".into());
        }
        let banner = Features::parse("artists releaseDate artistBanner");
        assert_eq!(wide.clone().for_features(banner), wide);
        assert_eq!(wide.for_features(all), page);
        let sent = |features| {
            let frame = encode_frame(&page.clone().for_features(features)).unwrap();
            String::from_utf8(frame[4..].to_vec()).unwrap()
        };
        let head = r#"{"type":"artist","id":5,"artist":{"id":"spotify:artist:0OdUWJ0sBjDrqHygGUXeCF","name":"Band","permalink":"https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF"},"tracks":[],"collections":[{"id":"spotify:album:4aawyAB9vmqN3uQ7FjRGTy","title":"First","kind":"ep","artist":"Band","permalink":"https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy","releaseYear":"2024","#;
        assert_eq!(
            sent(all),
            format!(
                r#"{head}"releaseDate":"2024-05-17","trackCount":4,"artists":[{{"id":"spotify:artist:{id}","name":"Band"}}]}}]}}"#
            )
        );
        // A Banana that names no feature gets only what it has always read.
        assert_eq!(
            sent(Features::parse("")),
            format!(r#"{head}"trackCount":4}}]}}"#)
        );
        assert_eq!(Features::parse("artistsreleaseDate"), Features::default());
    }

    #[test]
    fn library_frames_match_host_contract() {
        assert_eq!(
            decode_host(br#"{"type":"library","id":12,"list":"likes"}"#).unwrap(),
            HostMessage::Library {
                id: 12,
                list: LibraryList::Likes,
                cursor: None
            }
        );
        assert_eq!(
            decode_host(
                br#"{"type":"library","id":13,"list":"likedPlaylists","cursor":"1.30./a"}"#
            )
            .unwrap(),
            HostMessage::Library {
                id: 13,
                list: LibraryList::LikedPlaylists,
                cursor: Some("1.30./a".into())
            }
        );
        for bad in [
            r#"{"type":"library","id":1}"#,
            r#"{"type":"library","id":1,"list":"albums"}"#,
            r#"{"type":"library","id":1,"list":"likes","more":1}"#,
        ] {
            assert_eq!(
                decode_host(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }

        let song = Track {
            isrc: None,
            id: "spotify:track:4cOdK2wGLETKBW3PvgPWqT".into(),
            title: "Song".into(),
            artist: "Band".into(),
            album: None,
            duration_ms: Some(1000),
            permalink: None,
            artwork_url: None,
            artists: vec![Credit {
                id: "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF".into(),
                name: "Band".into(),
            }],
        };
        let page = AddonMessage::Library {
            id: 12,
            tracks: vec![song],
            collections: Vec::new(),
            next: Some("1.30./a".into()),
            incomplete: false,
        };
        let body = |message: AddonMessage, features| {
            let frame = encode_frame(&message.for_features(features)).unwrap();
            String::from_utf8(frame[4..].to_vec()).unwrap()
        };
        let head = r#"{"type":"library","id":12,"tracks":[{"id":"spotify:track:4cOdK2wGLETKBW3PvgPWqT","title":"Song","artist":"Band","durationMs":1000"#;
        assert_eq!(
            body(page.clone(), Features::parse("artists")),
            format!(
                r#"{head},"artists":[{{"id":"spotify:artist:0OdUWJ0sBjDrqHygGUXeCF","name":"Band"}}]}}],"next":"1.30./a"}}"#
            )
        );
        assert_eq!(
            body(page.clone(), Features::default()),
            format!(r#"{head}}}],"next":"1.30./a"}}"#)
        );
        let last = AddonMessage::Library {
            id: 12,
            tracks: Vec::new(),
            collections: Vec::new(),
            next: None,
            incomplete: true,
        };
        assert_eq!(
            body(last, Features::default()),
            r#"{"type":"library","id":12,"tracks":[],"incomplete":true}"#
        );
        let bad_next = AddonMessage::Library {
            id: 12,
            tracks: Vec::new(),
            collections: Vec::new(),
            next: Some("a\"b".into()),
            incomplete: false,
        };
        assert_eq!(encode_frame(&bad_next), Err(FrameError::Malformed));
        let signed_out = AddonMessage::Error {
            id: 12,
            code: ErrorCode::SignedOut,
            retry_after_ms: None,
        };
        assert_eq!(
            body(signed_out, Features::default()),
            r#"{"type":"error","id":12,"code":"signedOut"}"#
        );
    }

    #[test]
    fn playlist_frames_match_host_contract() {
        assert_eq!(
            decode_host(br#"{"type":"artistTracks","id":14,"ref":"spotify:playlist:MadeUpPlaylist00000002","cursor":"0123456789abcdef0123456789abcdef"}"#)
                .unwrap(),
            HostMessage::ArtistTracks {
                id: 14,
                target: "spotify:playlist:MadeUpPlaylist00000002".into(),
                cursor: Some("0123456789abcdef0123456789abcdef".into())
            }
        );
        assert_eq!(
            decode_host(br#"{"type":"artistTracks","id":15,"ref":"spotify:playlist:MadeUpPlaylist00000002"}"#).unwrap(),
            HostMessage::ArtistTracks {
                id: 15,
                target: "spotify:playlist:MadeUpPlaylist00000002".into(),
                cursor: None
            }
        );
        let playlist = Release {
            id: "spotify:playlist:MadeUpPlaylist00000001".into(),
            title: "Drive".into(),
            kind: ReleaseKind::Playlist,
            artist: "nate".into(),
            artist_permalink: None,
            permalink: "https://open.spotify.com/playlist/MadeUpPlaylist00000001".into(),
            artwork_url: None,
            release_year: None,
            release_date: None,
            track_count: Some(40),
            appears_on: false,
            artists: Vec::new(),
        };
        let page = AddonMessage::Library {
            id: 16,
            tracks: Vec::new(),
            collections: vec![playlist.clone()],
            next: None,
            incomplete: false,
        };
        let frame =
            encode_frame(&page.for_features(Features::parse("artists releaseDate"))).unwrap();
        assert_eq!(
            String::from_utf8(frame[4..].to_vec()).unwrap(),
            r#"{"type":"library","id":16,"tracks":[],"collections":[{"id":"spotify:playlist:MadeUpPlaylist00000001","title":"Drive","kind":"playlist","artist":"nate","permalink":"https://open.spotify.com/playlist/MadeUpPlaylist00000001","trackCount":40}]}"#
        );
        // Only playlists go in the list of playlists.
        let mut album = playlist.clone();
        album.kind = ReleaseKind::Album;
        let wrong = AddonMessage::Library {
            id: 16,
            tracks: Vec::new(),
            collections: vec![album],
            next: None,
            incomplete: false,
        };
        assert_eq!(encode_frame(&wrong), Err(FrameError::Malformed));
        let songs = AddonMessage::ArtistTracks {
            id: 17,
            tracks: Vec::new(),
            next: Some("0123456789abcdef0123456789abcdef".into()),
            incomplete: true,
        };
        let frame = encode_frame(&songs).unwrap();
        assert_eq!(
            String::from_utf8(frame[4..].to_vec()).unwrap(),
            r#"{"type":"artistTracks","id":17,"tracks":[],"next":"0123456789abcdef0123456789abcdef","incomplete":true}"#
        );
    }

    #[test]
    fn unknown_fields_and_oversize_frames_are_refused() {
        for bad in [
            r#"{"type":"shutdown","extra":1}"#,
            r#"{"type":"account","id":1,"action":"status","extra":true}"#,
            r#"{"type":"account","id":1,"action":"unknown"}"#,
            r#"{"type":"unknown"}"#,
        ] {
            assert_eq!(
                decode_host(bad.as_bytes()),
                Err(FrameError::Malformed),
                "{bad}"
            );
        }
        let oversized = (MAX_TO_ADDON as u32 + 1).to_le_bytes();
        let mut reader = FrameReader::new(oversized.as_slice(), MAX_TO_ADDON);
        assert_eq!(reader.next_frame(), Err(FrameError::TooLarge));
    }
}
