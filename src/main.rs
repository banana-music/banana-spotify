//! `banana-spotify`: stdio add-on for Banana.
//!
//! Speaks the length-prefixed JSON protocol from `docs/addons.md` on stdin and stdout.
//! Only protocol frames go to stdout; diagnostic lines go to stderr, which the host discards.

use banana_spotify::free_account;
use banana_spotify::memory::Page;
use banana_spotify::playback::{Events, Playback};
use banana_spotify::protocol::{
    AccountAction, AccountNeed, AddonMessage, CAPABILITIES, ErrorCode, Features, FrameError,
    FrameReader, HomeShelf, HostMessage, LibraryList, MAX_TO_ADDON, PROTOCOL, decode_host,
    encode_frame, write_frame,
};
use banana_spotify::spotify::{
    AccountView, Lookups, SpotifyFailure, SpotifyRuntime, is_page_uri, parse_track_id,
    validate_query,
};
use std::collections::VecDeque;
use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

const NAME: &str = "Spotify (unofficial)";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("banana-spotify: {reason}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let mut reader = FrameReader::new(BufReader::new(stdin.lock()), MAX_TO_ADDON);

    let first = reader
        .next_frame()
        .map_err(read_error)?
        .ok_or("input ended before hello")?;
    match decode_host(&first).map_err(|_| "malformed hello".to_string())? {
        HostMessage::Hello { protocol, .. } if protocol == PROTOCOL => {}
        HostMessage::Hello { protocol, .. } => {
            return Err(format!("host protocol {protocol} is not supported"));
        }
        _ => return Err("expected hello before any request".into()),
    }

    let hello = AddonMessage::Hello {
        protocol: PROTOCOL,
        capabilities: CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
        name: Some(NAME.into()),
    };
    send(&hello)?;

    free_account::watch();
    let runtime = SpotifyRuntime::from_env()?;
    // Player events arrive on another thread. A write that fails there means Banana is gone, and the end of the input
    // ends the add-on.
    let events: Events = Arc::new(|message| {
        let _ = send(&message);
    });
    let playback = Arc::new(Mutex::new(Playback::new(events)));

    // Two threads share the work. This one reads Banana's messages and does only quick things with them, so a pause,
    // a stop or a seek never waits. Connecting to Spotify goes to the other one, which then gives each search and each
    // page a thread of its own.
    let (jobs, incoming) = mpsc::channel();
    let helper = Arc::clone(&playback);
    let worker = thread::Builder::new()
        .name("work".into())
        .spawn(move || {
            if let Err(reason) = work(runtime, &helper, &incoming) {
                eprintln!("banana-spotify: {reason}");
                std::process::exit(1);
            }
        })
        .map_err(|error| format!("work thread: {error}"))?;

    let outcome = serve(&mut reader, &playback, &jobs);
    // Banana is leaving, or asked the add-on to. A sign-out still waiting in the queue must be done before the
    // process ends, or the stored credentials stay: the work thread skips everything else once the channel is closed.
    drop(jobs);
    if outcome.is_ok() {
        let _ = worker.join();
    }
    outcome
}

