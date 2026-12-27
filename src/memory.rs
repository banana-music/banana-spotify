//! What the add-on remembers while it runs, and nowhere else: the pages it loaded a moment ago, and how long Spotify asked
//! it to be quiet.

use crate::library::{Cursor, Listing};
use crate::protocol::{Artist, Release, Track};
use crate::spotify::SpotifyFailure;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_PAGES: usize = 32;
/// The most accounts whose name is known at once. A list of playlists has 300 at most.
const MAX_NAMES: usize = 512;
/// The most cursors handed out and still known. A Play on a whole playlist or on Liked songs reads up to 40 pages one
/// after another, so a list the listener comes back to after a few of those still has its place. Each is a short path
/// and a number.
pub const MAX_CURSORS: usize = 1024;
const PAGE_LIFE: Duration = Duration::from_secs(10 * 60);
/// How long to be quiet after a 429 that names no time.
const DEFAULT_QUIET: Duration = Duration::from_secs(30);
/// How long a stored query counts as unknown to Spotify once it said so.
const REFUSED_LIFE: Duration = Duration::from_secs(10 * 60);
/// How long after a new sign-in a 401 makes no other one: answers that go back and forth must not become a sign-in each.
const RENEW_REST: Duration = Duration::from_secs(5 * 60);
/// How many [`Service`]s there are.
const SERVICES: usize = 6;

/// The Spotify services the add-on asks. Each has a limit of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Search,
    Metadata,
    WebApi,
    /// The wide picture of an artist's page, on the service that searches. A limit there must not stop the search.
    Banner,
    /// The profiles that names come from. A limit there must not stop the lists.
    Profile,
    /// Where a session gets its access token.
    Login,
}

/// A loaded page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    Artist {
        artist: Artist,
        tracks: Vec<Track>,
        releases: Vec<Release>,
    },
    Album {
        album: Release,
        tracks: Vec<Track>,
    },
}

#[derive(Default)]
struct Inner {
    account: u64,
    /// The pages by reference, the one used last at the end.
    pages: VecDeque<(String, Instant, Page)>,
    quiet_until: [Option<Instant>; SERVICES],
    refused_until: [Option<Instant>; SERVICES],
    /// The number of the session in use.
    session: u64,
    /// Spotify answered the session in use with 401, so the next request signs in again.
    renew: bool,
    /// The services a new sign-in was made for that have not taken a token since. Another 401 from one of them makes no
    /// further sign-in.
    renewed_for: [bool; SERVICES],
    /// When a 401 last asked for a new sign-in.
    renewed_at: Option<Instant>,
    /// The places in lists that Banana holds a handle to, the newest at the end. Only the handle leaves the add-on.
    cursors: VecDeque<(String, Cursor)>,
    /// The songs of the playlists read last, by path, the newest at the end, so the next pages of one need no new download.
    playlists: VecDeque<(String, Arc<KeptPlaylist>)>,
    /// The answers of liked songs read last, by path and when, the newest at the end, so the next pages of one need no new
    /// download.
    likes: VecDeque<(String, Instant, Arc<Listing>)>,
    /// The names of accounts by username, the newest at the end. None for one that has no name to show.
    names: VecDeque<(String, Option<String>)>,
}

/// A playlist's songs as one answer listed them, and whether it holds more than that.
#[derive(Debug, PartialEq, Eq)]
pub struct KeptPlaylist {
    pub tracks: Vec<String>,
    pub incomplete: bool,
}

/// The most playlists whose songs are kept at once.
const MAX_KEPT_PLAYLISTS: usize = 4;
/// The most answers of liked songs kept at once.
const MAX_KEPT_LIKES: usize = 4;

#[derive(Default)]
pub struct Memory(Mutex<Inner>);

impl Memory {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes with every sign-out. A page asked for under one number is not kept under another.
    pub fn account(&self) -> u64 {
        self.lock().account
    }

    pub fn page(&self, uri: &str, now: Instant) -> Option<Page> {
        let mut inner = self.lock();
        inner
            .pages
            .retain(|(_, loaded, _)| now.saturating_duration_since(*loaded) < PAGE_LIFE);
        let at = inner.pages.iter().position(|(kept, ..)| kept == uri)?;
        let entry = inner.pages.remove(at)?;
        let page = entry.2.clone();
        inner.pages.push_back(entry);
        Some(page)
    }

