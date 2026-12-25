//! Song search the way Spotify's own apps do it: a stored query, named by its hash, on the pathfinder service.
//!
//! The Web API's search gives an app at most 10 songs a request and answers 429 to many clients that use librespot's
//! tokens, so it is only the fallback for when Spotify no longer knows the hash.

use crate::protocol::{MAX_TRACKS, Track};
use crate::spotify::{
    ApiImage, SpotifyFailure, base62_of, clean_text, joined_credits, pick_artwork_url,
    sanitize_duration,
};
use serde::Deserialize;
use std::collections::HashSet;

pub const PATHFINDER_URL: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
/// Names the `searchTracks` query. Spotify answers 412 once it has dropped it, and then the add-on needs a new one.
const SEARCH_TRACKS_HASH: &str = "b02683192a98dde7966b5e6655a79eeb62713eab703eda9902c932818dd52751";

/// The request body that searches songs for `query`.
pub fn request_body(query: &str) -> Vec<u8> {
    serde_json::json!({
        "variables": {
            "searchTerm": query,
            "offset": 0,
            "limit": MAX_TRACKS,
            "numberOfTopResults": 20,
            "includeAudiobooks": true,
            "includePreReleases": false,
            "includeAuthors": true,
            "includeEpisodeContentRatingsV2": true
        },
        "operationName": "searchTracks",
        "extensions": {"persistedQuery": {"version": 1, "sha256Hash": SEARCH_TRACKS_HASH}}
    })
    .to_string()
    .into_bytes()
}

