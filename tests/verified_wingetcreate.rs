//! The winget submission runs only a verified wingetcreate (#59).
//!
//! wingetcreate is run holding a token that can push to the winget-pkgs fork,
//! and the newest one is taken at each release, so no checksum can be pinned
//! here. What is held is that the file is checked against the SHA-256 its
//! publisher's release lists for it before it runs. These checks run the
//! submission with a stand-in `curl` that serves a stand-in wingetcreate; they
//! need bash and jq, but no network, no token and no Windows.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SUBMIT: &str = "scripts/submit-winget.sh";
const TOKEN: &str = "stand-in-token";
const NEWEST: &str = "v9.8.7.6";

/// The stand-in wingetcreate records that it ran, and with what.
const PUBLISHED: &str = "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$RAN\"\n";
/// The same program, but not the published bytes.
const TAMPERED: &str = "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$RAN\"\n# tampered\n";

/// Defines `curl` for the script under test, read through `BASH_ENV`. It
/// logs its arguments and answers the release API with `release.json`, the
/// package's directory in winget-pkgs with the status `$PACKAGE`, and any
/// other address with `served`. The first `$FAILURES` attempts at each address
/// lose the connection, which the real one tries again by itself only when
/// told to with `--retry N --retry-all-errors`. Like the real one, it fails on
/// an HTTP error only when told to with `-f`.
const CURL: &str = r#"curl() {
    local out= url= retries=0 all=0 fail=0 write= code=200 body tries
    printf '%s\n' "$*" >> "$SANDBOX/curl.log"
    while [ $# -gt 0 ]; do
        case "$1" in
            -o | --output) out="$2"; shift ;;
            -w | --write-out) write="$2"; shift ;;
            -H | --header | --retry-delay) shift ;;
            --retry) retries="$2"; shift ;;
            --retry-all-errors) all=1 ;;
            --fail) fail=1 ;;
            https://*) url="$1" ;;
            --*) ;;
            -*f*) fail=1 ;;
        esac
        shift
    done
    [ "$all" = 1 ] || retries=0
    case "$url" in
        https://api.github.com/repos/microsoft/winget-create/releases/latest)
            body="$SANDBOX/release.json" ;;
        https://api.github.com/repos/microsoft/winget-pkgs/contents/manifests/a/AntimatterStudios/erofs-win-driver)
            body="$SANDBOX/package"; code="$PACKAGE" ;;
        *) body="$SANDBOX/served" ;;
    esac
    tries="$SANDBOX/tries-${body##*/}"
    while :; do
        printf x >> "$tries"
        [ "$(wc -c < "$tries")" -le "$FAILURES" ] || break
        if [ "$retries" -eq 0 ]; then
            echo "curl: (56) Recv failure: Connection reset by peer" >&2
            return 56
        fi
        retries=$((retries - 1))
    done
    if [ "$fail" = 1 ] && [ "$code" -ge 400 ]; then
        echo "curl: (22) The requested URL returned error: $code" >&2
        [ -z "$write" ] || printf '%s' "${write//'%{http_code}'/$code}"
        return 22
    fi
    if [ -n "$out" ]; then cat "$body" > "$out"; else cat "$body"; fi
    [ -z "$write" ] || printf '%s' "${write//'%{http_code}'/$code}"
}
sleep() { :; }
"#;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

struct Submission {
    dir: PathBuf,
    out: Output,
}

impl Submission {
    /// The arguments wingetcreate ran with, or `None` when it never ran.
    fn ran(&self) -> Option<Vec<String>> {
        let args = fs::read_to_string(self.dir.join("ran")).ok()?;
        Some(args.lines().map(str::to_string).collect())
    }

    fn said(&self) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&self.out.stdout),
            String::from_utf8_lossy(&self.out.stderr)
        )
    }

    fn curls(&self) -> String {
        fs::read_to_string(self.dir.join("curl.log")).unwrap_or_default()
    }

    /// It failed, saying `why`, and wingetcreate never saw the token.
    fn assert_refused(&self, why: &str) {
        assert_eq!(self.ran(), None, "wingetcreate ran: {}", self.said());
        assert!(!self.out.status.success(), "{}", self.said());
        assert!(self.said().contains(why), "not {why:?}: {}", self.said());
    }
}

