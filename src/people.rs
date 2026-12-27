//! The names of Spotify accounts. Spotify's lists say who made a playlist with the account's username, and for most accounts
//! that is a row of random letters and digits. The name people see is in the account's public profile, which librespot asks for
//! too (`SpClient::get_user_profile`). Nothing needs it: any failure only leaves the name out.

use crate::playlists::path_name;
use crate::spotify::sanitize_display;
use serde::Deserialize;

/// Spotify's own account. It needs no profile, and Banana writes its name.
const SPOTIFY: &str = "spotify";
/// Stands for an owner whose name is not known: a playlist needs one, and the username is never it.
const UNNAMED: &str = "Spotify";
/// A username this long was made by Spotify, not chosen by a person.
const MADE_UP_LEN: usize = 20;

/// Where the profile of `username` is. The account's own lists are left out of it.
pub fn profile_path(username: &str) -> Option<String> {
    let name = path_name(username)?;
    Some(format!(
        "/user-profile-view/v3/profile/{name}?playlist_limit=0&artist_limit=0&episode_limit=0"
    ))
}

#[derive(Deserialize)]
struct Profile {
    name: Option<String>,
}

/// Whether `username` looks made up by Spotify: a long one, or one of digits alone.
fn is_made_up(username: &str) -> bool {
    username.len() >= MADE_UP_LEN || username.bytes().all(|b| b.is_ascii_digit())
}

/// The name in the answer of `profile_path(username)`. None when there is none, also when it only repeats a username that
/// Spotify made up.
pub fn parse(username: &str, body: &[u8]) -> Option<String> {
    let profile: Profile = serde_json::from_slice(body).ok()?;
    let name = sanitize_display(&profile.name?)?;
    (name != username || !is_made_up(username)).then_some(name)
}

/// Whether the profile of `owner` says more than the add-on knows.
pub fn has_profile(owner: &str) -> bool {
    owner != SPOTIFY
}

/// Hangul fillers that take no space and still count as letters. Left out of a name, as the other invisible characters are.
fn is_filler(c: char) -> bool {
    matches!(c, '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

/// Whether `name` reads as Spotify's own: in any case, and with spaces, marks or invisible characters in it.
fn passes_for_spotify(name: &str) -> bool {
    let letters: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() && !is_filler(*c))
        .collect();
    letters.eq_ignore_ascii_case(SPOTIFY)
}

/// What a playlist of `owner` says it is by, when its profile gave `name`. Only Spotify's own account is `spotify`, which
/// Banana shows as Spotify. Someone who calls themselves that gets no name, so that nobody passes for it. A name made of
/// invisible characters is the same as no name.
pub fn shown_owner(owner: &str, name: Option<String>) -> String {
    if !has_profile(owner) {
        return SPOTIFY.to_owned();
    }
    let name = name.and_then(|name| sanitize_display(&name));
    name.filter(|name| !passes_for_spotify(name))
        .unwrap_or_else(|| UNNAMED.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "21madeupmadeupmadeupmadeu";

    #[test]
    fn a_profile_gives_the_name_and_never_the_code() {
        let name = |body: &str| parse(CODE, body.as_bytes());
        assert_eq!(
            name(r#"{"uri":"spotify:user:x","name":" Ana\n\u202eSilva ","image_url":""}"#)
                .as_deref(),
            Some("Ana Silva"),
            "cleaned like every other text"
        );
        assert_eq!(
            name(&format!(r#"{{"name":"{}"}}"#, "é".repeat(100))),
            Some("é".repeat(60)),
            "as short as Banana takes a name"
        );
        for nothing in [
            r#"{"uri":"spotify:user:x"}"#,
            r#"{"name":null}"#,
            r#"{"name":" \u200b "}"#,
            r#"{"name":7}"#,
            "<html>",
            "",
        ] {
            assert_eq!(name(nothing), None, "{nothing}");
        }
        assert_eq!(name(&format!(r#"{{"name":"{CODE}"}}"#)), None);
        assert_eq!(
            parse("11234567890", br#"{"name":"11234567890"}"#),
            None,
            "a short code of digits alone"
        );
        assert_eq!(
            parse("11234567890", br#"{"name":"1999"}"#).as_deref(),
            Some("1999"),
            "a name of digits that is not the code"
        );
        assert_eq!(
            parse("nate", br#"{"name":"nate"}"#).as_deref(),
            Some("nate"),
            "a username its owner chose is a name"
        );
    }

    #[test]
    fn a_profile_is_asked_for_by_username_only() {
        assert_eq!(
            profile_path("a b/../c?d").as_deref(),
            Some(
                "/user-profile-view/v3/profile/a%20b%2F..%2Fc%3Fd?playlist_limit=0&artist_limit=0&episode_limit=0"
            )
        );
        assert_eq!(profile_path(""), None);
        assert_eq!(profile_path(&"a".repeat(65)), None);
    }

    #[test]
    fn an_owner_without_a_name_is_not_shown_by_the_code() {
        assert_eq!(shown_owner(CODE, Some("Ana".into())), "Ana");
        assert_eq!(shown_owner(CODE, None), "Spotify");
        assert_eq!(shown_owner("spotify", None), "spotify");
        let fillers = "\u{115F}\u{1160}\u{3164}\u{FFA0}";
        assert_eq!(shown_owner(CODE, Some(fillers.into())), "Spotify");
        assert_eq!(
            shown_owner(CODE, Some(format!("Spot{fillers}ify"))),
            "Spotify"
        );
    }

    #[test]
    fn only_spotifys_own_account_is_sent_as_spotify() {
        for name in [
            "spotify",
            "Spotify",
            "SPOTIFY",
            "  spotify ",
            "Spot\u{200b}ify",
            "spotify\u{200d}",
            "S p o t i f y",
            "Spotify.",
            "Spot\u{115F}ify",
            "Spot\u{1160}ify",
            "Spot\u{3164}ify",
            "Spot\u{FFA0}ify",
        ] {
            let profile = format!(r#"{{"name":"{name}"}}"#);
            let read = parse(CODE, profile.as_bytes());
            assert!(read.is_some(), "{name}");
            assert_eq!(shown_owner(CODE, read), UNNAMED, "{name}");
        }
        for name in ["Spotify Fan", "Ana"] {
            assert_eq!(shown_owner(CODE, Some(name.into())), name);
        }
        // The account itself, whatever it calls itself.
        assert_eq!(shown_owner(SPOTIFY, Some("Ana".into())), "spotify");
    }
}
