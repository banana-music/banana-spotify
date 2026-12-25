//! The wide picture at the top of an artist's page. The metadata service does not have it, so this is the stored query
//! Spotify's own apps draw that page from, on the service the song search uses, with the same token. The page never needs
//! it: any failure only leaves the picture out.

use crate::spotify::base62_of;
use serde::Deserialize;

/// Names the `queryArtistOverview` query. Spotify answers 412 once it has dropped it, and then pages have no wide picture
/// until the add-on has a new one.
const ARTIST_OVERVIEW_HASH: &str =
    "eafb1620d783ece118e72fbfede2b0064483e029d3c1aafafa1c2de0e25a89e7";
/// The widths worth drawing across a window, in pixels. The largest Spotify has is 2660.
const WIDTHS: std::ops::RangeInclusive<u32> = 1000..=4000;

/// The request body that asks for the overview of `uri`.
pub fn request_body(uri: &str) -> Vec<u8> {
    serde_json::json!({
        "variables": {"uri": uri, "locale": "", "preReleaseV2": false},
        "operationName": "queryArtistOverview",
        "extensions": {"persistedQuery": {"version": 1, "sha256Hash": ARTIST_OVERVIEW_HASH}}
    })
    .to_string()
    .into_bytes()
}

#[derive(Deserialize)]
struct Envelope {
    data: Data,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    artist_union: ArtistUnion,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtistUnion {
    uri: String,
    header_image: Option<HeaderImage>,
}

#[derive(Deserialize)]
struct HeaderImage {
    data: Option<ImageData>,
}

#[derive(Deserialize)]
struct ImageData {
    #[serde(default)]
    sources: Vec<Source>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    url: String,
    max_width: Option<u32>,
}

/// The largest header picture in an answer about `uri`, by the address Banana downloads Spotify's pictures from. An answer
/// about anyone else has none.
pub fn parse(uri: &str, body: &[u8]) -> Option<String> {
    let answer: Envelope = serde_json::from_slice(body).ok()?;
    let artist = answer.data.artist_union;
    if artist.uri != uri || base62_of(uri, "artist").is_none() {
        return None;
    }
    artist
        .header_image?
        .data?
        .sources
        .iter()
        .filter_map(|source| {
            let width = source.max_width.filter(|width| WIDTHS.contains(width))?;
            Some((width, address(&source.url)?))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, address)| address)
}

/// Spotify names these pictures on several hosts, all of which hold the same picture under the same id. Only the id is
/// taken. The host the edited wide form lives on (`i2o.scdn.co`) is another one, with ids the usual host does not have.
fn address(url: &str) -> Option<String> {
    let id = url.strip_prefix("https://i.scdn.co/image/").or_else(|| {
        let (host, id) = url.strip_prefix("https://")?.split_once("/image/")?;
        host.strip_suffix(".spotifycdn.com")
            .filter(|name| name.starts_with("image-cdn"))
            .map(|_| id)
    })?;
    (id.len() == 40
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| format!("https://i.scdn.co/image/{id}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ARTIST: &str = "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF";
    const LARGE: &str = "ab6761860000eab1000000000000000000000000";

    pub(crate) fn answer(uri: &str, sources: Value) -> Vec<u8> {
        json!({"data": {"artistUnion": {"__typename": "Artist", "uri": uri,
            "headerImage": {"data": {"__typename": "ImageV2", "sources": sources}}}}})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn the_largest_picture_of_that_artist_is_taken_by_its_id() {
        // The shape of a real answer: sizes in no order, several hosts, and a form the usual host does not have.
        let sources = json!([
            {"maxHeight": 640, "maxWidth": 1494, "url": "https://image-cdn-ak.spotifycdn.com/image/ab67618600000194000000000000000000000000"},
            {"maxHeight": 1080, "maxWidth": 1920, "url": "https://i2o.scdn.co/image/ab67618600001667000000000000000000000000"},
            {"maxHeight": 1140, "maxWidth": 2660, "url": format!("https://image-cdn-ak.spotifycdn.com/image/{LARGE}")},
            {"maxHeight": 641, "maxWidth": 1495, "url": "https://i.scdn.co/image/ab67618600009d80000000000000000000000000"}
        ]);
        let body = answer(ARTIST, sources.clone());
        assert_eq!(
            parse(ARTIST, &body),
            Some(format!("https://i.scdn.co/image/{LARGE}"))
        );
        assert_eq!(
            parse("spotify:artist:1vCWHaC5f2uS3yhpwWbIA6", &body),
            None,
            "an answer about someone else"
        );
        assert_eq!(
            parse("spotify:album:x", &answer("spotify:album:x", sources)),
            None
        );
    }

    #[test]
    fn an_artist_without_one_and_a_strange_answer_have_none() {
        let one = |url: &str| json!([{"maxWidth": 2660, "url": url}]);
        for sources in [
            json!([]),
            one("https://i2o.scdn.co/image/ab67618600001667000000000000000000000000"),
            one(&format!("http://i.scdn.co/image/{LARGE}")),
            one(&format!("https://evil.test/image/{LARGE}")),
            one(&format!(
                "https://image-cdn-ak.spotifycdn.com.evil.test/image/{LARGE}"
            )),
            one(&format!("https://evil.test/.spotifycdn.com/image/{LARGE}")),
            one(&format!("https://i.scdn.co/image/{LARGE}?x=1")),
            one("https://i.scdn.co/image/../secret"),
            json!([{"maxWidth": 640, "url": format!("https://i.scdn.co/image/{LARGE}")}]),
            json!([{"url": format!("https://i.scdn.co/image/{LARGE}")}]),
        ] {
            assert_eq!(
                parse(ARTIST, &answer(ARTIST, sources.clone())),
                None,
                "{sources}"
            );
        }
        for body in [
            json!({"data": {"artistUnion": {"uri": ARTIST, "headerImage": null}}}).to_string(),
            json!({"data": {"artistUnion": {"uri": ARTIST, "headerImage": {"data": null}}}})
                .to_string(),
            json!({"data": {"artistUnion": {"__typename": "NotFound"}}}).to_string(),
            json!({"errors": [{"message": "PersistedQueryNotFound"}]}).to_string(),
            "not json".into(),
        ] {
            assert_eq!(parse(ARTIST, body.as_bytes()), None, "{body}");
        }
    }
}