    pub fn keep(&self, account: u64, uri: &str, page: &Page, now: Instant) {
        let mut inner = self.lock();
        if inner.account != account {
            return;
        }
        inner.pages.retain(|(kept, ..)| kept != uri);
        if inner.pages.len() == MAX_PAGES {
            inner.pages.pop_front();
        }
        inner.pages.push_back((uri.to_owned(), now, page.clone()));
    }

    /// The wide picture of a kept artist page, which can come after the page went out. The page keeps its age.
    pub fn add_banner(&self, account: u64, uri: &str, banner: &str) {
        let mut inner = self.lock();
        if inner.account != account {
            return;
        }
        if let Some((_, _, Page::Artist { artist, .. })) =
            inner.pages.iter_mut().find(|(kept, ..)| kept == uri)
        {
            artist.banner_url = Some(banner.to_owned());
        }
    }

    /// The user signed out: every page goes, and so does every cursor handed out. Spotify's limits stay.
    pub fn sign_out(&self) {
        let mut inner = self.lock();
        inner.account += 1;
        // A request of this account that is still on its way says nothing about the next one.
        inner.session += 1;
        inner.pages.clear();
        inner.cursors.clear();
        inner.playlists.clear();
        inner.likes.clear();
        inner.names.clear();
        inner.renew = false;
        inner.renewed_for = [false; SERVICES];
        inner.renewed_at = None;
    }

    /// Keeps what the profile of `username` said, asked for with the sign-in of `account`, so it is asked for once.
    pub fn keep_name(&self, account: u64, username: &str, name: Option<String>) {
        let mut inner = self.lock();
        if account != inner.account {
            return;
        }
        inner.names.retain(|(kept, _)| kept != username);
        if inner.names.len() == MAX_NAMES {
            inner.names.pop_front();
        }
        inner.names.push_back((username.to_owned(), name));
    }

    /// What the profile of `username` said: `Some(None)` when it has no name to show, and none when it was not read yet.
    pub fn name(&self, username: &str) -> Option<Option<String>> {
        let inner = self.lock();
        let (_, name) = inner.names.iter().find(|(kept, _)| kept == username)?;
        Some(name.clone())
    }

    /// Changes with every new session. A request notes it, so that a late answer to an earlier session says nothing about
    /// the one in use.
    pub fn session(&self) -> u64 {
        self.lock().session
    }

    /// Another session is in use now.
    pub fn new_session(&self) {
        let mut inner = self.lock();
        inner.session += 1;
        inner.renew = false;
    }

    /// `service` answered 401 to the session numbered `session`. Requests that fail together ask for one new sign-in.
    pub fn unauthorized(&self, session: u64, service: Service, now: Instant) {
        let mut inner = self.lock();
        let rests = inner
            .renewed_at
            .is_some_and(|at| now.saturating_duration_since(at) < RENEW_REST);
        if inner.session == session && !inner.renewed_for[service as usize] && !rests {
            inner.renewed_at = Some(now);
            inner.renewed_for[service as usize] = true;
            inner.renew = true;
        }
    }

    /// `service` took the token of the session numbered `session`, so a later 401 from it may sign in again.
    pub fn authorized(&self, session: u64, service: Service) {
        let mut inner = self.lock();
        if inner.session == session && !inner.renew {
            inner.renewed_for[service as usize] = false;
        }
    }

    /// Whether the next request is to sign in again.
    pub fn wants_new_session(&self) -> bool {
        self.lock().renew
    }

    /// Keeps the songs of the playlist at `path`, read for `account`, in place of what was kept for it before.
    pub fn keep_playlist(&self, account: u64, path: &str, playlist: Arc<KeptPlaylist>) {
        let mut inner = self.lock();
        if account != inner.account {
            return;
        }
        inner.playlists.retain(|(kept, _)| kept != path);
        if inner.playlists.len() == MAX_KEPT_PLAYLISTS {
            inner.playlists.pop_front();
        }
        inner.playlists.push_back((path.to_owned(), playlist));
    }

