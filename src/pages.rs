//! Artist and album pages from Spotify's metadata service, the one playback already depends on.
//!
//! A page takes two requests. The first gets its [`Outline`]: the name, the picture, and the bare ids of its songs and
//! releases. The second gets all of those at once. The messages are librespot's; what they mean is worked out here.

use crate::memory::Page;
use crate::protocol::{
    Artist, MAX_APPEARS_ON, MAX_COLLECTIONS, MAX_TRACKS, Release, ReleaseKind, Track, clean_isrc,
};
use crate::spotify::{
    Access, SpotifyFailure, base62_of, clean_text, joined_credits, sanitize_duration,
};
use librespot_core::SpotifyId;
use librespot_protocol::extended_metadata::{
    BatchedEntityRequest, BatchedExtensionResponse, EntityRequest, ExtensionQuery,
};
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata::{self, image::Size, restriction::Country_restriction};
use protobuf::{EnumOrUnknown, Message};
use std::collections::{HashMap, HashSet};

/// The most songs and releases one request may ask for.
const MAX_ENTITIES: usize = 100;
/// Spotify shows ten top songs.
const MAX_TOP_TRACKS: usize = 10;
/// Albums come first, then singles and EPs, then compilations, each up to its share and never past the total.
const MAX_ALBUMS: usize = 45;
const MAX_WITH_SINGLES: usize = 65;
const MAX_RELEASES: usize = MAX_ENTITIES - MAX_TOP_TRACKS - MAX_APPEARS_ON;

const OK: i32 = 200;
const NOT_FOUND: i32 = 404;

fn extension_kind(uri: &str) -> Option<ExtensionKind> {
    [
        ("artist", ExtensionKind::ARTIST_V4),
        ("album", ExtensionKind::ALBUM_V4),
        ("track", ExtensionKind::TRACK_V4),
    ]
    .into_iter()
    .find(|(kind, _)| base62_of(uri, kind).is_some())
    .map(|(_, extension)| extension)
}

/// The body that asks for `uris`.
pub fn request_body(uris: &[String]) -> Result<Vec<u8>, SpotifyFailure> {
    let entity_request = uris
        .iter()
        .take(MAX_ENTITIES)
        .filter_map(|uri| {
            Some(EntityRequest {
                entity_uri: uri.clone(),
                query: vec![ExtensionQuery {
                    extension_kind: EnumOrUnknown::new(extension_kind(uri)?),
                    ..Default::default()
                }],
                ..Default::default()
            })
        })
        .collect();
    BatchedEntityRequest {
        entity_request,
        ..Default::default()
    }
    .write_to_bytes()
    .map_err(|_| SpotifyFailure::failed())
}

/// What came back, by reference: a status and the message.
#[derive(Default)]
pub struct Answers(HashMap<String, (i32, Vec<u8>)>);

impl Answers {
    pub fn parse(body: &[u8]) -> Result<Self, SpotifyFailure> {
        let response = BatchedExtensionResponse::parse_from_bytes(body)
            .map_err(|_| SpotifyFailure::failed())?;
        let entities = response
            .extended_metadata
            .into_iter()
            .flat_map(|list| list.extension_data)
            .map(|mut one| {
                let value = one
                    .extension_data
                    .take()
                    .map_or(Vec::new(), |any| any.value);
                // An entity that says nothing about its status but has data is fine.
                let status = match one.header.status_code {
                    0 if !value.is_empty() => OK,
                    status => status,
                };
                (one.entity_uri, (status, value))
            })
            .collect();
        Ok(Self(entities))
    }

    fn get<M: Message>(&self, uri: &str) -> Result<M, SpotifyFailure> {
        match self.0.get(uri) {
            Some((OK, value)) => M::parse_from_bytes(value).map_err(|_| SpotifyFailure::failed()),
            Some((NOT_FOUND, _)) => Err(SpotifyFailure::not_found()),
            _ => Err(SpotifyFailure::failed()),
        }
    }
}

