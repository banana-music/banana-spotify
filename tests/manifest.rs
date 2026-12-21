//! Manifest, README, and CI checks against Banana's add-on rules (`SPEC.md` section 2).

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const MANIFEST: &str = include_str!("../addon.json");
const README: &str = include_str!("../README.md");
const CARGO: &str = include_str!("../Cargo.toml");
const DISCLAIMER: &str = "Using this code to connect to Spotify is probably forbidden by them and can get your account limited or banned. Needs Spotify Premium. Use at your own risk.";

fn keys_of(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn manifest_matches_host_rules_and_honest_phase2_capabilities() {
    assert!(MANIFEST.len() <= 16 * 1024);
    let value: Value = serde_json::from_str(MANIFEST).expect("valid JSON");
    assert_eq!(
        keys_of(&value),
        BTreeSet::from([
            "schema",
            "id",
            "name",
            "version",
            "kind",
            "description",
            "disclaimer",
            "homepage",
            "provider"
        ])
    );
    assert_eq!(value["schema"], 1);
    assert_eq!(value["id"], "spotify-librespot");
    assert_eq!(value["name"], "Spotify (unofficial)");
    assert_eq!(value["version"], "0.1.0");
    assert_eq!(value["kind"], "provider");
    assert_eq!(value["disclaimer"], DISCLAIMER);
    assert_eq!(
        value["homepage"],
        "https://github.com/banana-music/banana-spotify"
    );

    let provider = &value["provider"];
    assert_eq!(
        keys_of(provider),
        BTreeSet::from(["source", "executable", "capabilities"])
    );
    assert_eq!(provider["source"], "spotify");
    let exe = provider["executable"].as_str().unwrap();
    assert_eq!(exe, "bin/banana-spotify.exe");
    assert!(
        Path::new(exe)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    );
    assert_eq!(
        provider["capabilities"],
        serde_json::json!(["search", "resolve", "account"])
    );
    assert!(CARGO.contains("version = \"0.1.0\""));
    assert!(CARGO.contains("name = \"banana-spotify\""));
}

#[test]
fn readme_leads_with_disclaimer_and_contains_no_dashes_or_connect_crates() {
    assert_eq!(README.lines().next().unwrap_or(""), DISCLAIMER);
    assert!(!README.contains('\u{2014}') && !README.contains('\u{2013}'));
    assert!(!CARGO.contains("librespot-connect"));
    assert!(!CARGO.contains("librespot-discovery"));
    let ci = include_str!("../.github/workflows/ci.yml");
    for needle in ["cargo fmt", "cargo clippy", "cargo test", "windows-latest"] {
        assert!(ci.contains(needle), "CI runs {needle}");
    }
    let release = include_str!("../.github/workflows/release.yml");
    for needle in [
        "v*",
        "windows-latest",
        "cargo test --locked",
        "cargo build --release --locked",
        "environment: release-sign",
        "banana-spotify.exe",
        "addon.json",
        "banana-addon.json",
        "banana-addon.json.sig",
        "BANANA_ADDON_SIGNING_KEY",
        "BANANA_ADDON_PUBLIC_KEY",
        "--require-public-key",
        "gh release create",
        "--draft",
    ] {
        assert!(
            release.contains(needle),
            "release workflow includes {needle}"
        );
    }
    assert!(
        !release.contains("@v4") && !release.contains("@stable"),
        "release workflow pins every action to a commit SHA"
    );
    for file in [
        "rust-toolchain.toml",
        "scripts/make-release.ps1",
        "tools/make-index.mjs",
        "tools/sign-index.mjs",
    ] {
        assert!(Path::new(file).is_file(), "release helper exists: {file}");
    }
}
