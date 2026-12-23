//! Keeps the add-on running when the account that signs in has no Premium.
//!
//! `librespot` plays for Premium accounts only. When Spotify says that an account is of another kind, `librespot` logs one
//! line and ends the whole process, which Banana can only show as an add-on that stopped. That line comes from the task
//! that reads the session's messages, just before the process would end. The logger here takes it as the news it is and
//! ends that task instead. The session is of no use afterwards; [`crate::spotify::SpotifyRuntime`] drops it and removes
//! the sign-in.
//!
//! This leans on the wording of the pinned `librespot`. The test below ends the test run when an update changes it.

use log::{Level, LevelFilter, Log, Metadata, Record};
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, Ordering};

// `cargo test` ignores `panic` in a profile, so no test would notice.
#[cfg(panic = "abort")]
compile_error!("ending only the task needs a build that unwinds");

const TARGET: &str = "librespot_core::session";
const LINE: &str = "librespot does not support";

static SEEN: AtomicBool = AtomicBool::new(false);
static WATCH: Watch = Watch;

struct Watch;

impl Log for Watch {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() == Level::Error && metadata.target() == TARGET
    }

    /// Writes nothing: `librespot`'s lines can hold the account name.
    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) && record.args().to_string().starts_with(LINE) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_core::{Session, SessionConfig};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn an_account_without_premium_is_noticed_and_does_not_end_the_process() {
        watch();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _current = runtime.enter();
        let session = Session::new(SessionConfig::default(), None);
        // The same check runs when Spotify's own message about the account arrives.
        let told = |kind: &str| {
            forget();
            let set = AssertUnwindSafe(|| session.set_user_attribute("type", kind));
            (catch_unwind(set).is_ok(), seen())
        };
        assert_eq!(told("free"), (false, true));
        assert_eq!(told("premium"), (true, false));
        assert_eq!(
            session.get_user_attribute("type").as_deref(),
            Some("premium")
        );
    }
}
