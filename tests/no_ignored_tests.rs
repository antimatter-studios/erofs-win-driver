//! No test in this crate is ignored, and the mount's own test has a job that
//! runs it.
//!
//! `full_winfsp_mount_smoke` was `#[ignore]`d and no workflow passed
//! `--ignored`, so it ran nowhere while CI was green (#98). It is compiled
//! only on Windows with the `mount` feature, so these checks read the sources
//! and the workflow as text: they fail on any host.

use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every `.rs` file under `dir`.
fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// `line` without its string literals and its `//` comment.
fn code(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            _ if quoted => {}
            '/' if chars.peek() == Some(&'/') => break,
            _ => out.push(c),
        }
    }
    out
}

/// The line numbers of the attributes in `source` that ignore a test, also
/// through `cfg_attr` and over several lines.
fn ignoring_attributes(source: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut lines = source.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        if !line.trim_start().starts_with("#[") {
            continue;
        }
        let mut attribute = code(line);
        while attribute.matches('[').count() > attribute.matches(']').count() {
            let Some((_, next)) = lines.next() else { break };
            attribute.push(' ');
            attribute.push_str(&code(next));
        }
        if attribute
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == "ignore")
        {
            found.push(index + 1);
        }
    }
    found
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

/// Whether `line` runs every unit test of the library for Windows with the
/// `mount` feature. An argument this does not know is refused: it may filter
/// the tests.
fn runs_the_mount_tests(line: &str) -> bool {
    let command = line.strip_prefix("run:").unwrap_or(line).trim();
    let Some(args) = command.strip_prefix("cargo test ") else {
        return false;
    };
    let (mut lib, mut mount, mut windows) = (false, false, false);
    let mut args = args.split_whitespace();
    while let Some(arg) = args.next() {
        match arg {
            "--locked" | "--no-default-features" => {}
            "--lib" => lib = true,
            "--features" => {
                mount |= args
                    .next()
                    .is_some_and(|list| list.split(',').any(|f| f == "mount"));
            }
            "--target" => windows = args.next() == Some("x86_64-pc-windows-gnullvm"),
            _ => return false,
        }
    }
    lib && mount && windows
}

#[test]
fn an_ignoring_attribute_is_told_from_other_text() {
    for source in [
        "#[ignore]",
        "    #[ignore = \"needs WinFsp\"]",
        "#[test] #[ignore]",
        "#[cfg_attr(windows, ignore)]",
        "#[cfg_attr(\n    not(windows),\n    ignore = \"why\"\n)]",
    ] {
        assert_eq!(ignoring_attributes(source), [1], "missed: {source}");
    }
    for source in [
        "// #[ignore]",
        "#[test] // never ignore this",
        "#[doc = \"ignore\"]",
        "#[cfg(feature = \"ignore\")]",
        "#[allow(ignored_name)]",
        "let ignore = 1;",
    ] {
        assert!(ignoring_attributes(source).is_empty(), "refused: {source}");
    }
}

#[test]
fn a_run_of_the_mount_tests_is_told_from_other_runs() {
    const TARGET: &str = "--target x86_64-pc-windows-gnullvm";
    for line in [
        format!("run: cargo test --locked --features mount {TARGET} --lib"),
        format!("cargo test --lib --features mount,overlay-sidecar {TARGET}"),
    ] {
        assert!(runs_the_mount_tests(&line), "refused: {line}");
    }
    for line in [
        format!("# cargo test --features mount {TARGET} --lib"),
        format!("run: cargo check --features mount {TARGET} --lib"),
        format!("run: cargo test --features overlay-sidecar {TARGET} --lib"),
        format!("run: cargo test --features mount {TARGET} --lib one_name"),
        format!("run: cargo test --features mount {TARGET} --lib --no-run"),
        format!("run: cargo test --features mount {TARGET}"),
        "run: cargo test --features mount --lib".to_string(),
    ] {
        assert!(!runs_the_mount_tests(&line), "accepted: {line}");
    }
}

#[test]
fn no_test_is_ignored() {
    let mut files = Vec::new();
    for dir in ["src", "tests"] {
        rust_files(&root().join(dir), &mut files);
    }
    assert!(
        files.contains(&root().join("src/mount.rs")),
        "src/mount.rs was not among the files read: {files:?}"
    );
    let mut ignored = Vec::new();
    for file in &files {
        for line in ignoring_attributes(&read(file)) {
            ignored.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        ignored.is_empty(),
        "an ignored test runs nowhere and reads like a passing one; \
         make it run, or remove it and name what covers it: {ignored:#?}"
    );
}

#[test]
fn the_windows_job_runs_the_mount_tests() {
    let ci = read(&root().join(".github/workflows/ci.yml"));
    let windows = job(&ci, "windows");
    assert!(
        windows.contains(&"runs-on: windows-latest"),
        "ci.yml has no `windows` job on windows-latest"
    );
    let tests: Vec<&&str> = windows
        .iter()
        .filter(|l| l.contains("cargo test"))
        .collect();
    assert!(
        tests.iter().any(|l| runs_the_mount_tests(l)),
        "the Windows job never runs the library's unit tests with the mount \
         feature, so full_winfsp_mount_smoke runs nowhere; it runs only: {tests:#?}"
    );
}