/// Reads Banana's messages until it ends the input or says `shutdown`.
fn serve(
    reader: &mut FrameReader<BufReader<io::StdinLock<'_>>>,
    playback: &Mutex<Playback>,
    jobs: &Sender<Work>,
) -> Result<(), String> {
    let hand_over = |job| {
        jobs.send(job)
            .map_err(|_| "the work thread ended".to_string())
    };

    loop {
        let Some(frame) = reader.next_frame().map_err(read_error)? else {
            return Ok(());
        };
        let message = decode_host(&frame).map_err(|_| "malformed host message".to_string())?;
        match message {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
            HostMessage::Account { id, action } => {
                if action == AccountAction::SignOut {
                    // At once: the work thread may be busy, and the sound must not outlast the sign-out.
                    shared(playback).stop_all();
                }
                hand_over(Work::Account { id, action })?;
            }
            HostMessage::Search { id, query } => hand_over(Work::Search { id, query })?,
            HostMessage::Resolve { id, url } => hand_over(Work::Resolve { id, url })?,
            HostMessage::Artist { id, target } if is_page_uri(&target, "artist") => {
                hand_over(Work::Page { id, uri: target })?;
            }
            HostMessage::Collection { id, target } if is_page_uri(&target, "album") => {
                hand_over(Work::Page { id, uri: target })?;
            }
            HostMessage::Collection { id, target } if is_page_uri(&target, "playlist") => {
                hand_over(Work::Playlist { id, uri: target })?;
            }
            // Only a playlist's songs come a page at a time: an artist's and an album's come with their page.
            HostMessage::ArtistTracks { id, target, cursor }
                if is_page_uri(&target, "playlist") =>
            {
                hand_over(Work::PlaylistTracks {
                    id,
                    uri: target,
                    cursor,
                })?;
            }
            HostMessage::Artist { id, .. }
            | HostMessage::Collection { id, .. }
            | HostMessage::ArtistTracks { id, .. } => {
                send(&error_reply(id, SpotifyFailure::unsupported()))?;
            }
            HostMessage::Library {
                id,
                list: LibraryList::Likes,
                cursor,
            } => hand_over(Work::Likes { id, cursor })?,
            HostMessage::Library {
                id,
                list: LibraryList::Playlists,
                cursor,
            } => hand_over(Work::Playlists { id, cursor })?,
            // The account's list of playlists holds the followed ones too. Followed artists are not read yet.
            HostMessage::Library { id, .. } => {
                send(&error_reply(id, SpotifyFailure::unsupported()))?;
            }
            HostMessage::Home {
                id,
                shelf: HomeShelf::Recent,
            } => hand_over(Work::Recent { id })?,
            HostMessage::Home {
                id,
                shelf: HomeShelf::Top,
            } => hand_over(Work::Top { id })?,
            // Spotify's trending songs and picks for everyone are not read.
            HostMessage::Home { id, .. } => {
                send(&error_reply(id, SpotifyFailure::unsupported()))?;
            }
            HostMessage::Play {
                id,
                track,
                position_ms,
            } => {
                let wanted = shared(playback).want(id, &track, position_ms);
                match wanted {
                    Ok(()) => hand_over(Work::Play { id })?,
                    Err(code) => send(&error_reply(id, failure(code)))?,
                }
            }
            HostMessage::Pause { id } => shared(playback).pause(id),
            HostMessage::Resume { id } => shared(playback).resume(id),
            HostMessage::Stop { id } => shared(playback).stop(id),
            HostMessage::Seek { id, position_ms } => shared(playback).seek(id, position_ms),
            HostMessage::Volume { percent, .. } => shared(playback).set_volume(percent),
        }
    }
}

/// A request that takes time to answer.
enum Work {
    Account {
        id: u32,
        action: AccountAction,
    },
    Search {
        id: u32,
        query: String,
    },
    Resolve {
        id: u32,
        url: String,
    },
    /// An artist or album page.
    Page {
        id: u32,
        uri: String,
    },
    /// Recently played for Banana's Home.
    Recent {
        id: u32,
    },
    /// Most played for Banana's Home.
    Top {
        id: u32,
    },
    /// A page of liked songs.
    Likes {
        id: u32,
        cursor: Option<String>,
    },
    /// A page of the account's playlists.
    Playlists {
        id: u32,
        cursor: Option<String>,
    },
    /// A playlist's page.
    Playlist {
        id: u32,
        uri: String,
    },
    /// A page of a playlist's songs.
    PlaylistTracks {
        id: u32,
        uri: String,
        cursor: Option<String>,
    },
    /// A play that [`Playback::want`] has noted, waiting for the session.
    Play {
        id: u32,
    },
}

