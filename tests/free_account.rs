//! In a program of its own: what Spotify said about the account is kept once for the whole process, and other tests that
//! ask for the account state clear it.

use banana_spotify::free_account::{forget, seen, watch};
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