#[derive(Deserialize)]
struct Envelope {
    data: Option<Data>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    search_v2: Option<SearchV2>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchV2 {
    tracks_v2: Option<TracksV2>,
}

#[derive(Deserialize)]
struct TracksV2 {
    items: Option<Vec<Option<Row>>>,
}

#[derive(Deserialize)]
struct Row {
    item: Option<Item>,
}

#[derive(Deserialize)]
struct Item {
    data: Option<TrackData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackData {
    uri: Option<String>,
    name: Option<String>,
    duration: Option<Duration>,
    artists: Option<Items<ArtistItem>>,
    album_of_track: Option<AlbumOfTrack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Duration {
    total_milliseconds: Option<u64>,
}

#[derive(Deserialize)]
struct Items<T> {
    items: Option<Vec<T>>,
}

#[derive(Deserialize)]
struct ArtistItem {
    uri: Option<String>,
    profile: Option<Profile>,
}

#[derive(Deserialize)]
struct Profile {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumOfTrack {
    name: Option<String>,
    cover_art: Option<CoverArt>,
}

#[derive(Deserialize)]
struct CoverArt {
    sources: Option<Vec<ApiImage>>,
}

/// The songs of an answer, or `None` for one that holds no result at all. Spotify sends those now and then, and the same
/// question asked again works.
pub fn parse(body: &[u8]) -> Result<Option<Vec<Track>>, SpotifyFailure> {
    let envelope: Envelope = serde_json::from_slice(body).map_err(|_| SpotifyFailure::failed())?;
    let Some(rows) = envelope
        .data
        .and_then(|data| data.search_v2)
        .and_then(|search| search.tracks_v2)
        .and_then(|tracks| tracks.items)
    else {
        return Ok(None);
    };
    let mut seen = HashSet::new();
    let tracks = rows
        .into_iter()
        .flatten()
        .filter_map(|row| to_track(row.item?.data?))
        .filter(|track| seen.insert(track.id.clone()))
        .take(MAX_TRACKS)
        .collect();
    Ok(Some(tracks))
}

fn to_track(data: TrackData) -> Option<Track> {
    let uri = data.uri?;
    let id = base62_of(&uri, "track")?;
    let title = clean_text(data.name.as_deref()?)?;
    let artists = data.artists.and_then(|list| list.items).unwrap_or_default();
    let (artist, artists) = joined_credits(artists.iter().map(|one| {
        let name = one
            .profile
            .as_ref()
            .and_then(|profile| profile.name.as_deref());
        (one.uri.clone(), name.unwrap_or(""))
    }))?;
    let (album, artwork_url) = match data.album_of_track {
        Some(album) => {
            let sources = album.cover_art.and_then(|art| art.sources);
            (
                album.name.as_deref().and_then(clean_text),
                pick_artwork_url(&sources.unwrap_or_default()),
            )
        }
        None => (None, None),
    };
    Some(Track {
        title,
        artist,
        album,
        duration_ms: data
            .duration
            .and_then(|duration| sanitize_duration(duration.total_milliseconds?)),
        permalink: Some(format!("https://open.spotify.com/track/{id}")),
        artwork_url,
        artists,
        isrc: None,
        id: uri,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Credit;
    use serde_json::json;

    fn answer(items: serde_json::Value) -> Vec<u8> {
        json!({"data": {"searchV2": {"tracksV2": {"items": items, "totalCount": 1,
            "pagingInfo": {"limit": 50, "nextOffset": null}}}}, "extensions": {}})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn the_request_names_the_stored_query_and_escapes_the_words() {
        let body: serde_json::Value =
            serde_json::from_slice(&request_body("say \"hi\" \\ żółć")).unwrap();
        assert_eq!(body["variables"]["searchTerm"], "say \"hi\" \\ żółć");
        assert_eq!(body["variables"]["limit"], 50);
        assert_eq!(body["operationName"], "searchTracks");
        assert_eq!(
            body["extensions"]["persistedQuery"]["sha256Hash"],
            SEARCH_TRACKS_HASH
        );
    }

    #[test]
    fn songs_keep_their_credited_artists_and_bad_rows_go() {
        let row = |uri: &str, artists: serde_json::Value| {
            json!({"matchedFields": [], "item": {"__typename": "TrackResponseWrapper", "data": {
                "__typename": "Track", "uri": uri, "id": "ignored", "name": "Night\nDrive",
                "duration": {"totalMilliseconds": 201_000},
                "artists": {"items": artists},
                "albumOfTrack": {"uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy", "name": "First",
                    "coverArt": {"sources": [
                        {"url": "https://i.scdn.co/image/ab67616d0000485100000000000000000000000a", "width": 64, "height": 64},
                        {"url": "https://i.scdn.co/image/ab67616d00001e0200000000000000000000000a", "width": 300, "height": 300}]}}
            }}})
        };
        let band = json!([
            {"uri": "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF", "profile": {"name": "Band"}},
            {"uri": "spotify:artist:short", "profile": {"name": "Guest"}}
        ]);
        let song = "spotify:track:2TpxZ7JUBn3uw46aR7qd6V";
        let body = answer(json!([
            row(song, band.clone()),
            row(song, band.clone()),
            row("spotify:episode:2TpxZ7JUBn3uw46aR7qd6V", band),
            row("spotify:track:2TpxZ7JUBn3uw46aR7qd6W", json!([])),
            {"item": {"data": null}},
            null
        ]));
        assert_eq!(
            parse(&body).unwrap().unwrap(),
            [Track {
                isrc: None,
                id: song.into(),
                title: "Night Drive".into(),
                artist: "Band, Guest".into(),
                album: Some("First".into()),
                duration_ms: Some(201_000),
                permalink: Some("https://open.spotify.com/track/2TpxZ7JUBn3uw46aR7qd6V".into()),
                artwork_url: Some(
                    "https://i.scdn.co/image/ab67616d00001e0200000000000000000000000a".into()
                ),
                artists: vec![Credit {
                    id: "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF".into(),
                    name: "Band".into()
                }],
            }]
        );
    }

    #[test]
    fn an_answer_without_a_result_is_not_an_empty_result() {
        assert_eq!(parse(&answer(json!([]))), Ok(Some(Vec::new())));
        for hollow in [
            json!({"data": null}),
            json!({"data": {"searchV2": null}}),
            json!({"data": {"searchV2": {"tracksV2": null}}}),
            json!({"data": {"searchV2": {"tracksV2": {"items": null}}}}),
        ] {
            assert_eq!(parse(hollow.to_string().as_bytes()), Ok(None), "{hollow}");
        }
        assert_eq!(parse(b"<html>"), Err(SpotifyFailure::failed()));
    }
}
