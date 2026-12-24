//! The account's liked songs. Spotify keeps them as the context `spotify:user:<name>:collection`, which its players resolve
//! on the same service as playback (librespot's `SpClient::get_context` names it). This module reads one answer of that
//! service, cuts it into pages Banana takes, and keeps the place in a cursor.
//!
//! Not checked against a real account yet: the shape below is librespot's `Context` message as JSON, and the order is
//! taken to be Spotify's own, newest first.

use crate::protocol::{MAX_CURSOR_BYTES, is_cursor};
use crate::spotify::{SpotifyFailure, base62_of};
use serde::Deserialize;
use std::collections::HashSet;

/// Banana asks for pages of about 30.
pub const PAGE_SIZE: usize = 30;
/// The most songs taken from one answer, so a cursor never points past what one answer can hold.
const MAX_PER_ANSWER: usize = 20_000;

#[derive(Deserialize)]
struct Context {
    #[serde(default)]
    pages: Vec<ContextPage>,
}

#[derive(Deserialize)]
struct ContextPage {
    #[serde(default)]
    tracks: Vec<ContextTrack>,
    #[serde(default, alias = "nextPageUrl")]
    next_page_url: Option<String>,
    #[serde(default, alias = "pageUrl")]
    page_url: Option<String>,
}

#[derive(Deserialize)]
struct ContextTrack {
    #[serde(default)]
    uri: Option<String>,
}

/// One answer: its songs in order, and where the next answer is.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub tracks: Vec<String>,
    pub next: Option<String>,
    /// The list goes on, but at a place this add-on does not follow.
    pub unreachable: bool,
}

/// Where the first answer is.
pub fn first_path(username: &str) -> Option<String> {
    if username.is_empty() || username.len() > 64 {
        return None;
    }
    let name: String = username
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    Some(format!(
        "/context-resolve/v1/spotify:user:{name}:collection"
    ))
}

/// A path on the service, as Spotify names it (`hm://...`) or as this add-on keeps it.
fn service_path(raw: &str) -> Option<String> {
    let path = raw.strip_prefix("hm:/").unwrap_or(raw);
    let fine = path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains("..")
        && !path.contains('\\')
        && !path.contains('@')
        && path.len() <= MAX_CURSOR_BYTES - 32
        && is_cursor(path);
    fine.then(|| path.to_owned())
}

/// The songs of one answer. Episodes, local files and anything that is not a Spotify track are left out, and so is a
/// second copy of a song.
pub fn parse(body: &[u8]) -> Result<Listing, SpotifyFailure> {
    let context: Context = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let mut seen = HashSet::new();
    let mut listing = Listing::default();
    for page in &context.pages {
        for track in &page.tracks {
            let Some(uri) = track.uri.as_deref() else {
                continue;
            };
            if base62_of(uri, "track").is_some()
                && listing.tracks.len() < MAX_PER_ANSWER
                && seen.insert(uri)
            {
                listing.tracks.push(uri.to_owned());
            }
        }
    }
    // The next answer: the last page that names one, or else a page that came without its songs.
    let next = context
        .pages
        .iter()
        .rev()
        .find_map(|page| page.next_page_url.as_deref().filter(|url| !url.is_empty()))
        .or_else(|| {
            context
                .pages
                .iter()
                .filter(|page| page.tracks.is_empty())
                .find_map(|page| page.page_url.as_deref().filter(|url| !url.is_empty()))
        });
    if let Some(next) = next {
        match service_path(next) {
            Some(path) => listing.next = Some(path),
            None => listing.unreachable = true,
        }
    }
    Ok(listing)
}

/// The place in the list: the account it belongs to, the answer, and how many of its songs were sent already.
#[derive(Debug, PartialEq, Eq)]
pub struct Cursor {
    pub account: u64,
    pub skip: usize,
    pub path: String,
}

impl Cursor {
    pub fn encode(&self) -> String {
        format!("{}.{}.{}", self.account, self.skip, self.path)
    }

    pub fn decode(raw: &str) -> Option<Self> {
        if !is_cursor(raw) {
            return None;
        }
        let mut parts = raw.splitn(3, '.');
        let account = parts.next()?.parse().ok()?;
        let skip: usize = parts.next()?.parse().ok()?;
        let path = service_path(parts.next()?)?;
        (skip < MAX_PER_ANSWER).then_some(Self {
            account,
            skip,
            path,
        })
    }
}

/// The songs to send from `listing`, past `skip`, and the cursor of the page after.
pub fn cut(
    listing: &Listing,
    account: u64,
    path: &str,
    skip: usize,
) -> (Vec<String>, Option<String>, bool) {
    let songs: Vec<String> = listing
        .tracks
        .iter()
        .skip(skip)
        .take(PAGE_SIZE)
        .cloned()
        .collect();
    let sent = skip.saturating_add(songs.len());
    let next = if sent < listing.tracks.len() {
        Some(Cursor {
            account,
            skip: sent,
            path: path.to_owned(),
        })
    } else {
        listing.next.as_ref().map(|path| Cursor {
            account,
            skip: 0,
            path: path.clone(),
        })
    };
    (
        songs,
        next.map(|cursor| cursor.encode())
            .filter(|raw| is_cursor(raw)),
        listing.unreachable,
    )
}

