//! LLVM-MinGW, LLVM and the bundled WinFsp are the newest releases (#60).
//!
//! The Windows toolchain and the WinFsp MSI the installer bundles were fixed
//! at old versions, so a new release went unnoticed. They are resolved when
//! a job runs, verified against what their publisher publishes, and named in
//! the log. These checks read the workflows, the installer and the fetch
//! scripts as text; they need no network and no Windows.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &str) -> String {
    fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn exists(path: &str) -> bool {
    root().join(path).exists()
}

/// Dotted or dated versions and SHA-256s written into a line, comments aside.
fn fixed_versions(text: &str) -> Vec<String> {
    let is_version = |word: &str| {
        let numbers = word
            .split('.')
            .take_while(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .count();
        let dated = numbers == 1 && word.len() == 8 && word.starts_with("20");
        numbers >= 2 || dated
    };
    let is_sha256 = |word: &str| {
        (word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            || (word.len() == 71
                && word.starts_with("sha256:")
                && word[7..].bytes().all(|b| b.is_ascii_hexdigit()))
    };
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter(|line| {
            line.split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .map(|word| word.trim_matches('.'))
                .any(|word| is_version(word) || is_sha256(word))
        })
        .map(|line| line.trim().to_string())
        .collect()
}

#[test]
fn a_fixed_version_is_recognised() {
    for fixed in [
        "mingw_version=20260421",
        "llvm_version=18.1.8",
        "$WinFspVersion = '2.1.25156'",
        "$WinFspMsiName = 'winfsp-2.1.25156.msi'",
        "version: '18.1'",
        "digest: sha256:073a70e00f77423e34bed98b86e600def93393ba5822204fac57a29324db9f7a",
    ] {
        assert_eq!(fixed_versions(fixed).len(), 1, "{fixed}");
    }
    for free in [
        "# LLVM 18.1.8 in a comment",
        "uses: actions/cache@v4",
        "version=\"$1\"",
    ] {
        assert_eq!(fixed_versions(free), Vec::<String>::new(), "{free}");
    }
}

#[test]
fn the_fetch_scripts_exist() {
    for script in [
        "scripts/newest-release.sh",
        "scripts/newest-key.sh",
        "scripts/fetch-newest.sh",
        "scripts/fetch-llvm.sh",
        "scripts/fetch-winfsp-msi.sh",
    ] {
        assert!(
            exists(script),
            "{script} is missing, so a release cannot be resolved when the job runs"
        );
    }
}

#[test]
fn no_tool_version_is_written_down() {
    let mut fixed = Vec::new();
    for path in [
        "scripts/newest-release.sh",
        "scripts/newest-key.sh",
        "scripts/fetch-newest.sh",
        "scripts/fetch-llvm.sh",
        "scripts/fetch-winfsp-msi.sh",
    ] {
        if !exists(path) {
            continue;
        }
        fixed.extend(
            fixed_versions(&read(path))
                .into_iter()
                .map(|line| format!("{path}: {line}")),
        );
    }
    for line in read("installer/build.ps1").lines() {
        if line.trim_start().starts_with("$WinFsp") {
            fixed.extend(
                fixed_versions(line)
                    .into_iter()
                    .map(|found| format!("installer/build.ps1: {found}")),
            );
        }
    }
    for name in ["ci", "matrix", "release"] {
        let path = format!(".github/workflows/{name}.yml");
        let workflow = read(&path);
        for step in workflow.split("- name:") {
            if step.contains("LLVM") || step.contains("llvm") || step.contains("WinFsp MSI") {
                fixed.extend(
                    fixed_versions(step)
                        .into_iter()
                        .map(|line| format!("{path}: {line}")),
                );
            }
        }
        assert!(
            !workflow.contains("KyleMayes/install-llvm-action"),
            "{path} still downloads LLVM through install-llvm-action, which takes a version pin"
        );
    }
    assert!(
        fixed.is_empty(),
        "these are fixed rather than resolved when the job runs:\n{}",
        fixed.join("\n")
    );
}

#[test]
fn the_workflows_use_the_fetch_scripts() {
    for name in ["ci", "matrix", "release"] {
        let path = format!(".github/workflows/{name}.yml");
        let workflow = read(&path);
        assert!(
            workflow.contains("fetch-llvm.sh"),
            "{path} does not fetch the newest LLVM-MinGW and LLVM through scripts/fetch-llvm.sh"
        );
    }
    let release = read(".github/workflows/release.yml");
    assert!(
        release.contains("fetch-winfsp-msi.sh"),
        "release.yml does not fetch the newest WinFsp MSI through scripts/fetch-winfsp-msi.sh"
    );
}

#[test]
fn the_installer_checks_the_winfsp_it_bundles() {
    let build = read("installer/build.ps1");
    for needed in [
        "Get-FileHash -Algorithm SHA256",
        "Get-AuthenticodeSignature",
        "Navimatics",
        "winfsp.record",
    ] {
        assert!(
            build.contains(needed),
            "installer/build.ps1 has no {needed}"
        );
    }
}
