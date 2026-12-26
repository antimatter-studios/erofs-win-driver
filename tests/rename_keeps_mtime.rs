//! A rename keeps the modification time of what it moves (#78).
//!
//! A new name does not modify a file. What was untouched keeps the time it
//! has in the underlay image, nanoseconds included, and what was modified or
//! created in the mount keeps the time that happened.
//!
//! Every rebuilt image is read back twice: by this driver's own reader, and
//! by erofs-utils (`dump.erofs` and `fsck.erofs`), which share none of its
//! code. A host without erofs-utils fails these tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use erofs_win_driver::mount::{rebuild_image, Mount};
use erofs_win_driver::overlay::OverlayLookup;
use fs_erofs::mkfs::{build_image, Node, NodeMeta};

const FILE_MODE: u16 = 0o100640;
const DIR_MODE: u16 = 0o040750;

/// Seconds and nanoseconds since the epoch.
type Time = (u64, u32);

/// Every node has its own time, so one taken from the wrong node shows.
const A: Time = (1_700_000_002, 123_456_789);
const SRC: Time = (1_700_000_103, 223_456_789);
const SRC_F: Time = (1_700_000_204, 323_456_789);
const SRC_G: Time = (1_700_000_305, 423_456_789);
const SRC_SUB: Time = (1_700_000_406, 523_456_789);
const SRC_SUB_H: Time = (1_700_000_507, 623_456_789);
const ROOT: Time = (1_700_000_608, 723_456_789);

fn meta((mtime, mtime_nsec): Time) -> NodeMeta {
    NodeMeta {
        mtime,
        mtime_nsec,
        ..NodeMeta::default()
    }
}

fn file(time: Time, data: &[u8]) -> Node<'static> {
    Node::File {
        mode: FILE_MODE,
        data: data.to_vec(),
        meta: meta(time),
        xattrs: Vec::new(),
    }
}

