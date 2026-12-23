//! CI runs the library's unit tests on Windows.
//!
//! A unit test under `#[cfg(windows)]` is not compiled on Linux or macOS, so
//! the Windows job is the only place it can run. That job ran one integration
//! test file, and the Windows-only unit tests ran nowhere while CI was green
//! (#96). These checks read the workflow as text; they need no Windows.

use std::fs;
use std::path::PathBuf;

/// The lines of the job `name`: those after its key, up to the next line
/// indented no deeper than the key.
fn job(workflow: &str, name: &str) -> Vec<String> {
    let key = format!("  {name}:");
    workflow
        .lines()
        .skip_while(|line| line.trim_end() != key)
        .skip(1)
        .take_while(|line| line.trim().is_empty() || line.starts_with("   "))
        .map(str::to_string)
        .collect()
}

/// Whether `line` runs every unit test of the library for Windows, with
/// `overlay-sidecar` on. An argument this does not know is refused: it may
/// select other tests, or filter these.
fn runs_the_unit_tests(line: &str) -> bool {
    let line = line.trim().trim_start_matches("- ");
    let command = line.strip_prefix("run:").unwrap_or(line).trim();
    let Some(args) = command.strip_prefix("cargo test ") else {
        return false;
    };
    let (mut lib, mut sidecar, mut windows) = (false, false, false);
    let mut args = args.split_whitespace();
    while let Some(arg) = args.next() {
        match arg {
            "--locked" | "--no-default-features" => {}
            "--lib" => lib = true,
            "--features" => {
                sidecar |= args
                    .next()
                    .is_some_and(|list| list.split(',').any(|f| f == "overlay-sidecar"));
            }
            "--target" => windows = args.next() == Some("x86_64-pc-windows-gnullvm"),
            _ => return false,
        }
    }
    lib && sidecar && windows
}

#[test]
fn a_run_of_the_unit_tests_is_told_from_other_runs() {
    const TARGET: &str = "--target x86_64-pc-windows-gnullvm";
    for line in [
        format!("run: cargo test --locked --features overlay-sidecar {TARGET} --lib"),
        format!("cargo test --lib --features mount,overlay-sidecar {TARGET}"),
    ] {
        assert!(runs_the_unit_tests(&line), "refused: {line}");
    }
    for line in [
        format!("# cargo test --lib --features overlay-sidecar {TARGET}"),
        format!("run: cargo test --features overlay-sidecar {TARGET} --test one_file"),
        format!("run: cargo test --features overlay-sidecar {TARGET} --lib one_name"),
        format!("run: cargo test --features overlay-sidecar {TARGET} --lib --no-run"),
        format!("run: cargo test {TARGET} --lib"),
        "run: cargo test --features overlay-sidecar --lib".to_string(),
    ] {
        assert!(!runs_the_unit_tests(&line), "accepted: {line}");
    }
}

#[test]
fn the_windows_job_runs_the_librarys_unit_tests() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/ci.yml");
    let ci = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let windows = job(&ci, "windows");
    assert!(
        windows
            .iter()
            .any(|l| l.trim() == "runs-on: windows-latest"),
        "ci.yml has no `windows` job on windows-latest"
    );
    let tests: Vec<&str> = windows
        .iter()
        .map(|l| l.trim())
        .filter(|l| l.contains("cargo test"))
        .collect();
    assert!(
        tests.iter().any(|l| runs_the_unit_tests(l)),
        "the Windows job never runs the library's unit tests with overlay-sidecar, \
         so a unit test under #[cfg(windows)] runs nowhere; it runs only: {tests:#?}"
    );
}
