//! `banana-spotify`: stdio add-on for Banana.
//!
//! Speaks the length-prefixed JSON protocol from `docs/addons.md` on stdin and stdout.
//! Only protocol frames go to stdout; diagnostic lines go to stderr, which the host discards.

use banana_spotify::protocol::{
    AccountAction, AccountNeed, AddonMessage, CAPABILITIES, ErrorCode, FrameError, FrameReader,
    HostMessage, MAX_TO_ADDON, PROTOCOL, decode_host, encode_frame, write_frame,
};
use banana_spotify::spotify::{SpotifyFailure, SpotifyRuntime};
use std::io::{self, BufReader, BufWriter, Write};
use std::process::ExitCode;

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
    let stdout = io::stdout();
    let mut reader = FrameReader::new(BufReader::new(stdin.lock()), MAX_TO_ADDON);
    let mut writer = BufWriter::new(stdout.lock());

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
    send(&mut writer, &hello)?;

    let mut runtime = SpotifyRuntime::from_env()?;
    loop {
        let Some(frame) = reader.next_frame().map_err(read_error)? else {
            return Ok(());
        };
        let message = decode_host(&frame).map_err(|_| "malformed host message".to_string())?;
        let answer = match message {
            HostMessage::Shutdown => return Ok(()),
            HostMessage::Hello { .. } => return Err("duplicate hello".into()),
            HostMessage::Account { id, action } => handle_account(&mut runtime, id, action),
            HostMessage::Search { id, query } => match runtime.search(&query) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => error_reply(id, failure),
            },
            HostMessage::Resolve { id, url } => match runtime.resolve(&url) {
                Ok(tracks) => AddonMessage::Results { id, tracks },
                Err(failure) => error_reply(id, failure),
            },
        };
        send(&mut writer, &answer)?;
    }
}

fn handle_account(runtime: &mut SpotifyRuntime, id: u32, action: AccountAction) -> AddonMessage {
    match action {
        AccountAction::Status => {
            let (signed_in, display) = runtime.account_status();
            AddonMessage::Account {
                id,
                signed_in,
                display,
                needs: (!signed_in).then_some(AccountNeed::Premium),
            }
        }
        AccountAction::SignOut => match runtime.sign_out() {
            Ok(()) => AddonMessage::Account {
                id,
                signed_in: false,
                display: None,
                needs: Some(AccountNeed::Premium),
            },
            Err(_) => AddonMessage::Error {
                id,
                code: ErrorCode::Failed,
                retry_after_ms: None,
            },
        },
        AccountAction::SignIn => match runtime.sign_in() {
            Ok(display) => AddonMessage::Account {
                id,
                signed_in: true,
                display,
                needs: None,
            },
            Err(failure) => error_reply(id, failure),
        },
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

fn send(writer: &mut impl Write, message: &AddonMessage) -> Result<(), String> {
    let frame = encode_frame(message).map_err(|error| format!("encode frame: {error}"))?;
    write_frame(writer, &frame).map_err(|error| format!("write frame: {error}"))
}
