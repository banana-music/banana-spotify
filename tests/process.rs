//! Spawns the built `banana-spotify` executable and verifies the stdio handshake, account status,
//! sign-in and sign-out, search/resolve input checks and signed-out behavior against a throwaway
//! `BANANA_ADDON_DATA` directory, clean shutdown, EOF exit, and malformed frame refusal.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const HELLO_REPLY: &str = r#"{"type":"hello","protocol":1,"capabilities":["search","resolve","browse","browseTracks","account","play","library"],"name":"Spotify (unofficial)"}"#;

fn start(data_dir: &Path) -> Child {
    start_for(data_dir, "")
}

/// Starts the add-on for a Banana that names `features`.
fn start_for(data_dir: &Path, features: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_banana-spotify"))
        .env("BANANA_ADDON_DATA", data_dir)
        .env("BANANA_ADDON_FEATURES", features)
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

/// A Banana that marks its cover reads is told that the add-on reads the mark; an older one gets the `hello` it knows, and its
/// requests without the mark are taken as before.
#[test]
fn cover_reads_are_understood_from_a_new_and_an_old_banana() {
    let dir = std::env::temp_dir().join(format!("banana-spotify-cover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marked = HELLO_REPLY.replace("\"}", "\",\"coverOnly\":true}");
    let request = r#"{"type":"collection","id":1,"ref":"spotify:playlist:4aawyAB9vmqN3uQ7FjRGTy"}"#;
    let cover = request.replace("}", ",\"coverOnly\":true}");
    for (features, hello, requests) in [
        ("artists coverOnly", marked.as_str(), vec![request, &cover]),
        ("artists", HELLO_REPLY, vec![request]),
    ] {
        let mut child = start_for(&dir, features);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        send(
            &mut stdin,
            r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
        );
        assert_eq!(recv(&mut stdout), hello);
        for request in requests {
            send(&mut stdin, request);
            assert_eq!(
                recv(&mut stdout),
                r#"{"type":"error","id":1,"code":"signedOut"}"#
            );
        }
        send(&mut stdin, r#"{"type":"shutdown"}"#);
        assert!(child.wait().unwrap().success());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hello_account_search_resolve_and_shutdown_round_trip_cleanly() {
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

    // Signing in asks Spotify for a code, so it is not exercised offline. Playing without an account says so at once.
    send(&mut stdin, r#"{"type":"volume","id":2,"percent":50}"#);
    send(
        &mut stdin,
        r#"{"type":"play","id":2,"track":"spotify:track:4cOdK2wGLETKBW3PvgPWqT","positionMs":0}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":2,"code":"signedOut"}"#
    );
    // Controls for a play that never started say nothing.
    send(&mut stdin, r#"{"type":"pause","id":2}"#);
    send(&mut stdin, r#"{"type":"stop","id":2}"#);

    send(
        &mut stdin,
        r#"{"type":"account","id":3,"action":"signOut"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":3,"signedIn":false,"needs":"premium"}"#
    );

    // Invalid inputs return unsupported even when signed out.
    send(&mut stdin, r#"{"type":"search","id":4,"query":"   "}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":4,"code":"unsupported"}"#
    );

    send(
        &mut stdin,
        r#"{"type":"resolve","id":5,"url":"https://open.spotify.com/playlist/4cOdK2wGLETKBW3PvgPWqT"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":5,"code":"unsupported"}"#
    );

    // Valid requests when signed out say so, without panicking or hanging.
    send(&mut stdin, r#"{"type":"search","id":6,"query":"test"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":6,"code":"signedOut"}"#
    );

    send(
        &mut stdin,
        r#"{"type":"resolve","id":7,"url":"https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":7,"code":"signedOut"}"#
    );

    // Pages: only Spotify's own references are taken, and signed out there is nothing to ask with.
    for (id, kind, target, code) in [
        (8, "artist", "spotify:artist:short", "unsupported"),
        (
            9,
            "artist",
            "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
            "unsupported",
        ),
        (
            10,
            "collection",
            "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF",
            "unsupported",
        ),
        (
            11,
            "artist",
            "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF",
            "signedOut",
        ),
        (
            12,
            "collection",
            "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
            "signedOut",
        ),
    ] {
        send(
            &mut stdin,
            &format!(r#"{{"type":"{kind}","id":{id},"ref":"{target}"}}"#),
        );
        assert_eq!(
            recv(&mut stdout),
            format!(r#"{{"type":"error","id":{id},"code":"{code}"}}"#)
        );
    }

    // Liked songs: signed out there is nobody to read them of, and the other lists are not read at all.
    for (id, request, code) in [
        (13, r#""list":"likes""#, "signedOut"),
        (
            14,
            r#""list":"likes","cursor":"0.30./context-resolve/v1/x""#,
            "signedOut",
        ),
        (15, r#""list":"playlists""#, "signedOut"),
        (16, r#""list":"following""#, "unsupported"),
    ] {
        send(
            &mut stdin,
            &format!(r#"{{"type":"library","id":{id},{request}}}"#),
        );
        assert_eq!(
            recv(&mut stdout),
            format!(r#"{{"type":"error","id":{id},"code":"{code}"}}"#)
        );
    }

    // Only a playlist's songs come a page at a time.
    send(
        &mut stdin,
        r#"{"type":"artistTracks","id":17,"ref":"spotify:album:4aawyAB9vmqN3uQ7FjRGTy"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"error","id":17,"code":"unsupported"}"#
    );

    send(&mut stdin, r#"{"type":"shutdown"}"#);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(rest(&mut stdout).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A sign-out that Banana sent just before it quit must still remove the stored credentials.
#[test]
fn a_sign_out_queued_behind_other_requests_finishes_before_the_add_on_ends() {
    for ending in ["shutdown", "eof"] {
        let dir = std::env::temp_dir().join(format!(
            "banana-spotify-signout-{ending}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let credentials = dir.join("credentials");
        std::fs::create_dir_all(&credentials).unwrap();
        let file = credentials.join("credentials.json");
        std::fs::write(&file, "{}").unwrap();

        let mut child = start(&dir);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        send(
            &mut stdin,
            r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
        );
        assert_eq!(recv(&mut stdout), HELLO_REPLY);
        for id in 1..=20 {
            send(
                &mut stdin,
                &format!(r#"{{"type":"account","id":{id},"action":"status"}}"#),
            );
        }
        send(
            &mut stdin,
            r#"{"type":"account","id":21,"action":"signOut"}"#,
        );
        if ending == "shutdown" {
            send(&mut stdin, r#"{"type":"shutdown"}"#);
        }
        drop(stdin);
        assert!(child.wait().unwrap().success(), "{ending}");
        assert!(!file.exists(), "credentials left behind after {ending}");

        let _ = std::fs::remove_dir_all(&dir);
    }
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

/// A stored sign-in, with no trip to Spotify. An older Banana is shown the username. One that names `coverOnly` is shown
/// nothing until the profile is read, which is after Connect. Playlist owners for both are covered beside `SpotifyClient`.
#[test]
fn a_stored_sign_in_shows_the_username_unless_profiles_are_read() {
    use banana_spotify::spotify::AddonPaths;
    use librespot_core::authentication::Credentials;

    let username = "listener";
    let marked = HELLO_REPLY.replace("\"}", "\",\"coverOnly\":true}");
    for (features, hello, status) in [
        (
            "",
            HELLO_REPLY,
            r#"{"type":"account","id":1,"signedIn":true,"display":"listener"}"#,
        ),
        (
            "coverOnly",
            marked.as_str(),
            r#"{"type":"account","id":1,"signedIn":true}"#,
        ),
    ] {
        let dir = std::env::temp_dir().join(format!(
            "banana-spotify-stored-{}-{}",
            features.len(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = AddonPaths::new(dir.clone()).unwrap();
        paths
            .librespot_cache()
            .unwrap()
            .save_credentials(&Credentials::with_password(username, "made-up"));

        let mut child = start_for(&dir, features);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        send(
            &mut stdin,
            r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
        );
        assert_eq!(recv(&mut stdout), hello);
        send(&mut stdin, r#"{"type":"account","id":1,"action":"status"}"#);
        assert_eq!(recv(&mut stdout), status, "{features}");
        send(&mut stdin, r#"{"type":"shutdown"}"#);
        assert!(child.wait().unwrap().success());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A clean Windows has no Visual C++ runtime, and a program that needs it does not start there. `RUSTFLAGS` in the
/// environment replaces `.cargo/config.toml`, so the finished program is what counts.
#[cfg(windows)]
#[test]
fn the_program_needs_no_visual_c_runtime() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_banana-spotify")).unwrap();
    let needs = |name: &[u8]| {
        program
            .windows(name.len())
            .any(|bytes| bytes.eq_ignore_ascii_case(name))
    };
    assert!(needs(b"kernel32.dll"), "the names can be found");
    assert!(!needs(b"vcruntime140"));
    assert!(!needs(b"msvcp140"));
}

/// A Banana that names `quality` is told that the add-on takes it, and sends it without an answer. An older one gets the
/// `hello` it knows.
#[test]
fn the_quality_is_taken_without_an_answer() {
    let dir = std::env::temp_dir().join(format!("banana-spotify-quality-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = start_for(&dir, "quality");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send(
        &mut stdin,
        r#"{"type":"hello","protocol":1,"banana":"0.1.0"}"#,
    );
    assert_eq!(
        recv(&mut stdout),
        HELLO_REPLY.replace("\"}", "\",\"quality\":true}")
    );
    send(&mut stdin, r#"{"type":"quality","kbps":320}"#);
    send(&mut stdin, r#"{"type":"account","id":4,"action":"status"}"#);
    assert_eq!(
        recv(&mut stdout),
        r#"{"type":"account","id":4,"signedIn":false,"needs":"premium"}"#
    );
    send(&mut stdin, r#"{"type":"shutdown"}"#);
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same for a Mac: a library from anywhere but macOS, such as Homebrew, is missing on most of them.
#[cfg(target_os = "macos")]
#[test]
fn the_program_needs_only_the_libraries_of_macos() {
    let listed = Command::new("/usr/bin/otool")
        .arg("-L")
        .arg(env!("CARGO_BIN_EXE_banana-spotify"))
        .output()
        .expect("otool, from Apple's command line tools");
    let listed = String::from_utf8(listed.stdout).unwrap();
    // The first line names the program itself.
    let libraries: Vec<&str> = listed.lines().skip(1).map(str::trim).collect();
    assert!(
        libraries
            .iter()
            .any(|library| library.starts_with("/usr/lib/libSystem.")),
        "the names can be found"
    );
    for library in libraries {
        assert!(
            library.starts_with("/usr/lib/") || library.starts_with("/System/Library/"),
            "{library}"
        );
    }
}

/// The TLS of macOS asks the service that keeps the user's passwords, which Banana's sandbox does not let the add-on reach. With
/// it no HTTPS request works there, and outside of the sandbox nothing shows that.
#[cfg(target_os = "macos")]
#[test]
fn the_program_does_not_use_the_tls_of_macos() {
    let listed = Command::new("/usr/bin/nm")
        .arg("-u")
        .arg(env!("CARGO_BIN_EXE_banana-spotify"))
        .output()
        .expect("nm, from Apple's command line tools");
    let listed = String::from_utf8(listed.stdout).unwrap();
    let needs = |name: &str| listed.lines().any(|line| line.trim() == name);
    assert!(needs("_connect"), "the names can be found");
    // The second part judges certificates with the ones that macOS trusts, which asks that service too.
    for part in ["_SSL", "_SecTrust"] {
        let names: Vec<&str> = listed
            .lines()
            .map(str::trim)
            .filter(|name| name.starts_with(part))
            .collect();
        assert!(names.is_empty(), "{names:?}");
    }
}