/// The SHA-256 of `PUBLISHED`, from the platform's own tool.
fn published_digest(dir: &Path) -> String {
    let file = dir.join("published");
    fs::write(&file, PUBLISHED).expect("write the published bytes");
    let out = Command::new("openssl")
        .args(["dgst", "-sha256", "-r"])
        .arg(&file)
        .output()
        .expect("run openssl");
    assert!(out.status.success(), "{out:?}");
    let digest: String = String::from_utf8_lossy(&out.stdout)
        .chars()
        .take(64)
        .collect();
    assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{digest}");
    digest
}

/// The release API's answer, with `digest` as wingetcreate.exe's JSON value.
/// The other assets come first, with digests of their own.
fn release(digest: &str) -> String {
    let base = format!("https://github.com/microsoft/winget-create/releases/download/{NEWEST}");
    let other = format!("\"sha256:{}\"", "0".repeat(64));
    format!(
        r#"{{"tag_name":"{NEWEST}","assets":[
{{"name":"bundle.msixbundle","digest":{other},"browser_download_url":"{base}/bundle.msixbundle"}},
{{"name":"wingetcreate.exe.txt","digest":{other},"browser_download_url":"{base}/wingetcreate.exe.txt"}},
{{"name":"wingetcreate.exe","digest":{digest},"browser_download_url":"{base}/wingetcreate.exe"}}]}}"#
    )
}

/// Submits v1.2.3 from a sandbox of this test's own. `digest` is the listed
/// one, `None` for the true digest of `PUBLISHED`.
fn submit(
    name: &str,
    digest: Option<&str>,
    served: &str,
    failures: u32,
    token: &str,
) -> Submission {
    submit_package(name, digest, served, failures, token, 200)
}

/// The same, with winget-pkgs answering `package` for the package's directory.
fn submit_package(
    name: &str,
    digest: Option<&str>,
    served: &str,
    failures: u32,
    token: &str,
    package: u32,
) -> Submission {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("wingetcreate-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create the sandbox");
    let listed = match digest {
        Some(json) => json.to_string(),
        None => format!("\"sha256:{}\"", published_digest(&dir)),
    };
    fs::write(dir.join("release.json"), release(&listed)).expect("write release.json");
    fs::write(dir.join("served"), served).expect("write the served file");
    fs::write(dir.join("package"), "[]").expect("write the package listing");
    fs::write(dir.join("curl.sh"), CURL).expect("write the stand-in curl");
    let out = Command::new("bash")
        .arg(root().join(SUBMIT))
        .arg("v1.2.3")
        .current_dir(&dir)
        .env("BASH_ENV", dir.join("curl.sh"))
        .env("SANDBOX", &dir)
        .env("RAN", dir.join("ran"))
        .env("FAILURES", failures.to_string())
        .env("PACKAGE", package.to_string())
        .env("GITHUB_REPOSITORY", "o/r")
        .env("WINGET_TOKEN", token)
        .env_remove("GITHUB_API_TOKEN")
        .output()
        .expect("run bash");
    Submission { dir, out }
}

#[test]
fn the_published_wingetcreate_submits_the_version() {
    let s = submit("published", None, PUBLISHED, 0, TOKEN);
    assert!(s.out.status.success(), "{}", s.said());
    let base = "https://github.com/o/r/releases/download/v1.2.3/erofs-win-driver-1.2.3";
    let want = [
        "update".to_string(),
        "AntimatterStudios.erofs-win-driver".to_string(),
        "--version".to_string(),
        "1.2.3".to_string(),
        "--urls".to_string(),
        format!("{base}-x64-Setup.exe|x64"),
        format!("{base}-arm64-Setup.exe|arm64"),
        "--submit".to_string(),
        "--token".to_string(),
        TOKEN.to_string(),
    ];
    assert_eq!(s.ran().as_deref(), Some(&want[..]), "{}", s.said());
    assert!(
        s.said().contains(NEWEST),
        "its version is logged: {}",
        s.said()
    );
    assert!(!s.said().contains(TOKEN), "the token is printed");
    assert!(!s.curls().contains(TOKEN), "a download is sent the token");
}

