//! Keeps the add-on running when the account that signs in has no Premium.
//!
//! `librespot` plays for Premium accounts only. When Spotify says that an account is of another kind, `librespot` logs one
//! line and ends the whole process, which Banana can only show as an add-on that stopped. That line comes from the task
//! that reads the session's messages, just before the process would end. The logger here takes it as the news it is and
//! ends that task instead. The session is of no use afterwards; [`crate::spotify::SpotifyRuntime`] drops it and removes
//! the sign-in.
//!
//! This leans on the wording of the pinned `librespot`. The test in `tests/free_account.rs` ends its run when an update
//! changes it.
//!
//! The same logger counts the song keys Spotify refused ([`keys_refused`]), so that playback does not try such a song
//! again.

use log::{Level, LevelFilter, Log, Metadata, Record};
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// `cargo test` ignores `panic` in a profile, so no test would notice.
#[cfg(panic = "abort")]
compile_error!("ending only the task needs a build that unwinds");

const TARGET: &str = "librespot_core::session";
const LINE: &str = "librespot does not support";
/// Where `librespot` says that Spotify refused the key of a song, as opposed to not answering in time.
const KEY_TARGET: &str = "librespot_core::audio_key";
const KEY_LINE: &str = "error audio key";

static SEEN: AtomicBool = AtomicBool::new(false);
static KEYS_REFUSED: AtomicU64 = AtomicU64::new(0);
static WATCH: Watch = Watch;

struct Watch;

impl Log for Watch {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() == Level::Error
            && (metadata.target() == TARGET || metadata.target() == KEY_TARGET)
    }

    /// Writes nothing: `librespot`'s lines can hold the account name.
    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = record.args().to_string();
        if record.target() == KEY_TARGET {
            if line.starts_with(KEY_LINE) {
                KEYS_REFUSED.fetch_add(1, Ordering::SeqCst);
            }
        } else if line.starts_with(LINE) {
            SEEN.store(true, Ordering::SeqCst);
            // Unwinds the task without a panic message. Tokio catches it and drops the task.
            resume_unwind(Box::new(LINE));
        }
    }

    fn flush(&self) {}
}

/// Starts watching. To be called once, before the first session.
pub fn watch() {
    if log::set_logger(&WATCH).is_ok() {
        log::set_max_level(LevelFilter::Error);
    }
}

/// Forgets what an earlier session said.
pub fn forget() {
    SEEN.store(false, Ordering::SeqCst);
}

/// Whether Spotify said that the account of the newest session has no Premium.
pub fn seen() -> bool {
    SEEN.load(Ordering::SeqCst)
}

/// How many song keys Spotify has refused since the add-on started. Only the change matters.
pub fn keys_refused() -> u64 {
    KEYS_REFUSED.load(Ordering::SeqCst)
}
