//! Spotify session storage under `BANANA_ADDON_DATA`, track link parsing, and `librespot` backend
//! checks.
//!
//! All credentials and audio cache files stay strictly inside `BANANA_ADDON_DATA`. No password or
//! secret is ever logged or written outside that directory.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use librespot_core::cache::Cache;
use librespot_playback::audio_backend;
use url::Url;

/// Environment variable set by Banana pointing to this add-on's writable AppContainer directory.
pub const DATA_DIR_ENV: &str = "BANANA_ADDON_DATA";
const CREDENTIALS_SUBDIR: &str = "credentials";
const AUDIO_SUBDIR: &str = "audio";
const CREDENTIALS_FILE: &str = "credentials.json";
const SPOTIFY_ID_LEN: usize = 22;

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

    /// Builds a `librespot` cache rooted strictly inside `BANANA_ADDON_DATA`.
    pub fn librespot_cache(&self) -> io::Result<Cache> {
        self.ensure_dirs()?;
        Cache::new(
            Some(self.credentials_dir.clone()),
            None,
            Some(self.audio_dir.clone()),
            None,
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

    /// Reads whether reusable `librespot` credentials exist in `BANANA_ADDON_DATA` and returns the
    /// sanitized username when present.
    pub fn cached_username(&self) -> Option<String> {
        let paths = self.paths.as_ref()?;
        if !paths.credentials_file().is_file() {
            return None;
        }
        let cache = paths.librespot_cache().ok()?;
        let creds = cache.credentials()?;
        let name = creds.username?;
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.chars().take(60).collect())
    }

    /// Removes stored `librespot` credentials from `BANANA_ADDON_DATA`.
    pub fn clear_credentials(&self) -> io::Result<()> {
        let Some(paths) = &self.paths else {
            return Ok(());
        };
        let file = paths.credentials_file();
        if file.exists() {
            remove_file_if_present(&file)?;
        }
        Ok(())
    }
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
    if raw.is_empty() || raw.len() > 500 || raw.chars().any(char::is_whitespace) {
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

#[cfg(test)]
mod tests {
    use super::*;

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

        // Write a dummy file at the credentials path and verify sign-out clears it.
        fs::write(paths.credentials_file(), b"{}").unwrap();
        assert!(paths.credentials_file().is_file());
        store.clear_credentials().unwrap();
        assert!(!paths.credentials_file().exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