#[test]
fn a_wingetcreate_that_is_not_the_published_one_never_runs() {
    submit("tampered", None, TAMPERED, 0, TOKEN).assert_refused("does not match");
}

#[test]
fn a_wingetcreate_with_no_published_digest_never_runs() {
    for (name, digest) in [
        ("null-digest", "null"),
        ("empty-digest", "\"\""),
        ("other-digest", "\"md5:d41d8cd98f00b204e9800998ecf8427e\""),
    ] {
        submit(name, Some(digest), PUBLISHED, 0, TOKEN).assert_refused("no SHA-256");
    }
}

#[test]
fn a_transient_download_failure_is_retried() {
    let s = submit("transient", None, PUBLISHED, 3, TOKEN);
    assert!(s.out.status.success(), "{}", s.said());
    assert!(s.ran().is_some(), "{}", s.said());
}

#[test]
fn an_outage_fails_the_submission() {
    submit("outage", None, PUBLISHED, 1000, TOKEN).assert_refused("cannot be");
}

#[test]
fn without_a_token_nothing_is_downloaded() {
    let s = submit("no-token", None, PUBLISHED, 0, "");
    assert!(s.out.status.success(), "{}", s.said());
    assert!(s.said().contains("::notice::"), "{}", s.said());
    assert_eq!(s.ran(), None);
    assert_eq!(s.curls(), "");
}

/// The first version of a package is submitted by hand.
#[test]
fn a_package_winget_does_not_hold_yet_is_not_submitted() {
    let s = submit_package("absent", None, PUBLISHED, 0, TOKEN, 404);
    assert!(s.out.status.success(), "{}", s.said());
    assert!(s.said().contains("::notice::"), "{}", s.said());
    assert_eq!(s.ran(), None);
}

/// Only 404 says the package is absent. Any other error is not an answer, and
/// a submission dropped because of one must not look like a success.
#[test]
fn an_error_looking_for_the_package_is_not_its_absence() {
    for status in [403, 503] {
        let name = format!("package-{status}");
        submit_package(&name, None, PUBLISHED, 0, TOKEN, status).assert_refused("cannot be");
    }
}

/// The lines of a workflow that fetch or run wingetcreate themselves,
/// comments and messages aside.
fn ways_around(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            line.contains("wingetcreate.exe")
                || line.contains("aka.ms/wingetcreate")
                || line.contains("winget-create/releases")
        })
        .map(str::to_string)
        .collect()
}

#[test]
fn the_release_submits_only_through_the_script() {
    assert_eq!(
        ways_around(
            "# wingetcreate.exe\nInvoke-WebRequest https://aka.ms/wingetcreate/latest\n\
             .\\wingetcreate.exe update"
        )
        .len(),
        2
    );
    let dir = root().join(".github/workflows");
    let mut around = Vec::new();
    for entry in fs::read_dir(&dir).expect("read the workflows") {
        let path = entry.expect("a workflow").path();
        let text = fs::read_to_string(&path).expect("read a workflow");
        around.extend(
            ways_around(&text)
                .iter()
                .map(|w| format!("{}: {w}", path.display())),
        );
    }
    assert!(
        around.is_empty(),
        "these run wingetcreate unverified; use {SUBMIT}:\n{}",
        around.join("\n")
    );
    let release = fs::read_to_string(dir.join("release.yml")).expect("read release.yml");
    assert!(
        release
            .lines()
            .any(|l| !l.trim().starts_with('#') && l.contains(&format!("bash {SUBMIT}"))),
        "release.yml does not run {SUBMIT}"
    );
    let winget = release.split("\n  winget:\n").nth(1).expect("a winget job");
    let checkout = winget.find("- uses: actions/checkout@");
    assert!(
        checkout.is_some() && checkout < winget.find(&format!("bash {SUBMIT}")),
        "the winget job runs {SUBMIT} without checking the repository out first"
    );
}
