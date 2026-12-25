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

/// The only places on the service a next answer may be: the collection, resolved as a context.
const ALLOWED: [&str; 2] = ["/context-resolve/v1/", "/collection/v1/"];
/// Banana asks for pages of about 30.
pub const PAGE_SIZE: usize = 30;
/// The most songs taken from one answer, so a cursor never points past what one answer can hold.
const MAX_PER_ANSWER: usize = 20_000;

#[derive(Deserialize)]
struct Context {
    #[serde(default)]
    pages: Option<Vec<ContextPage>>,
    /// A next answer may be one page on its own, not in `pages`.
    #[serde(flatten)]
    page: ContextPage,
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
    let fine = ALLOWED.iter().any(|start| path.starts_with(start))
        && !path.contains("..")
        && !path.contains('\\')
        && !path.contains('@')
        && path.len() <= MAX_CURSOR_BYTES - 32
        && is_cursor(path);
    fine.then(|| path.to_owned())
}

/// The songs of one answer. Episodes, local files and anything that is not a Spotify track are left out, and so is a
/// second copy of a song. An answer of another shape, or with more songs than one answer may hold, says the list goes on
/// where this add-on does not reach.
pub fn parse(body: &[u8]) -> Result<Listing, SpotifyFailure> {
    let context: Context = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let bare = &context.page;
    let pages = match &context.pages {
        Some(pages) => pages.as_slice(),
        None if !bare.tracks.is_empty()
            || bare.next_page_url.is_some()
            || bare.page_url.is_some() =>
        {
            std::slice::from_ref(bare)
        }
        None => {
            return Ok(Listing {
                unreachable: true,
                ..Listing::default()
            });
        }
    };
    let mut seen = HashSet::new();
    let mut listing = Listing::default();
    'pages: for page in pages {
        for track in &page.tracks {
            let Some(uri) = track.uri.as_deref() else {
                continue;
            };
            if base62_of(uri, "track").is_none() || !seen.insert(uri) {
                continue;
            }
            if listing.tracks.len() == MAX_PER_ANSWER {
                listing.unreachable = true;
                break 'pages;
            }
            listing.tracks.push(uri.to_owned());
        }
    }
    // The next answer: the last page that names one, or else a page that came without its songs.
    let next = pages
        .iter()
        .rev()
        .find_map(|page| page.next_page_url.as_deref().filter(|url| !url.is_empty()))
        .or_else(|| {
            pages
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

/// The place in the list: the account it belongs to, the answer, and how many of its songs were sent already. It stays in
/// the add-on ([`crate::memory::Memory::hand_out`]); Banana only gets a random handle for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub account: u64,
    pub skip: usize,
    pub path: String,
}

/// The songs to send from `listing`, past `skip`, and the place of the page after.
pub fn cut(
    listing: &Listing,
    account: u64,
    path: &str,
    skip: usize,
) -> (Vec<String>, Option<Cursor>, bool) {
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
    (songs, next, listing.unreachable)
}

/// Whether `handle` has the form of one this add-on hands out, so nothing else is looked up.
pub fn is_handle(handle: &str) -> bool {
    handle.len() == 32
        && handle
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
    fn a_next_answer_may_be_one_page_and_an_answer_of_no_known_shape_says_so() {
        let bare = br#"{"tracks":[{"uri":"spotify:track:0000000000000000000004"}],
            "next_page_url":"hm://context-resolve/v1/p/3"}"#;
        let listing = parse(bare).unwrap();
        assert_eq!(listing.tracks, [song(4)]);
        assert_eq!(listing.next.as_deref(), Some("/context-resolve/v1/p/3"));
        assert!(!listing.unreachable);
        for odd in [
            &br#"{"uri":"spotify:user:nate:collection"}"#[..],
            &b"{}"[..],
        ] {
            let listing = parse(odd).unwrap();
            assert!(listing.tracks.is_empty() && listing.unreachable);
        }
    }

    #[test]
    fn songs_past_what_one_answer_may_hold_make_the_list_incomplete() {
        let songs: Vec<String> = (1..=MAX_PER_ANSWER + 1).map(song).collect();
        let listing = parse(&answer(&songs, "")).unwrap();
        assert_eq!(listing.tracks.len(), MAX_PER_ANSWER);
        assert!(listing.unreachable);
        let full = parse(&answer(&songs[..MAX_PER_ANSWER], "")).unwrap();
        assert!(!full.unreachable, "exactly as many is the whole list");
    }

    #[test]
    fn a_next_answer_elsewhere_is_not_followed() {
        for bad in [
            "https://evil.test/x",
            "hm:///evil.test/x",
            "hm://context-resolve/v1/a/../b",
            "hm://context-resolve/v1/a@b/c",
            "hm://context-resolve/v1/a/\"b",
            "hm://playlist/v2/user/nate/rootlist",
            "hm://context-resolve/v2/x",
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
        assert_eq!(
            next,
            Some(Cursor {
                account: 7,
                skip: 30,
                path: first.into()
            })
        );
        let (page, next, _) = cut(&listing, 7, first, 60);
        assert_eq!(page, songs[60..]);
        assert_eq!(
            next,
            Some(Cursor {
                account: 7,
                skip: 0,
                path: "/context-resolve/v1/p/2".into()
            })
        );
        // The last page of the last answer has no next.
        let end = parse(&answer(&songs[..3], "")).unwrap();
        assert_eq!(cut(&end, 7, first, 0), (songs[..3].to_vec(), None, false));
    }

    #[test]
    fn only_a_handle_leaves_the_add_on_and_it_works_for_its_own_sign_in_only() {
        use crate::memory::Memory;
        let memory = Memory::default();
        let place = |account| Cursor {
            account,
            skip: 30,
            path: first_path("nate").unwrap(),
        };
        let handle = memory.hand_out(place(memory.account())).unwrap();
        assert!(is_handle(&handle) && is_cursor(&handle));
        assert!(
            !handle.contains("nate"),
            "no account name in what Banana gets"
        );
        // A page that failed is asked for again with the same handle.
        assert_eq!(memory.cursor(&handle), Some(place(0)));
        assert_eq!(memory.cursor(&handle), Some(place(0)), "again");
        let other = memory.hand_out(place(0)).unwrap();
        assert_ne!(other, handle);
        // Its last digit changed: to `1` when it already ends in `0`, so the handle really is another one.
        let last = if other.ends_with('0') { '1' } else { '0' };
        assert_eq!(
            memory.cursor(&format!("{}{last}", &other[..31])),
            None,
            "a changed handle names nothing"
        );
        let oldest = memory.hand_out(place(0)).unwrap();
        // Five whole playlists of 40 pages each read meanwhile: the place is still known.
        for _ in 0..200 {
            memory.hand_out(place(0)).unwrap();
        }
        assert_eq!(memory.cursor(&oldest), Some(place(0)), "after a few Plays");
        for _ in 200..crate::memory::MAX_CURSORS {
            memory.hand_out(place(0)).unwrap();
        }
        assert_eq!(memory.cursor(&oldest), None, "pushed out by newer ones");
        memory.sign_out();
        assert_eq!(
            memory.cursor(&other),
            None,
            "nor one from before a sign-out"
        );
        assert_eq!(
            memory.hand_out(place(0)),
            None,
            "nor is one made for the old account"
        );
        for bad in [
            "",
            "nate",
            "0.30./context-resolve/v1/x",
            &"g".repeat(32),
            &"a".repeat(31),
        ] {
            assert!(!is_handle(bad), "{bad}");
        }
    }
}