/// A page without the details of its songs and releases.
pub enum Outline {
    Artist {
        artist: Artist,
        tracks: Vec<String>,
        releases: Vec<String>,
        /// Releases of others that the artist is on.
        appears_on: Vec<String>,
    },
    Album {
        album: Release,
        tracks: Vec<String>,
    },
}

/// The outline of `uri` from the first answer.
pub fn outline(uri: &str, answers: &Answers, access: &Access) -> Result<Outline, SpotifyFailure> {
    if let Some(id) = base62_of(uri, "artist") {
        let found: metadata::Artist = answers.get(uri)?;
        let name = clean_text(found.name()).ok_or_else(SpotifyFailure::not_found)?;
        let releases = releases(&found);
        return Ok(Outline::Artist {
            artist: Artist {
                id: uri.to_owned(),
                name,
                permalink: format!("https://open.spotify.com/artist/{id}"),
                avatar_url: picture(&found.portrait_group.image, &found.portrait, &LARGE_FIRST),
                banner_url: None,
            },
            tracks: top_tracks(&found, &access.country),
            appears_on: appears_on(&found, &releases),
            releases,
        });
    }
    base62_of(uri, "album").ok_or_else(SpotifyFailure::unsupported)?;
    let found: metadata::Album = answers.get(uri)?;
    let tracks: Vec<String> = found
        .disc
        .iter()
        .flat_map(|disc| &disc.track)
        .filter_map(|track| uri_of("track", track.gid()))
        .collect();
    let mut album = release(uri, &found, &LARGE_FIRST).ok_or_else(SpotifyFailure::not_found)?;
    album.artist_permalink = album
        .artists
        .first()
        .and_then(|credit| base62_of(&credit.id, "artist"))
        .map(|id| format!("https://open.spotify.com/artist/{id}"));
    Ok(Outline::Album { album, tracks })
}

impl Outline {
    /// Every song and release to ask for, each once.
    pub fn wanted(&self) -> Vec<String> {
        let (tracks, releases, appears_on): (&[String], &[String], &[String]) = match self {
            Self::Artist {
                tracks,
                releases,
                appears_on,
                ..
            } => (tracks, releases, appears_on),
            Self::Album { tracks, .. } => (&tracks[..tracks.len().min(MAX_TRACKS)], &[], &[]),
        };
        let mut seen = HashSet::new();
        tracks
            .iter()
            .chain(releases)
            .chain(appears_on)
            .filter(|uri| seen.insert(uri.as_str()))
            .take(MAX_ENTITIES)
            .cloned()
            .collect()
    }

    /// The page, from the second answer. A song or release that did not come is left out.
    pub fn fill(self, details: &Answers, access: &Access) -> Page {
        let of_country = |uris: &[String]| -> Vec<Release> {
            uris.iter()
                .filter_map(|uri| {
                    let found: metadata::Album = details.get(uri).ok()?;
                    allowed(&found.restriction, &access.country)
                        .then(|| release(uri, &found, &MIDDLE_FIRST))?
                })
                .collect()
        };
        match self {
            Self::Artist {
                artist,
                tracks,
                releases,
                appears_on,
            } => Page::Artist {
                artist,
                tracks: tracks
                    .iter()
                    .filter_map(|uri| {
                        let found: metadata::Track = details.get(uri).ok()?;
                        playable(&found, &access.country).then(|| track(uri, &found, None))?
                    })
                    .collect(),
                // The artist's own first: Banana leaves out from the end what does not fit.
                releases: newest_first(of_country(&releases))
                    .into_iter()
                    .chain(
                        newest_first(of_country(&appears_on))
                            .into_iter()
                            .map(|release| Release {
                                appears_on: true,
                                ..release
                            }),
                    )
                    .collect(),
            },
            Self::Album { album, tracks } => Page::Album {
                tracks: tracks
                    .iter()
                    .take(MAX_TRACKS)
                    .filter_map(|uri| track(uri, &details.get(uri).ok()?, Some(&album)))
                    .collect(),
                album,
            },
        }
    }
}

