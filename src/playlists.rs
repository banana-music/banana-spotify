//! The account's playlists and the songs of one playlist, from Spotify's playlist service. The requests are the ones
//! librespot makes (`SpClient::get_rootlist` and `SpClient::get_playlist`), and the answers are its
//! `playlist4_external.SelectedListContent` message.
//!
//! Not checked against a real account yet: how the names line up with the playlists in a list with folders is taken from
//! the message's shape (see [`parse_rootlist`]).

use crate::protocol::{MAX_TRACKS, Release, ReleaseKind};
use crate::spotify::{SpotifyFailure, base62_of, clean_text};
use librespot_protocol::playlist4_external::{ListAttributes, MetaItem, SelectedListContent};
use protobuf::Message;
use std::collections::HashSet;

/// Banana asks for the list of playlists about 30 at a time.
pub const ROOTLIST_PAGE: usize = 30;
/// The most songs one playlist answer is read for.
const MAX_ITEMS: usize = 20_000;

/// `username` as one step of a path.
pub(crate) fn path_name(username: &str) -> Option<String> {
    if username.is_empty() || username.len() > 64 {
        return None;
    }
    Some(
        username
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect(),
    )
}

/// Where the account's list of playlists is, from its `from`th entry on.
pub fn rootlist_path(username: &str, from: usize) -> Option<String> {
    let name = path_name(username)?;
    Some(format!(
        "/playlist/v2/user/{name}/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from={from}&length={ROOTLIST_PAGE}"
    ))
}

/// Where a playlist is, for `spotify:playlist:<id>`.
pub fn playlist_path(uri: &str) -> Option<String> {
    base62_of(uri, "playlist").map(|id| format!("/playlist/v2/playlist/{id}"))
}

/// The `from` of a rootlist path this add-on made, so a handle can only ever name such a path.
pub fn rootlist_from(path: &str) -> Option<usize> {
    let (_, from) = path.split_once("&from=")?;
    from.split('&').next()?.parse().ok()
}

/// `https://i.scdn.co/image/<40 hex digits>` and nothing else: the only form of a Spotify picture Banana downloads.
pub fn scdn_image(raw: &str) -> Option<String> {
    let id = raw.strip_prefix("https://i.scdn.co/image/")?;
    (id.len() == 40 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| raw.to_owned())
}

/// The playlist's own picture. A playlist without one has none here: Spotify's picture made of its first songs' covers is
/// on another server, and Banana makes its own.
fn picture(attributes: &ListAttributes) -> Option<String> {
    let id = attributes.picture();
    if id.len() == 20 {
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        return Some(format!("https://i.scdn.co/image/{hex}"));
    }
    attributes
        .picture_size
        .iter()
        .find_map(|size| scdn_image(size.url()))
}

fn release(
    uri: &str,
    name: &str,
    owner: &str,
    picture: Option<String>,
    count: i32,
) -> Option<Release> {
    let id = base62_of(uri, "playlist")?;
    Some(Release {
        id: uri.to_owned(),
        title: clean_text(name)?,
        kind: ReleaseKind::Playlist,
        artist: clean_text(owner)?,
        artist_permalink: None,
        permalink: format!("https://open.spotify.com/playlist/{id}"),
        artwork_url: picture,
        release_year: None,
        release_date: None,
        track_count: u32::try_from(count).ok(),
        appears_on: false,
        artists: Vec::new(),
    })
}

/// A followed playlist its owner removed or made private. Spotify still lists it, with a status or without the right to
/// view it, and it would open to an error. Only an explicit answer counts, so a list with less detail keeps every playlist.
fn unviewable(meta: &MetaItem) -> bool {
    let gone = meta.has_status_code() && matches!(meta.status_code(), 403 | 404 | 410);
    let hidden = meta
        .capabilities
        .as_ref()
        .is_some_and(|can| can.has_can_view() && !can.can_view());
    gone || hidden
}

/// One answer of the list of playlists: the playlists in it, and where the next answer starts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rootlist {
    pub playlists: Vec<Release>,
    /// The `from` of the next answer, when the list goes on.
    pub next: Option<usize>,
    /// Some entries could not be read, so the list is not all there.
    pub incomplete: bool,
}

