//! CI's release downloads survive GitHub's release storage being down (#48).
//!
//! Every release asset is served by one host, which has answered HTTP 504 for
//! longer than any retry spans. So a file that passed its pinned SHA-256 is
//! kept in `actions/cache`, and used once it passes that checksum again. chore
//! comes from rust-fs-core's install-chore action, which keeps its own
//! verified copy and is tested there; what is held here is that nothing goes
//! around it. These checks run the download scripts with a stand-in `curl`
//! and release API, and read the workflows as text; they need bash and jq,
//! but no network and no Windows.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DOWNLOAD: &str = "scripts/kept-download.sh";
const FETCH_LLVM: &str = "scripts/fetch-llvm.sh";
const FETCH_WINFSP: &str = "scripts/fetch-winfsp-msi.sh";
/// Names the newest ext4-win-driver installer, which the installed matrix puts
/// beside this driver, and the digest GitHub publishes for it.
const SIBLING: &str = "scripts/sibling-setup.sh";
/// Each script a workflow runs, and the directory `actions/cache` must carry.
const FETCHES: [(&str, &str); 3] = [
    (FETCH_LLVM, "tmp/kept-downloads"),
    (FETCH_WINFSP, "installer/redist"),
    (DOWNLOAD, "sibling"),
];
const LLVM_ACTION: &str = "KyleMayes/install-llvm-action";
const CHORE_ACTION: &str = "antimatter-studios/rust-fs-core/.github/actions/install-chore@latest";

const URL: &str = "https://github.com/o/r/releases/download/v1/tool.zip";
const PUBLISHED: &str = "the published bytes\n";
const SHA256: &str = "0b61bacf1b9e06b3c5239fc37519c10ba314e426c59a3f441ebd875cecd44baf";
const TAMPERED: &str = "the tampered bytes!\n";

/// Defines `curl` and `gh` for the script under test, read through `BASH_ENV`.
/// `curl` answers 504, or writes `$SERVED` to the `-o` file. `gh api` puts
/// `releases.json` through the caller's own filter, and `gh` does nothing else.
const STAND_INS: &str = r#"gh() {
    if [ "$1" != api ] || [ "$3" != --jq ]; then
        echo "stand-in gh: $*" >&2
        return 2
    fi
    jq -r "$4" releases.json
}
curl() {
    local out=
    while [ $# -gt 0 ]; do
        if [ "$1" = -o ]; then out="$2"; shift; fi
        shift
    done
    if [ -z "${SERVED:-}" ]; then
        echo "curl: (22) The requested URL returned error: 504" >&2
        return 22
    fi
    printf '%s' "$SERVED" > "$out"
}
"#;

/// For running a fetch script to its end without the real archives: a file's
/// "checksum" is its own text, and unpacking leaves the one file looked for.
const UNPACK: &str = r#"sha256sum() { cat; }
cygpath() { printf '%s\n' "$2"; }
7z() {
    local arg
    for arg in "$@"; do
        case "$arg" in -o*) mkdir -p "${arg#-o}/bin" && : > "${arg#-o}/bin/libclang.dll" ;; esac
    done
}
"#;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// An empty directory of this test's own. `KEPT_SANDBOX` keeps the run inside
/// `no_test_here_reaches_the_real_release_api` out of this one's directories.
fn sandbox(name: &str) -> PathBuf {
    let run = std::env::var("KEPT_SANDBOX").unwrap_or_default();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("kept-{run}{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create the sandbox");
    fs::write(dir.join("env.sh"), STAND_INS).expect("write the stand-ins");
    fs::write(dir.join("releases.json"), releases()).expect("write the releases");
    dir
}