/// Liked songs from their details, in the order of `uris`. A song that did not come, or that cannot play in the
/// listener's country, is left out.
pub fn liked(uris: &[String], details: &Answers, access: &Access) -> Vec<Track> {
    uris.iter()
        .filter_map(|uri| {
            let found: metadata::Track = details.get(uri).ok()?;
            playable(&found, &access.country).then(|| track(uri, &found, None))?
        })
        .collect()
}

fn uri_of(kind: &str, gid: &[u8]) -> Option<String> {
    let id = SpotifyId::from_raw(gid).ok()?;
    Some(format!("spotify:{kind}:{}", id.to_base62()))
}

/// The top songs of `country`, or of the first country that has any.
fn top_tracks(artist: &metadata::Artist, country: &str) -> Vec<String> {
    let lists = || artist.top_track.iter().filter(|top| !top.track.is_empty());
    let Some(top) = lists()
        .find(|top| top.country() == country)
        .or_else(|| lists().next())
    else {
        return Vec::new();
    };
    unique(top.track.iter().filter_map(|t| uri_of("track", t.gid())))
        .take(MAX_TOP_TRACKS)
        .collect()
}

/// Spotify groups the editions of one release. The first of a group is the one to show.
fn first(groups: &[metadata::AlbumGroup]) -> Vec<String> {
    groups
        .iter()
        .filter_map(|group| uri_of("album", group.album.first()?.gid()))
        .collect()
}

/// The releases of others to ask for, without any that is among the artist's `own`.
fn appears_on(artist: &metadata::Artist, own: &[String]) -> Vec<String> {
    unique(first(&artist.appears_on_group).into_iter())
        .filter(|uri| !own.contains(uri))
        .take(MAX_APPEARS_ON)
        .collect()
}

/// The artist's own releases to ask for.
fn releases(artist: &metadata::Artist) -> Vec<String> {
    let mut all = first(&artist.album_group);
    all.truncate(MAX_ALBUMS);
    all.extend(first(&artist.single_group));
    all.truncate(MAX_WITH_SINGLES);
    all.extend(first(&artist.compilation_group));
    unique(all.into_iter()).take(MAX_RELEASES).collect()
}

fn unique(uris: impl Iterator<Item = String>) -> impl Iterator<Item = String> {
    let mut seen = HashSet::new();
    uris.filter(move |uri| seen.insert(uri.clone()))
}

/// Newest first. When there are more than Banana takes, singles are the first to go.
fn newest_first(mut releases: Vec<Release>) -> Vec<Release> {
    let newer = |a: &Release, b: &Release| b.release_date.cmp(&a.release_date);
    releases.sort_by(|a, b| {
        let single = |one: &Release| one.kind == ReleaseKind::Single;
        single(a).cmp(&single(b)).then_with(|| newer(a, b))
    });
    releases.truncate(MAX_COLLECTIONS);
    releases.sort_by(newer);
    releases
}

fn track(uri: &str, found: &metadata::Track, on: Option<&Release>) -> Option<Track> {
    let id = base62_of(uri, "track")?;
    let title = clean_text(found.name())?;
    let (artist, artists) = credits(&found.artist)?;
    let album = found.album.as_ref();
    Some(Track {
        id: uri.to_owned(),
        title,
        artist,
        album: album
            .and_then(|album| clean_text(album.name()))
            .or_else(|| on.map(|release| release.title.clone())),
        duration_ms: u64::try_from(found.duration())
            .ok()
            .and_then(sanitize_duration),
        permalink: Some(format!("https://open.spotify.com/track/{id}")),
        artwork_url: album
            .and_then(|album| picture(&album.cover_group.image, &album.cover, &MIDDLE_FIRST)),
        artists,
        // Read with the rest of the song: no request of its own.
        isrc: found
            .external_id
            .iter()
            .find(|external| external.type_().eq_ignore_ascii_case("isrc"))
            .and_then(|external| clean_isrc(external.id())),
    })
}

