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
pub const MAX_QUERY_BYTES: usize = 120;
pub const MAX_URL_BYTES: usize = 500;
/// Capabilities declared honestly in Phase 2 (`play` waits for Step 2 host playback frames).
pub const CAPABILITIES: [&str; 3] = ["search", "resolve", "account"];

/// Banana to the add-on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HostMessage {
    Hello { protocol: u32, banana: String },
    Search { id: u32, query: String },
    Resolve { id: u32, url: String },
    Account { id: u32, action: AccountAction },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountAction {
    Status,
    SignIn,
    SignOut,
}

/// One track in a `results` answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Track {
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
    },
    Results {
        id: u32,
        tracks: Vec<Track>,
    },
    Account {
        id: u32,
        signed_in: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needs: Option<AccountNeed>,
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
}

impl AddonMessage {
    pub fn is_bounded(&self) -> bool {
        match self {
            Self::Hello {
                protocol,
                capabilities,
                name,
            } => {
                *protocol == PROTOCOL
                    && capabilities.len() <= 8
                    && capabilities
                        .iter()
                        .all(|c| matches!(c.as_str(), "search" | "resolve" | "account" | "play"))
                    && name.as_ref().is_none_or(|n| n.chars().count() <= 60)
            }
            Self::Results { tracks, .. } => tracks.len() <= MAX_TRACKS,
            Self::Account { display, .. } => {
                display.as_ref().is_none_or(|d| d.chars().count() <= 60)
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
        Some("account") => &["type", "id", "action"],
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
    fn addon_hello_and_account_golden_frames_match_host_contract() {
        let hello = AddonMessage::Hello {
            protocol: PROTOCOL,
            capabilities: vec!["account".into()],
            name: Some("Spotify (unofficial)".into()),
        };
        let expected = r#"{"type":"hello","protocol":1,"capabilities":["account"],"name":"Spotify (unofficial)"}"#;
        assert_eq!(encode_frame(&hello).unwrap(), framed(expected));
        assert_eq!(decode_addon(expected.as_bytes()).unwrap(), hello);

        let account = AddonMessage::Account {
            id: 3,
            signed_in: false,
            display: None,
            needs: Some(AccountNeed::Premium),
        };
        let expected_account = r#"{"type":"account","id":3,"signedIn":false,"needs":"premium"}"#;
        assert_eq!(encode_frame(&account).unwrap(), framed(expected_account));
        assert_eq!(decode_addon(expected_account.as_bytes()).unwrap(), account);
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