/// One release holding every file the fetch scripts look for, each published
/// with `SHA256`.
fn releases() -> String {
    let assets = [
        "llvm-mingw-20990102-ucrt-x86_64.zip",
        "llvm-mingw-20990102-ucrt-aarch64.zip",
        "clang+llvm-99.1.7-x86_64-pc-windows-msvc.tar.zst",
        "clang+llvm-99.1.7-aarch64-pc-windows-msvc.tar.zst",
        "winfsp-99.10.1.msi",
    ]
    .map(|name| {
        format!(
            r#"{{"name":"{name}","digest":"sha256:{SHA256}","browser_download_url":"https://github.com/o/r/releases/download/v1/{name}"}}"#
        )
    })
    .join(",");
    format!(r#"[{{"draft":false,"prerelease":false,"assets":[{assets}]}}]"#)
}

/// Runs a script in `dir`; `served` is what the host sends, `None` a 504.
fn run(dir: &Path, script: &str, args: &[&str], served: Option<&str>) -> Output {
    Command::new("bash")
        .arg(root().join(script))
        .args(args)
        .current_dir(dir)
        .env("BASH_ENV", dir.join("env.sh"))
        .env("SERVED", served.unwrap_or(""))
        .env("RUNNER_TEMP", dir.join("runner"))
        .env("GITHUB_PATH", dir.join("path"))
        .output()
        .expect("run bash")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn download(dir: &Path, served: Option<&str>) -> Output {
    run(dir, DOWNLOAD, &[URL, SHA256, "kept"], served)
}

fn kept(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join("kept/tool.zip")).ok()
}

#[test]
fn a_verified_copy_is_used_when_the_host_answers_504() {
    let dir = sandbox("outage");
    let first = download(&dir, Some(PUBLISHED));
    assert!(first.status.success(), "a healthy download: {first:?}");
    assert_eq!(kept(&dir).as_deref(), Some(PUBLISHED));
    let outage = download(&dir, None);
    assert!(outage.status.success(), "the copy is kept: {outage:?}");
    assert_eq!(kept(&dir).as_deref(), Some(PUBLISHED));
}

#[test]
fn a_tampered_download_is_refused_and_not_kept() {
    let dir = sandbox("tampered-download");
    let out = download(&dir, Some(TAMPERED));
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stderr(&out).contains("does not match"),
        "it must fail on the checksum: {out:?}"
    );
    assert_eq!(kept(&dir), None);
}

#[test]
fn a_tampered_kept_copy_is_refused() {
    let dir = sandbox("tampered-copy");
    let tamper = || {
        fs::create_dir_all(dir.join("kept")).expect("create kept/");
        fs::write(dir.join("kept/tool.zip"), TAMPERED).expect("tamper");
    };
    tamper();
    let outage = download(&dir, None);
    assert!(!outage.status.success(), "{outage:?}");
    assert!(
        stderr(&outage).contains("does not match"),
        "it must refuse the copy by its checksum: {outage:?}"
    );
    assert_eq!(kept(&dir), None, "a refused copy is not left to be used");
    tamper();
    let healthy = download(&dir, Some(PUBLISHED));
    assert!(healthy.status.success(), "{healthy:?}");
    assert_eq!(kept(&dir).as_deref(), Some(PUBLISHED));
}

#[test]
fn an_outage_with_no_copy_still_fails() {
    let dir = sandbox("no-copy");
    let out = download(&dir, None);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("no copy is kept"), "{out:?}");
}

/// Each file a fetch script refused, as (name, the checksum it wanted).
fn refused(said: &str) -> Vec<(String, String)> {
    said.lines()
        .filter_map(|line| {
            let (before, want) = line.split_once(" does not match its checksum ")?;
            let name = before.rsplit(' ').next()?;
            Some((name.to_string(), want.trim().to_string()))
        })
        .collect()
}

#[test]
fn every_toolchain_file_is_checked_and_survives_an_outage() {
    for (script, args, keep, names) in [
        (
            FETCH_LLVM,
            &["x86_64"][..],
            FETCHES[0].1,
            &["llvm-mingw-", "LLVM-"][..],
        ),
        (
            FETCH_LLVM,
            &["aarch64"][..],
            FETCHES[0].1,
            &["llvm-mingw-", "LLVM-"][..],
        ),
        (FETCH_WINFSP, &[][..], FETCHES[1].1, &["winfsp-"][..]),
    ] {
        let label = args.first().unwrap_or(&"winfsp");
        let dir = sandbox(label);
        let out = run(&dir, script, args, Some(TAMPERED));
        assert!(!out.status.success(), "{label}: {out:?}");
        let files = refused(&stderr(&out));
        assert_eq!(files.len(), names.len(), "{label}: {}", stderr(&out));
        for ((file, want), name) in files.iter().zip(names) {
            assert!(file.starts_with(name), "{label}: {file} is not {name}");
            assert_eq!(want.len(), 64, "{label}: {file} is held to no SHA-256");
        }

        // The same files, kept, with the host down.
        fs::write(dir.join("env.sh"), format!("{STAND_INS}{UNPACK}")).expect("write the stand-ins");
        for (file, want) in &files {
            fs::create_dir_all(dir.join(keep)).expect("create the kept directory");
            fs::write(dir.join(keep).join(file), want).expect("keep a copy");
        }
        let outage = run(&dir, script, args, None);
        assert!(outage.status.success(), "{label}: {outage:?}");
    }
}