fn release(uri: &str, found: &metadata::Album, sizes: &[Size]) -> Option<Release> {
    use metadata::album::Type;
    let id = base62_of(uri, "album")?;
    // Newer records name the type as text, which tells an EP from a single.
    let kind = match (
        found.type_str().to_ascii_lowercase().as_str(),
        found.type_(),
    ) {
        ("ep", _) | (_, Type::EP) => ReleaseKind::Ep,
        ("single", _) | (_, Type::SINGLE) => ReleaseKind::Single,
        (_, Type::AUDIOBOOK | Type::PODCAST) => return None,
        _ => ReleaseKind::Album,
    };
    let (artist, artists) = credits(&found.artist)?;
    let date = found.date.as_ref().and_then(date);
    let songs: usize = found.disc.iter().map(|disc| disc.track.len()).sum();
    Some(Release {
        id: uri.to_owned(),
        title: clean_text(found.name())?,
        kind,
        artist,
        artist_permalink: None,
        permalink: format!("https://open.spotify.com/album/{id}"),
        artwork_url: picture(&found.cover_group.image, &found.cover, sizes),
        release_year: date.as_ref().map(|date| date[..4].to_owned()),
        release_date: date,
        track_count: u32::try_from(songs).ok().filter(|songs| *songs > 0),
        appears_on: false,
        artists,
    })
}

fn credits(artists: &[metadata::Artist]) -> Option<(String, Vec<crate::protocol::Credit>)> {
    joined_credits(
        artists
            .iter()
            .map(|artist| (uri_of("artist", artist.gid()), artist.name())),
    )
}

/// `YYYY-MM-DD`, or only as much as is known.
fn date(date: &metadata::Date) -> Option<String> {
    let year = Some(date.year()).filter(|year| (1000..=9999).contains(year))?;
    if !(1..=12).contains(&date.month()) {
        return Some(format!("{year}"));
    }
    if !(1..=31).contains(&date.day()) {
        return Some(format!("{year}-{:02}", date.month()));
    }
    Some(format!("{year}-{:02}-{:02}", date.month(), date.day()))
}

/// 640 px, for the top of a page.
const LARGE_FIRST: [Size; 3] = [Size::LARGE, Size::DEFAULT, Size::SMALL];
/// 300 px, for rows and cards.
const MIDDLE_FIRST: [Size; 3] = [Size::DEFAULT, Size::LARGE, Size::SMALL];

fn picture(
    group: &[metadata::Image],
    single: &[metadata::Image],
    sizes: &[Size],
) -> Option<String> {
    sizes.iter().find_map(|size| {
        group
            .iter()
            .chain(single)
            .find(|image| image.size() == *size && image.file_id().len() == 20)
            .map(|image| {
                let hex: String = image.file_id().iter().map(|b| format!("{b:02x}")).collect();
                format!("https://i.scdn.co/image/{hex}")
            })
    })
}

/// Whether a song can be played in `country`: itself, or through another edition the player swaps in.
fn playable(track: &metadata::Track, country: &str) -> bool {
    allowed(&track.restriction, country)
        || track
            .alternative
            .iter()
            .any(|other| allowed(&other.restriction, country))
}

/// The first restriction for Premium accounts decides, as in the player.
fn allowed(restrictions: &[metadata::Restriction], country: &str) -> bool {
    let listed = |codes: &str| codes.as_bytes().chunks(2).any(|c| c == country.as_bytes());
    country.is_empty()
        || restrictions
            .iter()
            .filter(|one| one.catalogue_str.iter().any(|name| name == "premium"))
            .find_map(|one| match one.country_restriction.as_ref()? {
                Country_restriction::CountriesAllowed(codes) => Some(listed(codes)),
                Country_restriction::CountriesForbidden(codes) => Some(!listed(codes)),
                _ => None,
            })
            .unwrap_or(true)
}

#[cfg(test)]
pub(crate) mod tests {
    //! The answers here are made by hand from librespot's message definitions, not recorded from Spotify.