/// The work thread: takes the requests in the order they came, except that a play goes ahead of searches and pages that
/// still wait, because a play has to start within Banana's answer limit. When the reading thread has ended, it answers only
/// what must still happen: a sign-out.
fn work(
    mut runtime: SpotifyRuntime,
    playback: &Mutex<Playback>,
    incoming: &Receiver<Work>,
) -> Result<(), String> {
    let mut queue = VecDeque::new();
    let mut closed = false;
    loop {
        if queue.is_empty() {
            match incoming.recv() {
                Ok(next) => queue.push_back(next),
                // The reading thread ended with the input.
                Err(_) => return Ok(()),
            }
        }
        loop {
            match incoming.try_recv() {
                Ok(next) => queue.push_back(next),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            keep_only_sign_outs(&mut queue);
        }
        let Some(next) = queue.remove(next_index(&queue)) else {
            continue;
        };
        let answer = match next {
            Work::Account { id, action } => Some(handle_account(&mut runtime, id, action)),
            Work::Search { id, query } => {
                let ready = validate_query(&query).and_then(|_| runtime.lookups());
                aside(id, ready, move |lookups| {
                    let tracks = lookups.search(&query)?;
                    Ok(AddonMessage::Results { id, tracks })
                })
            }
            Work::Resolve { id, url } => {
                let ready = parse_track_id(&url)
                    .ok_or_else(SpotifyFailure::unsupported)
                    .and_then(|_| runtime.lookups());
                aside(id, ready, move |lookups| {
                    let tracks = lookups.resolve(&url)?;
                    Ok(AddonMessage::Results { id, tracks })
                })
            }
            Work::Page { id, uri } => match runtime.kept_page(&uri) {
                Some(page) => Some(page_reply(id, page)),
                None => aside(id, runtime.lookups(), move |lookups| {
                    Ok(page_reply(id, lookups.page(&uri)?))
                }),
            },
            // Nobody to read the likes of: no sign-in is started for them.
            Work::Likes { id, .. } if !runtime.account_status().0 => {
                Some(error_reply(id, SpotifyFailure::signed_out()))
            }
            Work::Likes { id, cursor } => aside(id, runtime.lookups(), move |lookups| {
                let (tracks, next, incomplete) = lookups.likes(cursor.as_deref())?;
                Ok(AddonMessage::Library {
                    id,
                    tracks,
                    collections: Vec::new(),
                    next,
                    incomplete,
                })
            }),
            Work::Playlists { id, .. } if !runtime.account_status().0 => {
                Some(error_reply(id, SpotifyFailure::signed_out()))
            }
            Work::Playlists { id, cursor } => aside(id, runtime.lookups(), move |lookups| {
                let (collections, next, incomplete) = lookups.playlists(cursor.as_deref())?;
                Ok(AddonMessage::Library {
                    id,
                    tracks: Vec::new(),
                    collections,
                    next,
                    incomplete,
                })
            }),
            // Nobody's listening to read: as for Home's other account shelves, it simply fails.
            Work::Recent { id } | Work::Top { id } if !runtime.account_status().0 => {
                Some(error_reply(id, SpotifyFailure::failed()))
            }
            Work::Recent { id } => aside(id, runtime.lookups(), move |lookups| {
                let (tracks, rows) = lookups.recent()?;
                Ok(AddonMessage::Home { id, tracks, rows })
            }),
            Work::Top { id } => aside(id, runtime.lookups(), move |lookups| {
                Ok(AddonMessage::Home {
                    id,
                    tracks: lookups.top()?,
                    rows: Vec::new(),
                })
            }),
            Work::Playlist { id, uri } => aside(id, runtime.lookups(), move |lookups| {
                let (collection, tracks) = lookups.playlist(&uri)?;
                Ok(AddonMessage::Collection {
                    id,
                    collection,
                    tracks,
                })
            }),
            Work::PlaylistTracks { id, uri, cursor } => {
                aside(id, runtime.lookups(), move |lookups| {
                    let (tracks, next, incomplete) =
                        lookups.playlist_tracks(&uri, cursor.as_deref())?;
                    Ok(AddonMessage::ArtistTracks {
                        id,
                        tracks,
                        next,
                        incomplete,
                    })
                })
            }
            // A play that Banana has stopped or replaced since it was asked for is not worth a connection.
            Work::Play { id } if !shared(playback).is_wanted(id) => None,
            Work::Play { id } => match runtime.connected_session() {
                Ok(session) => {
                    let started = shared(playback).start(session, &runtime.handle(), id);
                    started.err().map(|code| error_reply(id, failure(code)))
                }
                Err(no_session) => {
                    // Not when Banana has stopped or replaced the play meanwhile: it asks for nothing more of it.
                    let wanted = shared(playback).give_up(id);
                    wanted.then(|| error_reply(id, no_session))
                }
            },
        };
        if let Some(answer) = answer
            && let Err(reason) = send(&answer)
        {
            // With Banana gone there is nobody to answer; the add-on still ends cleanly.
            return if closed { Ok(()) } else { Err(reason) };
        }
    }
}

/// Answers request `id` from a thread of its own, or gives back the answer when that cannot start. Banana never has more
/// than a few requests out, so neither are there more threads.
fn aside(
    id: u32,
    ready: Result<Lookups, SpotifyFailure>,
    ask: impl FnOnce(&Lookups) -> Result<AddonMessage, SpotifyFailure> + Send + 'static,
) -> Option<AddonMessage> {
    let lookups = match ready {
        Ok(lookups) => lookups,
        Err(failure) => return Some(error_reply(id, failure)),
    };
    thread::Builder::new()
        .name("lookup".into())
        .spawn(move || {
            let answer = ask(&lookups).unwrap_or_else(|failure| error_reply(id, failure));
            // A write that fails means Banana is gone, and the end of the input ends the add-on.
            let _ = send(&answer);
        })
        .err()
        .map(|_| error_reply(id, SpotifyFailure::failed()))
}

fn page_reply(id: u32, page: Page) -> AddonMessage {
    match page {
        Page::Artist {
            artist,
            tracks,
            releases,
        } => AddonMessage::Artist {
            id,
            artist,
            tracks,
            collections: releases,
        },
        Page::Album { album, tracks } => AddonMessage::Collection {
            id,
            collection: album,
            tracks,
        },
    }
}

/// Banana has gone: a sign-out is the one request that still matters, because it removes the stored credentials.
fn keep_only_sign_outs(queue: &mut VecDeque<Work>) {
    queue.retain(|job| {
        matches!(
            job,
            Work::Account {
                action: AccountAction::SignOut,
                ..
            }
        )
    });
}

/// The index of the request to answer next.
fn next_index(queue: &VecDeque<Work>) -> usize {
    let first_that_is_not_a_lookup = queue.iter().position(|job| {
        !matches!(
            job,
            Work::Search { .. }
                | Work::Resolve { .. }
                | Work::Page { .. }
                | Work::Likes { .. }
                | Work::Playlists { .. }
                | Work::Playlist { .. }
                | Work::PlaylistTracks { .. }
                | Work::Recent { .. }
                | Work::Top { .. }
        )
    });
    match first_that_is_not_a_lookup {
        Some(index) if matches!(queue[index], Work::Play { .. }) => index,
        _ => 0,
    }
}

fn shared(playback: &Mutex<Playback>) -> MutexGuard<'_, Playback> {
    playback.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failure(code: ErrorCode) -> SpotifyFailure {
    SpotifyFailure {
        code,
        retry_after_ms: None,
    }
}

fn handle_account(runtime: &mut SpotifyRuntime, id: u32, action: AccountAction) -> AddonMessage {
    let view = match action {
        AccountAction::Status => Ok(runtime.status()),
        AccountAction::SignIn => runtime.sign_in(),
        AccountAction::SignOut => runtime
            .sign_out()
            .map(|()| AccountView {
                signed_in: false,
                display: None,
                link: None,
            })
            .map_err(|_| SpotifyFailure::failed()),
    };
    match view {
        Ok(view) => {
            let needs = (!view.signed_in && view.link.is_none()).then_some(AccountNeed::Premium);
            let (auth_url, user_code) = match view.link {
                Some((url, code)) => (Some(url), code),
                None => (None, None),
            };
            AddonMessage::Account {
                id,
                signed_in: view.signed_in,
                display: view.display,
                needs,
                auth_url,
                user_code,
            }
        }
        Err(failure) => error_reply(id, failure),
    }
}

fn error_reply(id: u32, failure: SpotifyFailure) -> AddonMessage {
    AddonMessage::Error {
        id,
        code: failure.code,
        retry_after_ms: failure.retry_after_ms,
    }
}

fn read_error(error: FrameError) -> String {
    format!("input frame: {error}")
}

/// Writes one frame, without the fields this Banana does not read. The lock on standard output keeps frames from different
/// threads apart.
fn send(message: &AddonMessage) -> Result<(), String> {
    let message = message.clone().for_features(Features::from_env());
    let frame = encode_frame(&message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(&mut io::stdout().lock(), &frame).map_err(|error| format!("write frame: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(id: u32) -> Work {
        Work::Search {
            id,
            query: "x".into(),
        }
    }

    fn id_of(job: &Work) -> u32 {
        match job {
            Work::Account { id, .. }
            | Work::Search { id, .. }
            | Work::Resolve { id, .. }
            | Work::Page { id, .. }
            | Work::Likes { id, .. }
            | Work::Playlists { id, .. }
            | Work::Playlist { id, .. }
            | Work::PlaylistTracks { id, .. }
            | Work::Recent { id }
            | Work::Top { id }
            | Work::Play { id } => *id,
        }
    }

    #[test]
    fn a_play_goes_ahead_of_searches_that_wait() {
        let page = Work::Page {
            id: 2,
            uri: "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF".into(),
        };
        let queue = VecDeque::from([search(1), page, Work::Play { id: 3 }, search(4)]);
        assert_eq!(id_of(&queue[next_index(&queue)]), 3);
    }

    #[test]
    fn after_banana_has_gone_only_sign_outs_are_left() {
        let sign_out = |id| Work::Account {
            id,
            action: AccountAction::SignOut,
        };
        let status = Work::Account {
            id: 5,
            action: AccountAction::Status,
        };
        let mut queue = VecDeque::from([
            search(1),
            sign_out(2),
            Work::Play { id: 3 },
            status,
            sign_out(6),
        ]);
        keep_only_sign_outs(&mut queue);
        assert_eq!(queue.iter().map(id_of).collect::<Vec<_>>(), [2, 6]);
    }

    #[test]
    fn nothing_else_changes_places() {
        let account = Work::Account {
            id: 3,
            action: AccountAction::SignOut,
        };
        // Sign-out first: a play behind it must not start before it.
        let queue = VecDeque::from([search(1), account, Work::Play { id: 4 }]);
        assert_eq!(next_index(&queue), 0);
        let queue = VecDeque::from([search(1), search(2)]);
        assert_eq!(next_index(&queue), 0);
        assert_eq!(next_index(&VecDeque::new()), 0);
    }
}