fn dir(time: Time, entries: Vec<(&str, Node<'static>)>) -> Node<'static> {
    Node::Dir {
        mode: DIR_MODE,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
        meta: meta(time),
        xattrs: Vec::new(),
    }
}

struct Volume {
    dir: tempfile::TempDir,
    mount: Mount,
}

impl Volume {
    fn new() -> Self {
        let sub = dir(SRC_SUB, vec![("h", file(SRC_SUB_H, b"source h\n"))]);
        let src = dir(
            SRC,
            vec![
                ("f", file(SRC_F, b"source f\n")),
                ("g", file(SRC_G, b"source g\n")),
                ("sub", sub),
            ],
        );
        let root = dir(ROOT, vec![("a", file(A, b"a\n")), ("src", src)]);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        Self {
            dir: scratch,
            mount,
        }
    }

    fn rename(&self, from: &str, to: &str) {
        self.mount.rename_path(from, to, false).expect("rename");
    }

    /// Modify `path` and return the time that gave it.
    fn write(&self, path: &str, data: &[u8]) -> Time {
        let before = now();
        self.mount.write_path(path, 0, data).expect("write");
        self.staged_since(path, before)
    }

    /// Create `path` and return the time that gave it.
    fn create(&self, path: &str, data: &[u8]) -> Time {
        let before = now();
        self.mount
            .overlay
            .create_file(path, data.to_vec(), FILE_MODE);
        self.staged_since(path, before)
    }

    /// The time the overlay gave `path`, which is between `before` and now.
    fn staged_since(&self, path: &str, before: u64) -> Time {
        let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(path) else {
            panic!("{path} is not in the overlay");
        };
        let time = entry.mtime();
        assert!((before..=now()).contains(&time), "{path}: staged at {time}");
        // The overlay stamps whole seconds.
        (time, 0)
    }

    fn rebuild(&self) -> Rebuilt {
        let image = self.dir.path().join("rebuilt.img");
        rebuild_image(&self.mount.fs, &self.mount.overlay, &image).expect("rebuild the image");
        let tree = self.dir.path().join("extracted");
        run(
            "fsck.erofs",
            &[&format!("--extract={}", tree.display())],
            &image,
        );
        Rebuilt {
            mount: Mount::open_direct(&image).expect("open the rebuilt image"),
            underlay: self.dir.path().join("underlay.img"),
            image,
            tree,
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock past 1970")
        .as_secs()
}

/// Let the clock reach another second, so a time taken after this differs
/// from one taken before it.
fn next_second() {
    let start = now();
    while now() <= start {
        sleep(Duration::from_millis(50));
    }
}

struct Rebuilt {
    mount: Mount,
    underlay: PathBuf,
    image: PathBuf,
    /// The tree `fsck.erofs` extracted.
    tree: PathBuf,
}

impl Rebuilt {
    /// `path` has the modification time `time`, by both readers.
    fn assert_mtime(&self, path: &str, time: Time) {
        let extracted = fs::metadata(self.tree.join(&path[1..]))
            .and_then(|m| m.modified())
            .expect("the time of the extracted path")
            .duration_since(UNIX_EPOCH)
            .expect("a time past 1970");
        assert_eq!(
            (extracted.as_secs(), extracted.subsec_nanos()),
            time,
            "{path}: mtime from fsck.erofs --extract"
        );
        let inode = self.mount.fs.lookup_path(path).expect("find the path");
        assert_eq!((inode.mtime, inode.mtime_nsec), time, "{path}: mtime");
    }

    /// `path` also has the timestamp dump.erofs prints for `origin`, the path
    /// it had in the underlay image.
    fn assert_untouched(&self, path: &str, time: Time, origin: &str) {
        self.assert_mtime(path, time);
        assert_eq!(
            timestamp(&self.image, path),
            timestamp(&self.underlay, origin),
            "{path}: dump.erofs, against {origin} in the underlay"
        );
    }

    fn assert_content(&self, path: &str, content: &[u8]) {
        assert_eq!(
            fs::read(self.tree.join(&path[1..])).expect("read"),
            content,
            "{path}: extracted content"
        );
    }
}

/// The timestamp line dump.erofs prints for `path`.
fn timestamp(image: &Path, path: &str) -> String {
    // It exits 0 for a path it cannot find: the line is the evidence.
    let text = run("dump.erofs", &[&format!("--path={path}")], image);
    text.lines()
        .find(|line| line.starts_with("Timestamp:"))
        .unwrap_or_else(|| panic!("dump.erofs printed no timestamp for {path}: {text}"))
        .to_string()
}

/// Run an erofs-utils tool on `image` and return what it printed.
fn run(tool: &str, args: &[&str], image: &Path) -> String {
    let out = Command::new(tool)
        .args(args)
        .arg(image)
        .output()
        .unwrap_or_else(|e| panic!("run {tool} (install erofs-utils): {e}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "{tool} {args:?}: {}: {text}",
        out.status
    );
    text
}

#[test]
fn a_renamed_file_keeps_its_mtime() {
    let v = Volume::new();
    v.rename("/a", "/b");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/b", b"a\n");
    rebuilt.assert_untouched("/b", A, "/a");
}

#[test]
fn a_renamed_directory_and_everything_in_it_keep_their_mtimes() {
    let v = Volume::new();
    v.rename("/src", "/moved");
    let rebuilt = v.rebuild();
    rebuilt.assert_untouched("/moved/f", SRC_F, "/src/f");
    rebuilt.assert_untouched("/moved/sub/h", SRC_SUB_H, "/src/sub/h");
    rebuilt.assert_untouched("/moved/sub", SRC_SUB, "/src/sub");
    rebuilt.assert_untouched("/moved", SRC, "/src");
}

#[test]
fn a_second_rename_keeps_the_mtimes() {
    let v = Volume::new();
    v.rename("/a", "/once.txt");
    v.rename("/once.txt", "/twice.txt");
    v.rename("/src", "/once");
    v.rename("/once", "/twice");
    v.rename("/twice/f", "/out.txt");
    let rebuilt = v.rebuild();
    rebuilt.assert_untouched("/twice.txt", A, "/a");
    rebuilt.assert_untouched("/out.txt", SRC_F, "/src/f");
    rebuilt.assert_untouched("/twice/sub/h", SRC_SUB_H, "/src/sub/h");
    rebuilt.assert_untouched("/twice", SRC, "/src");
}

#[test]
fn a_file_modified_before_its_rename_keeps_the_time_of_the_modification() {
    let v = Volume::new();
    let modified = v.write("/a", b"A");
    next_second();
    v.rename("/a", "/b");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/b", b"A\n");
    rebuilt.assert_mtime("/b", modified);
}

#[test]
fn a_file_modified_before_its_directory_is_renamed_keeps_the_time_of_the_modification() {
    let v = Volume::new();
    let modified = v.write("/src/g", b"S");
    next_second();
    v.rename("/src", "/moved");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/moved/g", b"Source g\n");
    rebuilt.assert_mtime("/moved/g", modified);
}

#[test]
fn a_file_created_before_its_rename_keeps_the_time_of_its_creation() {
    let v = Volume::new();
    let created = v.create("/new", b"new\n");
    next_second();
    v.rename("/new", "/b");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/b", b"new\n");
    rebuilt.assert_mtime("/b", created);
}

#[test]
fn a_file_modified_after_its_rename_has_the_time_of_the_modification() {
    let v = Volume::new();
    v.rename("/a", "/b");
    next_second();
    let modified = v.write("/b", b"A");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/b", b"A\n");
    rebuilt.assert_mtime("/b", modified);
}