/// Runs `sibling-setup.sh` with a `gh` that answers `asset` for the one asset
/// asked for.
fn sibling(name: &str, asset: &str) -> Output {
    let dir = sandbox(name);
    let gh = r#"gh() {
    case "$2" in
        list) echo v9.9.9 ;;
        view) printf '%s\n' "$ASSET" ;;
        *) echo "unexpected: gh $*" >&2; return 1 ;;
    esac
}
"#;
    fs::write(dir.join("env.sh"), format!("ASSET='{asset}'\n{gh}")).expect("write the gh");
    run(&dir, SIBLING, &[], None)
}

#[test]
fn the_sibling_installer_is_held_to_its_published_digest() {
    let out = sibling("sibling", &format!("{URL} sha256:{SHA256}"));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("url={URL}\nsha256={SHA256}\n")
    );
    for (name, asset) in [
        ("sibling-no-digest", format!("{URL} null")),
        ("sibling-no-asset", String::new()),
    ] {
        let out = sibling(name, &asset);
        assert!(!out.status.success(), "{name}: {out:?}");
        assert!(
            stderr(&out).contains("no x64 installer with a SHA-256"),
            "{name}: {out:?}"
        );
    }
}

/// Every workflow and composite action, comments dropped, as (path, text).
fn workflow_files() -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut dirs = vec![root().join(".github")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
                let text = fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                let code: Vec<&str> = text
                    .lines()
                    .filter(|line| !line.trim_start().starts_with('#'))
                    .collect();
                files.push((path.display().to_string(), code.join("\n")));
            }
        }
    }
    files
}

/// A workflow cut at each job, since no job sees what another installed.
fn jobs(text: &str) -> Vec<String> {
    let mut jobs = vec![String::new()];
    for line in text.lines() {
        let key = line.strip_prefix("  ").unwrap_or("");
        if key.ends_with(':') && !key.starts_with([' ', '-']) {
            jobs.push(String::new());
        }
        let job = jobs.last_mut().expect("there is always one");
        job.push_str(line);
        job.push('\n');
    }
    jobs
}

/// What a job does to get a toolchain past the kept copies.
fn ways_around(job: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in job.lines() {
        // This repository's own release is what release.yml publishes.
        let own = line.contains("${{ github.repository }}");
        if (line.contains("/releases/download/") && !own) || line.contains("gh release download") {
            found.push(line.trim().to_string());
        }
    }
    let mut kept = Vec::new();
    for step in job.split("- name:") {
        // The LLVM action downloads with no checksum and no fallback unless
        // it is told the files are already there.
        if step.contains(LLVM_ACTION) && !step.lines().any(|l| l.trim() == "cached: 'true'") {
            found.push(format!("{LLVM_ACTION} downloads LLVM itself"));
        }
        for (script, keep) in FETCHES {
            if step.contains("uses: actions/cache@") && step.contains(&format!("path: {keep}\n")) {
                kept.push(script);
            } else if step.contains(&format!("bash {script}")) && !kept.contains(&script) {
                found.push(format!("runs {script} with no cache of {keep}"));
            }
        }
    }
    // build.ps1 downloads the MSI itself, with no retry, when it is not there.
    let builds = job.find("installer\\build.ps1");
    if builds.is_some_and(|at| !job[..at].contains(&format!("bash {FETCH_WINFSP}"))) {
        found.push(format!(
            "runs installer\\build.ps1 without {FETCH_WINFSP} first"
        ));
    }
    found
}

#[test]
fn a_way_around_the_kept_copies_is_recognised() {
    let raw = "$url = \"https://github.com/mstorsjo/llvm-mingw/releases/download/1/a.zip\"";
    let own = "$base = \"https://github.com/${{ github.repository }}/releases/download/v1\"";
    let gh = "gh release download $tag --repo $repo --dir sibling";
    let action = format!("- name: x\n  uses: {LLVM_ACTION}@v2\n  with:\n    version: '18.1'");
    let cached = format!("{action}\n    cached: 'true'");
    let fetch = format!("- name: y\n  run: bash {FETCH_WINFSP}\n");
    let cache = "- name: z\n  uses: actions/cache@v4\n  with:\n    path: installer/redist\n";
    let build = "- name: w\n  run: installer\\build.ps1\n";
    for (job, expected) in [
        (raw.to_string(), 1),
        (own.to_string(), 0),
        (gh.to_string(), 1),
        (action, 1),
        (cached, 0),
        (fetch.clone(), 1),
        (format!("{cache}{fetch}{build}"), 0),
        (format!("{fetch}{cache}"), 1),
        (build.to_string(), 1),
    ] {
        assert_eq!(ways_around(&job).len(), expected, "{job}");
    }
}

