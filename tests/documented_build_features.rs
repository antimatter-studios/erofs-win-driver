//! A driver built from the documentation is the driver a release ships (#35).
//!
//! The installer registers `ErofsWatcher`, which runs `erofs service`.
//! Without the `service` feature that subcommand is winfsp-fs-skeleton's
//! stub: it prints a diagnostic and exits successfully, so an installer
//! built with fewer features than a release has a service that does
//! nothing and reports no failure. These checks read the files as text and
//! hold every documented Windows build to the features `release.yml` builds
//! with; CI's Windows job compiles that same set.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// Everything that tells a person, or the harness, how to build the driver
/// for Windows, with the number of such commands it must hold at least: a
/// document the scan finds nothing in has not been checked.
const DOCUMENTS: [(&str, usize); 6] = [
    ("README.md", 3),
    ("installer/README.md", 1),
    ("fs-windows-test-harness.toml", 1),
    (".github/PULL_REQUEST_TEMPLATE.md", 1),
    // The development build the matrix mounts with, in CI.
    (".github/workflows/matrix.yml", 1),
    // The error a build without `overlay-sidecar` gives names the rebuild.
    ("src/mount.rs", 1),
];

/// Features a documented build may add to the release's.
const OPTIONAL: [&str; 1] = ["overlay-sidecar"];

fn read(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The features of a `cargo build` command, or `None` when the line has no
/// such command or the command names no features (the CLI-only build).
fn build_features(line: &str) -> Option<BTreeSet<String>> {
    let command = &line[line.find("cargo build")?..];
    let command = command.split(['`', '"', '#']).next()?;
    let (_, rest) = command.split_once("--features")?;
    let list = rest
        .trim_start_matches([' ', '='])
        .split_whitespace()
        .next()?;
    Some(list.split(',').map(str::to_string).collect())
}

/// Every `cargo build` with features in a file: its line number, and them.
fn builds(rel: &str) -> Vec<(usize, BTreeSet<String>)> {
    read(rel)
        .lines()
        .enumerate()
        .filter_map(|(i, line)| Some((i + 1, build_features(line)?)))
        .collect()
}

/// The features the release builds its installers' `erofs.exe` with.
fn release_features() -> BTreeSet<String> {
    let mut sets = builds(".github/workflows/release.yml")
        .into_iter()
        .map(|(_, features)| features);
    let first = sets
        .next()
        .expect("release.yml has no `cargo build --features` command");
    assert!(
        sets.all(|other| other == first),
        "release.yml's `cargo build` commands name different features"
    );
    first
}

#[test]
fn the_release_builds_the_real_service() {
    let release = release_features();
    for feature in ["mount", "service"] {
        assert!(
            release.contains(feature),
            "release.yml builds without `{feature}`: {release:?}"
        );
    }
    assert!(
        read("Cargo.toml").contains("service = [\"winfsp-fs-skeleton/service\"]"),
        "the `service` feature does not turn on winfsp-fs-skeleton's real SCM service"
    );
}

#[test]
fn ci_compiles_the_release_features_for_windows() {
    let release = release_features().into_iter().collect::<Vec<_>>().join(",");
    let command = format!(
        "run: cargo check --locked --features {release} --target x86_64-pc-windows-gnullvm"
    );
    assert!(
        read(".github/workflows/ci.yml")
            .lines()
            .any(|l| l.trim() == command),
        "ci.yml's Windows job does not run `{command}`"
    );
}

#[test]
fn every_documented_windows_build_has_the_release_features() {
    let release = release_features();
    let mut wrong = Vec::new();
    for (rel, at_least) in DOCUMENTS {
        let found = builds(rel);
        if found.len() < at_least {
            wrong.push(format!(
                "{rel}: {} build commands with features, expected at least {at_least}",
                found.len()
            ));
        }
        for (line, features) in found {
            let missing: Vec<_> = release.difference(&features).collect();
            let extra: Vec<_> = features
                .difference(&release)
                .filter(|f| !OPTIONAL.contains(&f.as_str()))
                .collect();
            if !missing.is_empty() || !extra.is_empty() {
                wrong.push(format!(
                    "{rel}:{line}: missing {missing:?}, not in the release {extra:?}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "documented builds differ from release.yml's {release:?}:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn the_full_sidecar_build_is_documented() {
    let command = "cargo build --release --features mount,service,overlay-sidecar";
    assert!(
        read("README.md").lines().any(|l| l.trim() == command),
        "README.md does not document `{command}`"
    );
}