    /// The songs kept for the playlist at `path`, if any.
    pub fn kept_playlist(&self, path: &str) -> Option<Arc<KeptPlaylist>> {
        let inner = self.lock();
        let (_, playlist) = inner.playlists.iter().find(|(kept, _)| kept == path)?;
        Some(Arc::clone(playlist))
    }

    /// Keeps one answer of liked songs at `path`, read for `account` at `now`, in place of what was kept for it before.
    pub fn keep_likes(&self, account: u64, path: &str, listing: Arc<Listing>, now: Instant) {
        let mut inner = self.lock();
        if account != inner.account {
            return;
        }
        inner.likes.retain(|(kept, ..)| kept != path);
        if inner.likes.len() == MAX_KEPT_LIKES {
            inner.likes.pop_front();
        }
        inner.likes.push_back((path.to_owned(), now, listing));
    }

    /// The answer of liked songs kept for `path`, while it is young.
    pub fn kept_likes(&self, path: &str, now: Instant) -> Option<Arc<Listing>> {
        let inner = self.lock();
        let (_, read, listing) = inner.likes.iter().find(|(kept, ..)| kept == path)?;
        (now.saturating_duration_since(*read) < PAGE_LIFE).then(|| Arc::clone(listing))
    }

    /// Keeps `cursor` and gives the handle Banana sends back for the page after. None when it was made for an account that
    /// has signed out since, or when no random handle can be made.
    pub fn hand_out(&self, cursor: Cursor) -> Option<String> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).ok()?;
        let handle: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut inner = self.lock();
        if cursor.account != inner.account {
            return None;
        }
        if inner.cursors.len() == MAX_CURSORS {
            inner.cursors.pop_front();
        }
        inner.cursors.push_back((handle.clone(), cursor));
        Some(handle)
    }

    /// The place `handle` stands for. It works as often as Banana asks, so a page that failed can be asked for again. A
    /// handle that was changed, made up, pushed out by newer ones or handed out before a sign-out names nothing.
    pub fn cursor(&self, handle: &str) -> Option<Cursor> {
        let inner = self.lock();
        let (_, cursor) = inner.cursors.iter().find(|(kept, _)| kept == handle)?;
        (cursor.account == inner.account).then(|| cursor.clone())
    }

    /// Fails while `service` still wants to be left alone.
    pub fn may_ask(&self, service: Service, now: Instant) -> Result<(), SpotifyFailure> {
        let left = self.lock().quiet_until[service as usize]
            .map(|until| until.saturating_duration_since(now))
            .filter(|left| !left.is_zero());
        match left {
            Some(left) => Err(SpotifyFailure::rate_limited(
                u64::try_from(left.as_millis()).ok(),
            )),
            None => Ok(()),
        }
    }

    /// `service` answered 429, and named `retry_after_ms` or nothing.
    pub fn limited(
        &self,
        service: Service,
        retry_after_ms: Option<u64>,
        now: Instant,
    ) -> SpotifyFailure {
        let quiet = retry_after_ms.map_or(DEFAULT_QUIET, Duration::from_millis);
        self.lock().quiet_until[service as usize] = Some(now + quiet);
        SpotifyFailure::rate_limited(u64::try_from(quiet.as_millis()).ok())
    }

    /// Spotify refused the search query itself, so for a while the other way to search is the only one to try.
    /// Spotify does not take the stored query of `service`.
    pub fn refuse(&self, service: Service, now: Instant) {
        self.lock().refused_until[service as usize] = Some(now + REFUSED_LIFE);
    }

    pub fn refused(&self, service: Service, now: Instant) -> bool {
        self.lock().refused_until[service as usize].is_some_and(|until| now < until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(name: &str) -> Page {
        Page::Artist {
            artist: Artist {
                id: String::new(),
                name: name.into(),
                permalink: String::new(),
                avatar_url: None,
                banner_url: None,
            },
            tracks: Vec::new(),
            releases: Vec::new(),
        }
    }

    #[test]
    fn pages_are_few_young_and_of_this_account() {
        let (memory, now) = (Memory::default(), Instant::now());
        let account = memory.account();
        for n in 0..MAX_PAGES {
            memory.keep(account, &n.to_string(), &page("x"), now);
        }
        // Used again, so page 1 is the oldest when the next one needs a place.
        assert!(memory.page("0", now).is_some());
        memory.keep(account, "new", &page("new"), now);
        assert_eq!(memory.page("new", now), Some(page("new")));
        assert!(memory.page("0", now).is_some());
        assert!(memory.page("1", now).is_none());
        assert!(memory.page("0", now + PAGE_LIFE).is_none());

        memory.keep(account, "a", &page("a"), now);
        memory.sign_out();
        assert!(memory.page("a", now).is_none());
        // One that was still loading when the user signed out.
        memory.keep(account, "a", &page("a"), now);
        assert!(memory.page("a", now).is_none());
    }

    #[test]
    fn a_wide_picture_that_comes_late_goes_into_the_kept_page_of_this_account_only() {
        let (memory, now) = (Memory::default(), Instant::now());
        let account = memory.account();
        // Nothing kept yet: the page that is still loading takes the picture itself.
        memory.add_banner(account, "a", "picture");
        assert!(memory.page("a", now).is_none());
        memory.keep(account, "a", &page("a"), now);
        memory.keep(account, "b", &page("b"), now);
        memory.add_banner(account, "a", "picture");
        let Some(Page::Artist { artist, .. }) = memory.page("a", now) else {
            panic!("kept");
        };
        assert_eq!(artist.banner_url.as_deref(), Some("picture"));
        assert_eq!(memory.page("b", now), Some(page("b")));
        assert!(
            memory.page("a", now + PAGE_LIFE).is_none(),
            "as old as before"
        );

        memory.sign_out();
        memory.keep(memory.account(), "a", &page("a"), now);
        memory.add_banner(account, "a", "picture");
        assert_eq!(
            memory.page("a", now),
            Some(page("a")),
            "asked for before the sign-out"
        );
    }

    #[test]
    fn a_401_from_before_a_sign_out_says_nothing_about_the_next_account() {
        let (memory, now) = (Memory::default(), Instant::now());
        let earlier = memory.session();
        memory.sign_out();
        memory.unauthorized(earlier, Service::Search, now);
        assert!(!memory.wants_new_session());
        memory.unauthorized(memory.session(), Service::Search, now);
        assert!(memory.wants_new_session());
    }

    #[test]
    fn a_limited_service_is_left_alone_until_the_time_it_named() {
        let (memory, now) = (Memory::default(), Instant::now());
        let ms = |left| Err(SpotifyFailure::rate_limited(Some(left)));
        assert_eq!(
            Err::<(), _>(memory.limited(Service::Metadata, Some(7_000), now)),
            ms(7_000)
        );
        let later = now + Duration::from_secs(5);
        assert_eq!(memory.may_ask(Service::Metadata, later), ms(2_000));
        assert_eq!(memory.may_ask(Service::Search, later), Ok(()));
        memory.sign_out();
        assert_eq!(memory.may_ask(Service::Metadata, later), ms(2_000));
        assert_eq!(
            memory.may_ask(Service::Metadata, now + Duration::from_secs(7)),
            Ok(())
        );
        memory.limited(Service::Search, None, now);
        assert_eq!(memory.may_ask(Service::Search, now), ms(30_000));
    }

    #[test]
    fn liked_songs_are_kept_a_while_for_this_account_only() {
        let (memory, now) = (Memory::default(), Instant::now());
        let account = memory.account();
        let listing = |n: usize| {
            Arc::new(Listing {
                tracks: vec![format!("spotify:track:{n:0>22}")],
                ..Listing::default()
            })
        };
        for n in 0..=MAX_KEPT_LIKES {
            memory.keep_likes(account, &n.to_string(), listing(n), now);
        }
        assert!(
            memory.kept_likes("0", now).is_none(),
            "pushed out by newer ones"
        );
        assert_eq!(memory.kept_likes("1", now), Some(listing(1)));
        memory.keep_likes(account, "1", listing(7), now);
        assert_eq!(memory.kept_likes("1", now), Some(listing(7)), "read again");
        assert!(memory.kept_likes("1", now + PAGE_LIFE).is_none(), "too old");
        memory.sign_out();
        assert!(memory.kept_likes("2", now).is_none());
        memory.keep_likes(account, "2", listing(2), now);
        assert!(
            memory.kept_likes("2", now).is_none(),
            "read before the sign-out"
        );
    }
}