/// The playlists of one answer of `rootlist_path(_, from)`, in the account's order. Folders are flattened: their start and
/// end marks are left out. Each playlist's name, owner, picture and length come in `meta_items`. When that list is as long
/// as the entries it goes with them one for one; when it is as long as the playlists alone, with the playlists. In any
/// other case the names cannot be matched up safely and none is used.
pub fn parse_rootlist(body: &[u8], from: usize) -> Result<Rootlist, SpotifyFailure> {
    let list = SelectedListContent::parse_from_bytes(body).map_err(|_| SpotifyFailure::failed())?;
    let contents = list.contents.get_or_default();
    let uris: Vec<&str> = contents.items.iter().map(|item| item.uri()).collect();
    let is_playlist = |uri: &str| base62_of(uri, "playlist").is_some();
    let lists: Vec<&str> = uris
        .iter()
        .copied()
        .filter(|uri| is_playlist(uri))
        .collect();
    let metas = &contents.meta_items;
    let paired: Vec<(&str, Option<usize>)> = if metas.len() == uris.len() {
        uris.iter()
            .enumerate()
            .filter(|(_, uri)| is_playlist(uri))
            .map(|(i, uri)| (*uri, Some(i)))
            .collect()
    } else if metas.len() == lists.len() {
        lists
            .iter()
            .enumerate()
            .map(|(i, uri)| (*uri, Some(i)))
            .collect()
    } else {
        lists.iter().map(|uri| (*uri, None)).collect()
    };
    let mut seen = HashSet::new();
    let mut out = Rootlist::default();
    for (uri, meta) in paired {
        let Some(meta) = meta.map(|i| &metas[i]) else {
            out.incomplete = true;
            continue;
        };
        // Left out, and the list is still whole: there is nothing of it to show.
        if unviewable(meta) {
            continue;
        }
        let attributes = meta.attributes.get_or_default();
        match release(
            uri,
            attributes.name(),
            meta.owner_username(),
            picture(attributes),
            meta.length(),
        ) {
            Some(one) if seen.insert(uri) => out.playlists.push(one),
            Some(_) => {}
            None => out.incomplete = true,
        }
    }
    let read = from.saturating_add(uris.len());
    let total = usize::try_from(list.length()).unwrap_or(0);
    if !uris.is_empty() && (read < total || contents.truncated()) {
        out.next = Some(read);
    }
    Ok(out)
}

/// A playlist: what it is, and its songs in order.
#[derive(Debug, PartialEq, Eq)]
pub struct Playlist {
    pub release: Release,
    pub tracks: Vec<String>,
    /// It holds more than this answer listed.
    pub incomplete: bool,
}

/// The answer of `playlist_path(uri)`. Episodes, local files and anything that is not a Spotify track are left out, and
/// so is a second copy of a song.
pub fn parse_playlist(body: &[u8], uri: &str) -> Result<Playlist, SpotifyFailure> {
    let list = SelectedListContent::parse_from_bytes(body).map_err(|_| SpotifyFailure::failed())?;
    let attributes = list.attributes.get_or_default();
    let contents = list.contents.get_or_default();
    let mut seen = HashSet::new();
    let tracks: Vec<String> = contents
        .items
        .iter()
        .map(|item| item.uri())
        .filter(|uri| base62_of(uri, "track").is_some() && seen.insert(*uri))
        .take(MAX_ITEMS)
        .map(str::to_owned)
        .collect();
    let listed = usize::try_from(list.length()).unwrap_or(0);
    let incomplete = contents.truncated() || contents.items.len() < listed;
    // The count is of the songs, once the whole list is here: episodes, local files and repeats don't count. Of a longer
    // list only Spotify's own count is known.
    let count = if incomplete {
        list.length()
    } else {
        i32::try_from(tracks.len()).unwrap_or(i32::MAX)
    };
    let release = release(
        uri,
        attributes.name(),
        list.owner_username(),
        picture(attributes),
        count,
    )
    .ok_or_else(SpotifyFailure::not_found)?;
    Ok(Playlist {
        release,
        incomplete,
        tracks,
    })
}

/// The songs to send from `tracks`, past `skip`, and how many were sent with them.
pub fn cut(tracks: &[String], skip: usize) -> (Vec<String>, usize) {
    let page: Vec<String> = tracks.iter().skip(skip).take(MAX_TRACKS).cloned().collect();
    let sent = skip.saturating_add(page.len());
    (page, sent)
}

#[cfg(test)]
pub(crate) mod tests {
    //! The answers are built with librespot's own message types, not recorded from Spotify.

    use super::*;
    use librespot_protocol::playlist4_external::{Item, ListItems, MetaItem, PictureSize};

    pub(crate) fn playlist(n: usize) -> String {
        format!("spotify:playlist:{n:0>22}")
    }
    fn song(n: usize) -> String {
        format!("spotify:track:{n:0>22}")
    }

    pub(crate) fn meta(name: &str, owner: &str, length: i32, picture: &[u8]) -> MetaItem {
        let mut meta = MetaItem::new();
        let mut attributes = ListAttributes::new();
        attributes.set_name(name.into());
        attributes.set_picture(picture.to_vec());
        meta.attributes = Some(attributes).into();
        meta.set_owner_username(owner.into());
        meta.set_length(length);
        meta
    }

