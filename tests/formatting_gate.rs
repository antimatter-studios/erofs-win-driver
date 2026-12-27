//! CI checks that every Rust target is rustfmt-clean (#105).
//!
//! `cargo fmt --check` on `main` exited 1 with dozens of diffs and no workflow
//! ran it, so unformatted code could land while CI was green. These checks
//! read the workflow as text and run `cargo fmt --check` over the real tree:
//! they fail on formatting drift, and on a missing or narrowed gate.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The lines of the job `name` in a workflow.
fn job<'a>(workflow: &'a str, name: &str) -> Vec<&'a str> {
    let key = format!("  {name}:");
    workflow
        .lines()
        .skip_while(|line| line.trim_end() != key)
        .skip(1)
        .take_while(|line| line.trim().is_empty() || line.starts_with("   "))
        .map(str::trim)
        .collect()
}

/// Whether the job's Rust setup installs the rustfmt component alongside
/// clippy, which must not be dropped.
fn installs_rustfmt(job: &[&str]) -> bool {
    job.iter().any(|line| {
        let Some(list) = line.strip_prefix("components:") else {
            return false;
        };
        let components: Vec<&str> = list.split(',').map(str::trim).collect();
        components.contains(&"rustfmt") && components.contains(&"clippy")
    })
}

/// Whether a line is the exact formatting check: the whole package and every
/// target. Target selection (`--lib`, `--tests`, `--test`, ...) and `--all`
/// (which also checks the path-dependency sibling outside this repository)
/// are refused.
fn is_cargo_fmt_check(line: &str) -> bool {
    let command = line.trim().trim_start_matches("- ").trim();
    command == "run: cargo fmt --check" || command == "cargo fmt --check"
}

/// Whether `ci-ok` still needs `portable`, so formatting drift gates a merge.
fn ci_ok_needs_portable(workflow: &str) -> bool {
    job(workflow, "ci-ok").iter().any(|line| {
        line.strip_prefix("needs:").is_some_and(|needs| {
            needs
                .trim()
                .trim_matches(['[', ']'])
                .split(',')
                .any(|name| name.trim() == "portable")
        })
    })
}

#[test]
fn a_command_is_told_from_a_narrowed_format_check() {
    for ok in [
        "run: cargo fmt --check",
        "- run: cargo fmt --check",
        "cargo fmt --check",
    ] {
        assert!(is_cargo_fmt_check(ok), "refused: {ok}");
    }
    for bad in [
        "run: cargo fmt --all -- --check",
        "run: cargo fmt --all --check",
        "run: cargo fmt --check --lib",
        "run: cargo fmt --check --tests",
        "run: cargo fmt --check --test overlay_integration",
        "run: cargo fmt",
        "run: cargo clippy --all-targets -- -D warnings",
    ] {
        assert!(!is_cargo_fmt_check(bad), "accepted: {bad}");
    }
}

#[test]
fn the_portable_job_runs_cargo_fmt_check_for_every_target() {
    let ci = read(".github/workflows/ci.yml");
    let portable = job(&ci, "portable");
    assert!(!portable.is_empty(), "ci.yml has no portable job");
    assert!(
        installs_rustfmt(&portable),
        "ci.yml's portable job does not install rustfmt alongside clippy: {portable:#?}"
    );
    assert!(
        portable.iter().any(|line| is_cargo_fmt_check(line)),
        "ci.yml's portable job has no `run: cargo fmt --check` over the whole package: {portable:#?}"
    );
    assert!(
        ci_ok_needs_portable(&ci),
        "ci.yml's ci-ok no longer needs portable, so formatting drift would not gate a merge"
    );
}

#[test]
fn the_tree_is_rustfmt_clean() {
    for rel in ["build.rs", "src/lib.rs", "src/main.rs"] {
        assert!(root().join(rel).is_file(), "{rel} is missing");
    }
    let tests = fs::read_dir(root().join("tests"))
        .expect("read tests/")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        .count();
    assert!(tests > 0, "tests/ has no Rust target files");
    let out = Command::new("cargo")
        .current_dir(root())
        .args(["fmt", "--check"])
        .output()
        .expect("run cargo fmt --check; the rustfmt component must be installed");
    assert!(
        out.status.success(),
        "cargo fmt --check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
