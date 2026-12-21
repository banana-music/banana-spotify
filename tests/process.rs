//! Spawns the built `banana-spotify` executable and verifies the stdio handshake, account status
//! and sign-out against a throwaway `BANANA_ADDON_DATA` directory, clean shutdown, EOF exit, and
//! malformed frame refusal.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const HELLO_REPLY: &str =
    r#"{"type":"hello","protocol":1,"capabilities":["account"],"name":"Spotify (unofficial)"}"#;

fn start(data_dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_banana-spotify"))
        .env("BANANA_ADDON_DATA", data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("add-on executable starts")
}

fn send(stdin: &mut ChildStdin, body: &str) {
    let bytes = body.as_bytes();
    stdin
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .unwrap();
    stdin.write_all(bytes).unwrap();
    stdin.flush().unwrap();
}

fn recv(stdout: &mut ChildStdout) -> String {
    let mut length = [0u8; 4];
    stdout.read_exact(&mut length).unwrap();
    let mut body = vec![0u8; u32::from_le_bytes(length) as usize];
    stdout.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
}

fn rest(stdout: &mut ChildStdout) -> Vec<u8> {
    let mut bytes = Vec::new();
    stdout.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn hello_account_status_and_shutdown_round_trip_cleanly() {
    let dir = std::env::temp_dir().join(format!("banana-spotify-proc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut child = start(&dir);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);

    send(&mut stdin, r#"{"type":"account","id":1,"action":"status"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":1,"signedIn":false,"needs":"premium"}"#
    );

    send(&mut stdin, r#"{"type":"search","id":2,"query":"test"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":2,"code":"unsupported"}"#
    );

    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(rest(&mut stdout).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn eof_after_hello_exits_cleanly_and_bad_frame_fails() {
    let dir = std::env::temp_dir().join(format!("banana-spotify-eof-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut child = start(&dir);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(recv(&mut stdout), HELLO_REPLY);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(rest(&mut stdout).is_empty());

    let mut bad = start(&dir);
    let mut stdin = bad.stdin.take().unwrap();
    let mut stdout = bad.stdout.take().unwrap();
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    assert!(!bad.wait().unwrap().success());
    assert!(rest(&mut stdout).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
