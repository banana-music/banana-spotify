//! Manifest, README, and CI checks against Banana's add-on rules (`SPEC.md` section 2).

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const MANIFEST: &str = include_str!("../addon.json");
const README: &str = include_str!("../README.md");
const CARGO: &str = include_str!("../Cargo.toml");
const DISCLAIMER: &str =
    "Unofficial. Needs Spotify Premium. Your account could be limited or banned.";

fn keys_of(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn manifest_matches_host_rules_and_declared_capabilities() {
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
    assert_eq!(value["version"], "0.2.1");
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
        serde_json::json!([
            "search",
            "resolve",
            "browse",
            "browseTracks",
            "account",
            "play",
            "library"
        ])
    );
    assert!(CARGO.contains("version = \"0.2.1\""));
    assert!(CARGO.contains("name = \"banana-spotify\""));
}

fn assert_all_uses_pinned_to_sha(workflow: &str, name: &str) {
    let mut found = 0;
    for line in workflow.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("- uses:")
            .or_else(|| trimmed.strip_prefix("uses:"));
        let Some(rest) = rest else { continue };
        let target = rest.split('#').next().unwrap_or("").trim();
        let Some((_, sha)) = target.rsplit_once('@') else {
            panic!("{name}: uses line missing @<40-hex-sha>: {target}");
        };
        assert!(
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{name}: action ref is not a 40-char lowercase hex SHA: {target}"
        );
        found += 1;
    }
    assert!(found > 0, "{name}: expected at least one uses: line");
}

#[test]
fn readme_leads_with_disclaimer_and_contains_no_dashes_or_connect_crates() {
    assert_eq!(README.lines().next().unwrap_or(""), DISCLAIMER);
    assert!(!README.contains('\u{2014}') && !README.contains('\u{2013}'));
    assert!(!CARGO.contains("librespot-connect"));
    assert!(!CARGO.contains("librespot-discovery"));
    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    assert_all_uses_pinned_to_sha(ci, "ci.yml");
    assert_all_uses_pinned_to_sha(release, "release.yml");
    for needle in [
        "cargo fmt",
        "cargo clippy",
        "cargo test",
        "node --test tools/release-tools.test.mjs",
        "windows-latest",
        "macos-15",
        "bash scripts/build-macos.sh",
        "persist-credentials: false",
    ] {
        assert!(ci.contains(needle), "CI runs {needle}");
    }
    for needle in [
        "v*",
        "windows-latest",
        "cargo test --locked",
        "cargo build --release --locked",
        "environment: release-sign",
        "persist-credentials: false",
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
    let (builds, signing) = release.split_once("\n  release:").expect("a release job");
    assert!(
        !builds.contains("secrets."),
        "the jobs that build get no secret"
    );
    assert!(
        signing.contains("needs: [build, build-macos]"),
        "neither system is released without the other"
    );
    for list in ["banana-addon.json", "banana-addon-macos.json"] {
        let sign = format!(
            "run: node tools/sign-index.mjs dist/{list} dist/{list}.sig --require-public-key"
        );
        assert!(
            signing.lines().any(|line| line.trim() == sign),
            "{list} is signed and checked"
        );
    }
    let upload = release
        .lines()
        .find(|line| line.trim_start().starts_with("gh release create "))
        .expect("the step that makes the draft");
    for asset in [
        "dist/bin/banana-spotify.exe",
        "dist/addon.json",
        "dist/banana-addon.json",
        "dist/banana-addon.json.sig",
        "dist/bin/banana-spotify-macos",
        "dist/addon-macos.json",
        "dist/banana-addon-macos.json",
        "dist/banana-addon-macos.json.sig",
        "THIRD-PARTY-LICENSES.txt",
    ] {
        assert!(
            upload.split(' ').any(|word| word == asset),
            "the release has {asset}"
        );
    }
    for (name, workflow) in [("ci.yml", ci), ("release.yml", release)] {
        for step in [
            "--filter-platform x86_64-pc-windows-msvc > target/windows.json",
            "--filter-platform aarch64-apple-darwin > target/macos.json",
            "licenses.mjs target/windows.json target/macos.json THIRD-PARTY-LICENSES.txt --check",
        ] {
            assert!(
                workflow.contains(step),
                "{name} checks the licences of both programs: {step}"
            );
        }
    }
    for file in [
        "rust-toolchain.toml",
        "scripts/make-release.ps1",
        "scripts/build-macos.sh",
        "tools/make-index.mjs",
        "tools/sign-index.mjs",
        "tools/release-tools.test.mjs",
    ] {
        assert!(Path::new(file).is_file(), "release helper exists: {file}");
    }
}