    pub(crate) fn answer(uris: &[String], metas: Vec<MetaItem>, length: i32) -> Vec<u8> {
        let mut contents = ListItems::new();
        contents.set_pos(0);
        contents.set_truncated(false);
        contents.items = uris
            .iter()
            .map(|uri| {
                let mut item = Item::new();
                item.set_uri(uri.clone());
                item
            })
            .collect();
        contents.meta_items = metas;
        let mut list = SelectedListContent::new();
        list.set_length(length);
        list.contents = Some(contents).into();
        list.write_to_bytes().unwrap()
    }

    #[test]
    fn a_followed_playlist_that_was_removed_or_made_private_is_left_out() {
        use librespot_protocol::playlist_permission::Capabilities;
        let uris: Vec<String> = (1..=5).map(playlist).collect();
        let mut gone = meta("Gone", "someone", 3, &[]);
        gone.set_status_code(404);
        let mut private = meta("Private", "someone", 3, &[]);
        let mut cannot = Capabilities::new();
        cannot.set_can_view(false);
        private.capabilities = Some(cannot).into();
        let mut fine = meta("Fine", "nate", 3, &[]);
        let mut can = Capabilities::new();
        can.set_can_view(true);
        fine.capabilities = Some(can).into();
        fine.set_status_code(200);
        let metas = vec![
            meta("Plain", "nate", 1, &[]),
            gone,
            private,
            fine,
            meta("Last", "nate", 2, &[]),
        ];
        let list = parse_rootlist(&answer(&uris, metas, 5), 0).unwrap();
        assert_eq!(
            list.playlists
                .iter()
                .map(|p| p.title.as_str())
                .collect::<Vec<_>>(),
            ["Plain", "Fine", "Last"]
        );
        assert!(!list.incomplete, "nothing of them could be shown");
    }

    #[test]
    fn the_paths_are_librespots() {
        assert_eq!(
            rootlist_path("nate", 30).as_deref(),
            Some(
                "/playlist/v2/user/nate/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from=30&length=30"
            )
        );
        assert_eq!(
            rootlist_path("a b/c", 0).unwrap().split('?').next(),
            Some("/playlist/v2/user/a%20b%2Fc/rootlist")
        );
        assert_eq!(rootlist_path("", 0), None);
        assert_eq!(rootlist_from(&rootlist_path("nate", 60).unwrap()), Some(60));
        assert_eq!(
            playlist_path(&playlist(7)).as_deref(),
            Some("/playlist/v2/playlist/0000000000000000000007")
        );
        assert_eq!(playlist_path("spotify:album:0000000000000000000007"), None);
    }

    #[test]
    fn only_a_picture_of_the_one_form_is_kept() {
        let good = "https://i.scdn.co/image/ab67706c0000da848d0ce13d55f634e290f744ba";
        assert_eq!(scdn_image(good).as_deref(), Some(good));
        for bad in [
            "https://mosaic.scdn.co/640/ab67616d0000b273aaaaaaaaaaaaaaaaaaaaaaaaab67616d0000b273bbbbbbbbbbbbbbbbbbbbbbbb",
            "https://image-cdn-ak.spotifycdn.com/image/ab67706c0000da848d0ce13d55f634e290f744ba",
            "http://i.scdn.co/image/ab67706c0000da848d0ce13d55f634e290f744ba",
            "https://i.scdn.co/image/AB67706C0000DA848D0CE13D55F634E290F744BA",
            "https://i.scdn.co/image/ab67706c0000da848d0ce13d55f634e290f744b",
            "https://i.scdn.co/image/ab67706c0000da848d0ce13d55f634e290f744ba?x=1",
            "https://i.scdn.co.evil.test/image/ab67706c0000da848d0ce13d55f634e290f744ba",
        ] {
            assert_eq!(scdn_image(bad), None, "{bad}");
        }
    }

