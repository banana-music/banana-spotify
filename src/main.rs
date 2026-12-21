//! `banana-spotify`: stdio add-on for Banana.
//!
//! Speaks the length-prefixed JSON protocol from `docs/addons.md` on stdin and stdout.
//! Only protocol frames go to stdout; diagnostic lines go to stderr, which the host discards.

use banana_spotify::playback::{Events, Playback};
use banana_spotify::protocol::{
    AccountAction, AccountNeed, AddonMessage, CAPABILITIES, FrameError, FrameReader, HostMessage,
    MAX_TO_ADDON, PROTOCOL, decode_host, encode_frame, write_frame,
};
use banana_spotify::spotify::{AccountView, SpotifyFailure, SpotifyRuntime};
use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::Arc;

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

    let mut runtime = SpotifyRuntime::from_env()?;
    // Player events arrive on another thread. A write that fails there means Banana is gone, and the end of the input
    // ends the add-on.
    let events: Events = Arc::new(|message| {
        let _ = send(&message);
    });
    let mut playback = Playback::new(events);
    loop {
        let Some(frame) = reader.next_frame().map_err(read_error)? else {
            return Ok(());
        };
        let message = decode_host(&frame).map_err(|_| "malformed host message".to_string())?;
        let answer = match message {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
            HostMessage::Account { id, action } => {
                if action == AccountAction::SignOut {
                    playback.stop_all();
                }
                Some(handle_account(&mut runtime, id, action))
            }
            HostMessage::Search { id, query } => Some(match runtime.search(&query) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => error_reply(id, failure),
            }),
            HostMessage::Resolve { id, url } => Some(match runtime.resolve(&url) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => error_reply(id, failure),
            }),
            HostMessage::Play {
                id,
                track,
                position_ms,
            } => {
                let started = runtime.connected_session().and_then(|session| {
                    playback
                        .play(session, &runtime.handle(), id, &track, position_ms)
                        .map_err(|code| SpotifyFailure {
                            code,
                            retry_after_ms: None,
                        })
                });
                started.err().map(|failure| error_reply(id, failure))
            }
            HostMessage::Pause { id } => {
                playback.pause(id);
                None
            }
            HostMessage::Resume { id } => {
                playback.resume(id);
                None
            }
            HostMessage::Stop { id } => {
                playback.stop(id);
                None
            }
            HostMessage::Seek { id, position_ms } => {
                playback.seek(id, position_ms);
                None
            }
            HostMessage::Volume { percent, .. } => {
                playback.set_volume(percent);
                None
            }
        };
        if let Some(answer) = answer {
            send(&answer)?;
        }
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

/// Writes one frame. The lock on standard output keeps frames from the two threads apart.
fn send(message: &AddonMessage) -> Result<(), String> {
    let frame = encode_frame(message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(&mut io::stdout().lock(), &frame).map_err(|error| format!("write frame: {error}"))
}