#[cfg(test)]
mod tests {
    //! The answers are written by hand in the shape of librespot's `Context` message, not recorded from Spotify.

    use super::*;

    fn song(n: usize) -> String {
        format!("spotify:track:{n:0>22}")
    }

    fn answer(songs: &[String], extra: &str) -> Vec<u8> {
        let tracks: Vec<String> = songs
            .iter()
            .map(|uri| format!(r#"{{"uri":"{uri}","uid":"u","metadata":{{"added_at":"1"}}}}"#))
            .collect();
        format!(
            r#"{{"uri":"spotify:user:nate:collection","metadata":{{}},"pages":[{{"tracks":[{}]{extra}}}]}}"#,
            tracks.join(",")
        )
        .into_bytes()
    }

    #[test]
    fn the_first_answer_is_the_collection_of_the_account() {
        assert_eq!(
            first_path("nate").as_deref(),
            Some("/context-resolve/v1/spotify:user:nate:collection")
        );
        assert_eq!(
            first_path("a b/c").as_deref(),
            Some("/context-resolve/v1/spotify:user:a%20b%2Fc:collection")
        );
        assert_eq!(first_path(""), None);
    }

    #[test]
    fn songs_come_in_order_once_and_only_tracks() {
        let body = br#"{"pages":[
            {"tracks":[{"uri":"spotify:track:0000000000000000000001"},{"uri":"spotify:episode:0000000000000000000002"},
                       {"uri":"spotify:local:a:b:c:1"},{"uid":"x"},{"uri":"spotify:track:0000000000000000000001"}]},
            {"tracks":[{"uri":"spotify:track:0000000000000000000003"}],"next_page_url":"hm://context-resolve/v1/page/2"}]}"#;
        let listing = parse(body).unwrap();
        assert_eq!(listing.tracks, [song(1), song(3)]);
        assert_eq!(listing.next.as_deref(), Some("/context-resolve/v1/page/2"));
        assert!(!listing.unreachable);
        // The JSON names of the fields work as well, and a page without its songs points to them.
        let lazy =
            br#"{"pages":[{"pageUrl":"hm://collection/v1/page/spotify:user:nate:collection"}]}"#;
        assert_eq!(
            parse(lazy).unwrap().next.as_deref(),
            Some("/collection/v1/page/spotify:user:nate:collection")
        );
        assert_eq!(parse(br#"{"pages":[]}"#).unwrap(), Listing::default());
        assert!(parse(b"not json").is_err());
    }

    #[test]
    fn a_next_answer_elsewhere_is_not_followed() {
        for bad in [
            "https://evil.test/x",
            "hm:///evil.test/x",
            "hm://a/../b",
            "hm://a@b/c",
            "hm://a/\"b",
        ] {
            let body = answer(
                &[song(1)],
                &format!(r#","next_page_url":{}"#, serde_json::json!(bad)),
            );
            let listing = parse(&body).unwrap();
            assert_eq!(listing.next, None, "{bad}");
            assert!(listing.unreachable, "{bad}");
        }
    }

    #[test]
    fn a_long_answer_goes_out_in_pages_and_then_the_next_answer() {
        let songs: Vec<String> = (1..=70).map(song).collect();
        let listing = parse(&answer(
            &songs,
            r#","next_page_url":"hm://context-resolve/v1/p/2""#,
        ))
        .unwrap();
        let first = "/context-resolve/v1/spotify:user:nate:collection";
        let (page, next, _) = cut(&listing, 7, first, 0);
        assert_eq!(page, songs[..30]);
        let next = Cursor::decode(&next.unwrap()).unwrap();
        assert_eq!(
            next,
            Cursor {
                account: 7,
                skip: 30,
                path: first.into()
            }
        );
        let (page, next, _) = cut(&listing, 7, first, 60);
        assert_eq!(page, songs[60..]);
        let next = Cursor::decode(&next.unwrap()).unwrap();
        assert_eq!(
            next,
            Cursor {
                account: 7,
                skip: 0,
                path: "/context-resolve/v1/p/2".into()
            }
        );
        // The last page of the last answer has no next.
        let end = parse(&answer(&songs[..3], "")).unwrap();
        assert_eq!(cut(&end, 7, first, 0), (songs[..3].to_vec(), None, false));
    }

    #[test]
    fn a_cursor_names_a_place_on_the_service_only() {
        let good = Cursor {
            account: 2,
            skip: 30,
            path: "/context-resolve/v1/x".into(),
        };
        assert_eq!(Cursor::decode(&good.encode()), Some(good));
        for bad in [
            "",
            "2.30",
            "x.30./a",
            "2.x./a",
            "2.30.//evil.test",
            "2.30.https://evil.test",
            "2.30./a/../b",
            "2.99999./a",
        ] {
            assert_eq!(Cursor::decode(bad), None, "{bad}");
        }
    }
}