#[test]
fn no_job_goes_around_the_kept_copies() {
    let files = workflow_files();
    let mut around = Vec::new();
    for (path, text) in &files {
        for job in jobs(text) {
            around.extend(ways_around(&job).iter().map(|w| format!("{path}: {w}")));
        }
    }
    assert!(
        around.is_empty(),
        "these fail the job when the release host is down:\n{}",
        around.join("\n")
    );
    for (script, _) in FETCHES {
        assert!(
            files.iter().any(|(_, t)| t.contains(script)),
            "no workflow runs {script}"
        );
    }
}

/// The key of every `actions/cache` step that keeps a release download.
fn kept_keys(text: &str) -> Vec<String> {
    text.split("- name:")
        .filter(|step| {
            FETCHES
                .iter()
                .any(|(_, keep)| step.contains(&format!("path: {keep}\n")))
        })
        .flat_map(str::lines)
        .filter_map(|line| line.trim().strip_prefix("key: "))
        .map(str::to_string)
        .collect()
}

/// A run on a tag cannot read what a run on another tag kept, only what a run
/// on `main` did. release.yml runs on tags, so `main` keeps its files for it,
/// on a schedule, because GitHub drops an entry unused for seven days.
#[test]
fn main_keeps_every_file_the_release_needs() {
    let read = |name: &str| {
        workflow_files()
            .into_iter()
            .find(|(path, _)| path.ends_with(name))
            .unwrap_or_else(|| panic!("there is no workflow {name}"))
            .1
    };
    let release = kept_keys(&read("release.yml"));
    assert!(!release.is_empty(), "release.yml keeps no download");
    // The release calls matrix.yml, which fetches the sibling's installer.
    let sibling: Vec<String> = kept_keys(&read("matrix.yml"))
        .into_iter()
        .filter(|key| key.contains("sibling"))
        .collect();
    assert_eq!(sibling.len(), 1, "matrix.yml keeps no sibling installer");
    let keeper = read("keep-downloads.yml");
    assert!(
        keeper.contains("schedule:") && keeper.contains("branches: [main]"),
        "keep-downloads.yml must run on main and on a schedule"
    );
    let keeps = kept_keys(&keeper);
    for key in release.into_iter().chain(sibling) {
        assert!(keeps.contains(&key), "main never keeps {key}: {keeps:#?}");
    }
    for arch in ["x86_64", "aarch64"] {
        assert!(keeper.contains(arch), "main never keeps {arch}'s LLVM");
    }
}

/// What a job does to get chore some other way.
fn ways_around_the_installer(job: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut installed = false;
    for line in job.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let command = line.trim_start_matches("- ").trim_start_matches("run: ");
        if line.contains("install-chore") {
            installed = true;
            if !line.ends_with(&format!("uses: {CHORE_ACTION}")) {
                found.push(format!("not {CHORE_ACTION}: {line}"));
            }
        } else if line.contains("antimatter-studios/chore") {
            found.push(format!("downloads chore itself: {line}"));
        } else if command.starts_with("chore ") && !installed {
            found.push(format!("runs chore before installing it: {line}"));
        }
    }
    found
}

#[test]
fn each_way_around_the_action_is_recognised() {
    let good = format!("# antimatter-studios/chore\n- uses: {CHORE_ACTION}\n- run: chore siblings");
    assert_eq!(ways_around_the_installer(&good), Vec::<String>::new());
    for bad in [
        "curl --retry 5 https://github.com/antimatter-studios/chore/releases/download/v1/a",
        "gh release download -R antimatter-studios/chore",
        "- uses: ./.github/actions/install-chore",
        "- uses: antimatter-studios/rust-fs-core/.github/actions/install-chore@v0.7.1",
        "- run: chore siblings",
    ] {
        assert_eq!(ways_around_the_installer(bad).len(), 1, "{bad}");
    }
    let two = format!("jobs:\n  a:\n    - uses: {CHORE_ACTION}\n  b:\n    - run: chore siblings");
    let found: Vec<String> = jobs(&two)
        .iter()
        .flat_map(|job| ways_around_the_installer(job))
        .collect();
    assert_eq!(found.len(), 1, "one job's chore is not another's");
}

#[test]
fn every_job_gets_chore_from_the_family_installer() {
    let files = workflow_files();
    let mut around = Vec::new();
    for (path, text) in &files {
        for job in jobs(text) {
            let ways = ways_around_the_installer(&job);
            around.extend(ways.iter().map(|w| format!("{path}: {w}")));
        }
    }
    assert!(
        around.is_empty(),
        "use {CHORE_ACTION}:\n{}",
        around.join("\n")
    );
    assert!(
        files.iter().any(|(_, text)| text.contains(CHORE_ACTION)),
        "no workflow installs chore; the guard is looking in the wrong place"
    );
}