    use super::*;
    use crate::protocol::Credit;
    use librespot_protocol::entity_extension_data::{
        EntityExtensionData, EntityExtensionDataHeader,
    };
    use librespot_protocol::extended_metadata::EntityExtensionDataArray;
    use librespot_protocol::metadata::{
        Album, AlbumGroup, Date, Disc, Image, ImageGroup, Restriction, TopTracks, album,
    };
    use protobuf::well_known_types::any::Any;
    use protobuf::{MessageField, SpecialFields};

    pub(crate) const ARTIST: &str = "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF";
    pub(crate) const ALBUM: &str = "spotify:album:4aawyAB9vmqN3uQ7FjRGTy";

    fn gid(uri: &str) -> Option<Vec<u8>> {
        let id = SpotifyId::from_base62(uri.rsplit(':').next().unwrap()).unwrap();
        Some(id.id.to_be_bytes().to_vec())
    }

    /// `spotify:<kind>:` and `n` as an id.
    fn made(kind: &str, n: u32) -> String {
        format!("spotify:{kind}:{n:022}")
    }

    fn answer(entities: Vec<(String, i32, Option<Vec<u8>>)>) -> Vec<u8> {
        let extension_data = entities
            .into_iter()
            .map(|(uri, status, value)| EntityExtensionData {
                header: MessageField::some(EntityExtensionDataHeader {
                    status_code: status,
                    ..Default::default()
                }),
                entity_uri: uri,
                extension_data: value
                    .map(|value| Any {
                        value,
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            })
            .collect();
        BatchedExtensionResponse {
            extended_metadata: vec![EntityExtensionDataArray {
                extension_data,
                ..Default::default()
            }],
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    }

    fn found(uri: &str, message: &impl Message) -> (String, i32, Option<Vec<u8>>) {
        (uri.to_owned(), 200, Some(message.write_to_bytes().unwrap()))
    }

    fn band() -> metadata::Artist {
        metadata::Artist {
            gid: gid(ARTIST),
            name: Some("Band".into()),
            ..Default::default()
        }
    }

    fn image(byte: u8, size: Size) -> Image {
        Image {
            file_id: Some(vec![byte; 20]),
            size: Some(EnumOrUnknown::new(size)),
            ..Default::default()
        }
    }

    fn images() -> MessageField<ImageGroup> {
        MessageField::some(ImageGroup {
            image: vec![
                image(1, Size::SMALL),
                image(2, Size::DEFAULT),
                image(3, Size::LARGE),
            ],
            ..Default::default()
        })
    }

    fn picture_of(byte: u8) -> Option<String> {
        Some(format!(
            "https://i.scdn.co/image/{}",
            format!("{byte:02x}").repeat(20)
        ))
    }

    fn restriction(countries: Country_restriction) -> Restriction {
        Restriction {
            catalogue_str: vec!["premium".into()],
            country_restriction: Some(countries),
            ..Default::default()
        }
    }

    fn song(name: &str) -> metadata::Track {
        metadata::Track {
            name: Some(name.into()),
            artist: vec![band()],
            duration: Some(200_000),
            album: MessageField::some(Album {
                name: Some("First".into()),
                cover_group: images(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn bare_song(uri: &str) -> metadata::Track {
        metadata::Track {
            gid: gid(uri),
            ..Default::default()
        }
    }

    fn record(name: &str, day: (i32, i32, i32), kind: album::Type, songs: u32) -> Album {
        Album {
            name: Some(name.into()),
            artist: vec![band()],
            type_: Some(EnumOrUnknown::new(kind)),
            date: MessageField::some(Date {
                year: Some(day.0),
                month: Some(day.1),
                day: Some(day.2),
                ..Default::default()
            }),
            cover_group: images(),
            disc: vec![Disc {
                track: (0..songs).map(|n| bare_song(&made("track", n))).collect(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// One release for each number, each with a second edition. The first edition is the one to show.
    fn groups(numbers: &[u32]) -> Vec<AlbumGroup> {
        numbers
            .iter()
            .map(|n| AlbumGroup {
                album: [*n, n + 1000]
                    .map(|n| Album {
                        gid: gid(&made("album", n)),
                        ..Default::default()
                    })
                    .to_vec(),
                ..Default::default()
            })
            .collect()
    }

    /// An artist with `songs` as the top songs of Poland, and `singles`.
    pub(crate) fn artist_answer(songs: &[u32], singles: &[u32]) -> Vec<u8> {
        artist_with_guests(songs, singles, &[])
    }

    fn artist_with_guests(songs: &[u32], singles: &[u32], appears_on: &[u32]) -> Vec<u8> {
        let top = |country: &str, songs: &[u32]| TopTracks {
            country: Some(country.into()),
            track: songs
                .iter()
                .map(|n| bare_song(&made("track", *n)))
                .collect(),
            ..Default::default()
        };
        let artist = metadata::Artist {
            portrait_group: images(),
            top_track: vec![top("US", &[]), top("PL", songs)],
            single_group: groups(singles),
            appears_on_group: groups(appears_on),
            ..band()
        };
        answer(vec![found(ARTIST, &artist)])
    }

    pub(crate) fn album_answer() -> Vec<u8> {
        let album = record("First", (2024, 5, 17), album::Type::ALBUM, 2);
        answer(vec![found(ALBUM, &album)])
    }

    pub(crate) fn album_songs_answer() -> Vec<u8> {
        answer(vec![
            found(&made("track", 1), &song("Two")),
            found(&made("track", 0), &song("One")),
        ])
    }

    fn access(country: &str) -> Access {
        Access {
            country: country.into(),
            ..Access::default()
        }
    }

    fn outline_of(uri: &str, body: &[u8], country: &str) -> Result<Outline, SpotifyFailure> {
        outline(uri, &Answers::parse(body).unwrap(), &access(country))
    }

    #[test]
    fn a_song_carries_its_isrc_from_the_metadata_in_its_one_form() {
        let mut found = song("Night Drive");
        found.external_id = vec![
            metadata::ExternalId {
                type_: Some("upc".into()),
                id: Some("012345678905".into()),
                ..Default::default()
            },
            metadata::ExternalId {
                type_: Some("isrc".into()),
                id: Some("us-rc1-17-00001".into()),
                ..Default::default()
            },
        ];
        let uri = "spotify:track:4cOdK2wGLETKBW3PvgPWqT";
        assert_eq!(
            track(uri, &found, None).unwrap().isrc.as_deref(),
            Some("USRC11700001")
        );
        found.external_id[1].id = Some("not a code".into());
        assert_eq!(
            track(uri, &found, None).unwrap().isrc,
            None,
            "the song stays, without it"
        );
    }

    #[test]
    fn a_request_asks_for_each_thing_as_what_it_is() {
        let uris = [
            ARTIST,
            ALBUM,
            "spotify:track:2TpxZ7JUBn3uw46aR7qd6V",
            "spotify:show:x",
        ];
        let body = request_body(&uris.map(str::to_owned)).unwrap();
        let sent = BatchedEntityRequest::parse_from_bytes(&body).unwrap();
        let kinds: Vec<_> = sent
            .entity_request
            .iter()
            .map(|one| {
                (
                    one.entity_uri.as_str(),
                    one.query[0].extension_kind.unwrap(),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            [
                (ARTIST, ExtensionKind::ARTIST_V4),
                (ALBUM, ExtensionKind::ALBUM_V4),
                (uris[2], ExtensionKind::TRACK_V4)
            ]
        );
        assert_eq!(sent.special_fields, SpecialFields::new());
    }

    #[test]
    fn an_artist_page_has_the_songs_of_the_country_and_the_releases_newest_first() {
        let outline = outline_of(ARTIST, &artist_answer(&[1, 2, 2, 3], &[7, 8, 9]), "PL").unwrap();
        assert_eq!(
            outline.wanted(),
            [
                made("track", 1),
                made("track", 2),
                made("track", 3),
                made("album", 7),
                made("album", 8),
                made("album", 9)
            ]
        );
        let mut blocked = song("Not here");
        blocked.restriction = vec![restriction(Country_restriction::CountriesAllowed(
            "USGB".into(),
        ))];
        let mut swapped = blocked.clone();
        swapped.name = Some("Another edition".into());
        swapped.alternative = vec![song("")];
        let mut ep = record("Older EP", (2023, 0, 0), album::Type::SINGLE, 4);
        ep.type_str = Some("ep".into());
        let details = answer(vec![
            found(&made("track", 1), &song("One")),
            found(&made("track", 2), &blocked),
            found(&made("track", 3), &swapped),
            found(&made("album", 7), &ep),
            found(
                &made("album", 8),
                &record("New single", (2025, 11, 2), album::Type::SINGLE, 1),
            ),
            (made("album", 9), 404, None),
        ]);
        let Page::Artist {
            artist,
            tracks,
            releases,
        } = outline.fill(&Answers::parse(&details).unwrap(), &access("PL"))
        else {
            panic!("an artist");
        };
        assert_eq!((artist.id.as_str(), artist.name.as_str()), (ARTIST, "Band"));
        assert_eq!(artist.avatar_url, picture_of(3));
        assert_eq!(
            artist.permalink,
            "https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF"
        );
        let titles: Vec<_> = tracks.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(titles, ["One", "Another edition"]);
        assert_eq!(tracks[0].artwork_url, picture_of(2));
        assert_eq!(tracks[0].album.as_deref(), Some("First"));
        let shown: Vec<_> = releases
            .iter()
            .map(|one| (one.title.as_str(), one.kind, one.release_date.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("New single", ReleaseKind::Single, Some("2025-11-02")),
                ("Older EP", ReleaseKind::Ep, Some("2023"))
            ]
        );
        assert_eq!(releases[1].track_count, Some(4));
        assert!(releases.iter().all(|one| one.artist_permalink.is_none()));
    }

    #[test]
    fn releases_of_others_come_after_the_artists_own_and_say_so() {
        // 8 is among the artist's own too, so it is not repeated.
        let body = artist_with_guests(&[], &[7, 8], &[8, 20, 21]);
        let outline = outline_of(ARTIST, &body, "PL").unwrap();
        assert_eq!(outline.wanted(), [7, 8, 20, 21].map(|n| made("album", n)));
        let single = |name, year| record(name, (year, 1, 1), album::Type::SINGLE, 1);
        let mut blocked = record("Not here", (2025, 1, 1), album::Type::ALBUM, 9);
        blocked.restriction = vec![restriction(Country_restriction::CountriesForbidden(
            "PL".into(),
        ))];
        let details = answer(vec![
            found(&made("album", 7), &single("Own, older", 2001)),
            found(&made("album", 8), &single("Own, newer", 2002)),
            found(
                &made("album", 20),
                &record("Of another", (2024, 1, 1), album::Type::ALBUM, 9),
            ),
            found(&made("album", 21), &blocked),
        ]);
        let Page::Artist { releases, .. } =
            outline.fill(&Answers::parse(&details).unwrap(), &access("PL"))
        else {
            panic!("an artist");
        };
        let shown: Vec<_> = releases
            .iter()
            .map(|one| (one.title.as_str(), one.appears_on))
            .collect();
        assert_eq!(
            shown,
            [
                ("Own, newer", false),
                ("Own, older", false),
                ("Of another", true)
            ]
        );
    }

    #[test]
    fn an_album_page_keeps_the_order_of_the_album() {
        let outline = outline_of(ALBUM, &album_answer(), "PL").unwrap();
        assert_eq!(outline.wanted(), [made("track", 0), made("track", 1)]);
        let details = Answers::parse(&album_songs_answer()).unwrap();
        let Page::Album { album, tracks } = outline.fill(&details, &access("PL")) else {
            panic!("an album");
        };
        let titles: Vec<_> = tracks.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);
        assert_eq!(album.artwork_url, picture_of(3));
        assert_eq!(album.release_year.as_deref(), Some("2024"));
        assert_eq!(album.track_count, Some(2));
        assert_eq!(
            album.artists,
            [Credit {
                id: ARTIST.into(),
                name: "Band".into()
            }]
        );
        assert_eq!(
            album.artist_permalink.as_deref(),
            Some("https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF")
        );
    }

    #[test]
    fn a_long_list_is_cut_and_a_full_request_stays_within_the_limit() {
        let singles: Vec<u32> = (100..300).collect();
        let outline = outline_of(
            ARTIST,
            &artist_answer(&(1..30).collect::<Vec<_>>(), &singles),
            "PL",
        );
        assert_eq!(
            outline.unwrap().wanted().len(),
            MAX_TOP_TRACKS + MAX_WITH_SINGLES
        );
        // Guest releases have places of their own, so a long list of singles does not push them out.
        let outline = outline_of(
            ARTIST,
            &artist_with_guests(&[1], &singles, &(500..600).collect::<Vec<_>>()),
            "PL",
        );
        assert_eq!(
            outline.unwrap().wanted().len(),
            1 + MAX_WITH_SINGLES + MAX_APPEARS_ON
        );

        let release_of = |n: u32, kind| {
            release(
                &made("album", n),
                &record("x", (2000 + n as i32, 1, 1), kind, 1),
                &MIDDLE_FIRST,
            )
            .unwrap()
        };
        // 40 singles, all newer than 20 albums: the albums stay.
        let all: Vec<_> = (0..60)
            .map(|n| {
                release_of(
                    n,
                    if n < 20 {
                        album::Type::ALBUM
                    } else {
                        album::Type::SINGLE
                    },
                )
            })
            .collect();
        let kept = newest_first(all);
        assert_eq!(kept.len(), MAX_COLLECTIONS);
        let albums = kept.iter().filter(|one| one.kind == ReleaseKind::Album);
        assert_eq!(albums.count(), 20);
        assert_eq!(kept[0].release_year.as_deref(), Some("2059"));
        assert_eq!(kept[49].release_year.as_deref(), Some("2000"));
    }

    #[test]
    fn a_page_that_is_not_there_says_so() {
        let gone = answer(vec![(ARTIST.to_owned(), 404, None)]);
        let failure = |body: &[u8]| outline_of(ARTIST, body, "PL").err();
        assert_eq!(failure(&gone), Some(SpotifyFailure::not_found()));
        assert_eq!(failure(&answer(Vec::new())), Some(SpotifyFailure::failed()));
        assert_eq!(
            failure(&answer(vec![(ARTIST.to_owned(), 500, None)])),
            Some(SpotifyFailure::failed())
        );
        assert!(Answers::parse(b"<html>").is_err());
        // The top songs of another country are better than none.
        let elsewhere = outline_of(ARTIST, &artist_answer(&[5], &[]), "DE").unwrap();
        assert_eq!(elsewhere.wanted(), [made("track", 5)]);
    }

    #[test]
    fn the_first_premium_rule_decides() {
        use Country_restriction::{CountriesAllowed, CountriesForbidden};
        let rule = |countries| vec![restriction(countries)];
        assert!(allowed(&[], "PL"));
        assert!(allowed(&rule(CountriesAllowed("DEPL".into())), "PL"));
        assert!(!allowed(&rule(CountriesAllowed("DEUS".into())), "PL"));
        assert!(!allowed(&rule(CountriesForbidden("PL".into())), "PL"));
        // Codes are read in pairs: "EP" and "LD" hold no PL.
        assert!(!allowed(&rule(CountriesAllowed("EPLD".into())), "PL"));
        assert!(allowed(&rule(CountriesAllowed("DE".into())), ""));
        let mut free = restriction(CountriesForbidden("PL".into()));
        free.catalogue_str = vec!["free".into()];
        assert!(allowed(&[free], "PL"));
    }
}