    #[test]
    fn playlists_come_with_their_names_and_folders_are_left_out() {
        let start = "spotify:start-group:0f:Road".to_owned();
        let end = "spotify:end-group:0f".to_owned();
        let pic = [0xab_u8; 20];
        // One meta item for every entry, folder marks included.
        let uris = [
            playlist(1),
            start.clone(),
            playlist(2),
            end.clone(),
            playlist(1),
        ];
        let metas = vec![
            meta("Morning", "nate", 12, &pic),
            meta("", "", 0, &[]),
            meta("Drive", "spotify", 40, &[]),
            meta("", "", 0, &[]),
            meta("Morning", "nate", 12, &pic),
        ];
        let list = parse_rootlist(&answer(&uris, metas, 5), 0).unwrap();
        assert_eq!(
            list.playlists
                .iter()
                .map(|p| (p.id.as_str(), p.title.as_str(), p.artist.as_str()))
                .collect::<Vec<_>>(),
            [
                (playlist(1).as_str(), "Morning", "nate"),
                (playlist(2).as_str(), "Drive", "spotify")
            ]
        );
        let first = &list.playlists[0];
        assert_eq!(first.kind, ReleaseKind::Playlist);
        assert_eq!(
            first.permalink,
            "https://open.spotify.com/playlist/0000000000000000000001"
        );
        assert_eq!(first.track_count, Some(12));
        assert_eq!(
            first.artwork_url.as_deref(),
            Some(&*format!("https://i.scdn.co/image/{}", "ab".repeat(20)))
        );
        assert_eq!(
            list.playlists[1].artwork_url, None,
            "no picture of its own: Banana makes one"
        );
        assert_eq!((list.next, list.incomplete), (None, false));
        // One meta item for every playlist only.
        let metas = vec![
            meta("Morning", "nate", 12, &[]),
            meta("Drive", "spotify", 40, &[]),
        ];
        let list = parse_rootlist(
            &answer(&[playlist(1), start, playlist(2), end], metas, 4),
            0,
        )
        .unwrap();
        assert_eq!(
            list.playlists
                .iter()
                .map(|p| p.title.as_str())
                .collect::<Vec<_>>(),
            ["Morning", "Drive"]
        );
    }

    #[test]
    fn names_that_cannot_be_matched_up_are_not_guessed() {
        let list = parse_rootlist(
            &answer(
                &[playlist(1), playlist(2)],
                vec![meta("Morning", "nate", 1, &[])],
                2,
            ),
            0,
        )
        .unwrap();
        assert!(list.playlists.is_empty());
        assert!(list.incomplete);
        // A playlist without a name or an owner is left out and said to be missing.
        let list = parse_rootlist(
            &answer(&[playlist(1)], vec![meta(" ", "nate", 1, &[])], 1),
            0,
        )
        .unwrap();
        assert!(list.playlists.is_empty() && list.incomplete);
        assert!(parse_rootlist(b"\xff\xff", 0).is_err());
    }

    #[test]
    fn the_next_answer_starts_after_the_entries_read() {
        let uris: Vec<String> = (1..=30).map(playlist).collect();
        let metas = (1..=30)
            .map(|n| meta(&format!("P{n}"), "nate", 1, &[]))
            .collect();
        let list = parse_rootlist(&answer(&uris, metas, 45), 30).unwrap();
        assert_eq!(list.next, None, "the 30 from 30 go past the 45 there are");
        let metas = (1..=30)
            .map(|n| meta(&format!("P{n}"), "nate", 1, &[]))
            .collect();
        let list = parse_rootlist(&answer(&uris, metas, 75), 0).unwrap();
        assert_eq!(list.next, Some(30));
        assert_eq!(
            parse_rootlist(&answer(&[], Vec::new(), 75), 30)
                .unwrap()
                .next,
            None,
            "an empty answer ends the list"
        );
    }

    #[test]
    fn a_playlist_lists_its_songs_once_and_only_tracks() {
        let mut list = SelectedListContent::parse_from_bytes(&answer(
            &[
                song(1),
                "spotify:episode:0000000000000000000002".into(),
                "spotify:local:a:b:c:1".into(),
                song(1),
                song(3),
            ],
            Vec::new(),
            5,
        ))
        .unwrap();
        let mut attributes = ListAttributes::new();
        attributes.set_name("Drive".into());
        let mut size = PictureSize::new();
        size.set_url("https://mosaic.scdn.co/640/aa".into());
        attributes.picture_size.push(size);
        list.attributes = Some(attributes).into();
        list.set_owner_username("spotify".into());
        let found = parse_playlist(&list.write_to_bytes().unwrap(), &playlist(9)).unwrap();
        assert_eq!(found.tracks, [song(1), song(3)]);
        assert_eq!(found.release.title, "Drive");
        assert_eq!(found.release.artist, "spotify");
        assert_eq!(
            found.release.track_count,
            Some(2),
            "the episode, the local file and the repeat don't count"
        );
        assert_eq!(
            found.release.artwork_url, None,
            "a mosaic is not downloaded"
        );
        assert!(!found.incomplete);
        // Without a name there is no page to show.
        let bare = answer(&[song(1)], Vec::new(), 1);
        assert!(parse_playlist(&bare, &playlist(9)).is_err());
    }

    #[test]
    fn songs_go_out_fifty_at_a_time() {
        let songs: Vec<String> = (1..=120).map(song).collect();
        let (page, sent) = cut(&songs, 0);
        assert_eq!((page.len(), sent), (50, 50));
        let (page, sent) = cut(&songs, 100);
        assert_eq!((page, sent), (songs[100..].to_vec(), 120));
        assert_eq!(cut(&songs, 120), (Vec::new(), 120));
    }
}
