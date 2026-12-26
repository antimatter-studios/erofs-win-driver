//! Renaming a directory created in the mount below a directory deleted in
//! the mount keeps its files (#103).
//!
//! The deleted parent is recreated, as it is for a file renamed or created
//! there, and what the image has in it stays deleted.
//!
//! Every tree is read three times: from the mount, from the rebuilt image
//! through this driver's own reader, and from the rebuilt image through
//! `fsck.erofs --extract` (erofs-utils), which shares none of its code. A
//! host without erofs-utils fails these tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use erofs_win_driver::mount::{rebuild_image, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

type Tree = BTreeMap<String, Vec<u8>>;

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn dir(entries: Vec<(&str, Node<'static>)>) -> Node<'static> {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

struct Volume {
    scratch: tempfile::TempDir,
    mount: Mount,
}

impl Volume {
    /// `/a`, `/e/k` and `/e/x/old` in the image, `/n/s` and `/n/sub/t`
    /// created in the mount, and then `/e` deleted there.
    fn with_deleted_parent() -> Self {
        let root = dir(vec![
            ("a", file(b"a data")),
            (
                "e",
                dir(vec![
                    ("k", file(b"k data")),
                    ("x", dir(vec![("old", file(b"old data"))])),
                ]),
            ),
        ]);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        let overlay = &mount.overlay;
        overlay.create_dir("/n", DEFAULT_DIR_MODE);
        overlay.create_file("/n/s", b"s data".to_vec(), DEFAULT_FILE_MODE);
        overlay.create_dir("/n/sub", DEFAULT_DIR_MODE);
        overlay.create_file("/n/sub/t", b"t data".to_vec(), DEFAULT_FILE_MODE);
        overlay.delete("/e");
        Self { scratch, mount }
    }

    fn rename(&self, from: &str, to: &str) {
        self.mount.rename_path(from, to, false).expect("rename");
    }

    /// The volume holds exactly the files `expected`, and nothing at `gone`,
    /// in the mount and in the image a rebuild writes.
    fn assert_files(&self, expected: &[(&str, &str)], gone: &[&str]) {
        let expected: Tree = expected
            .iter()
            .map(|(path, data)| (path.to_string(), data.as_bytes().to_vec()))
            .collect();

        // Each comparison is a whole map, so a failure shows every file that
        // was lost and not only the first.
        let read = |mount: &Mount| -> Tree {
            expected
                .keys()
                .map(String::as_str)
                .chain(gone.iter().copied())
                .filter_map(|path| Some((path.to_string(), mount.read_path(path).ok()?)))
                .collect()
        };
        let in_mount = read(&self.mount);

        let image = self.scratch.path().join("rebuilt.img");
        rebuild_image(&self.mount.fs, &self.mount.overlay, &image).expect("rebuild the image");
        let rebuilt = read(&Mount::open_direct(&image).expect("open the rebuilt image"));

        let out = self.scratch.path().join("extracted");
        extract(&image, &out);
        let mut extracted = Tree::new();
        collect_files(&out, "", &mut extracted);

        let shown = |tree: &Tree| -> Vec<String> {
            tree.iter()
                .map(|(path, data)| format!("{path}={}", String::from_utf8_lossy(data)))
                .collect()
        };
        let got = [
            ("the mount", shown(&in_mount)),
            ("the rebuilt image", shown(&rebuilt)),
            ("fsck.erofs --extract", shown(&extracted)),
        ];
        let want = got.clone().map(|(reader, _)| (reader, shown(&expected)));
        assert_eq!(got, want);
    }
}

fn extract(image: &Path, out: &Path) {
    let result = Command::new("fsck.erofs")
        .arg(format!("--extract={}", out.display()))
        .arg(image)
        .output()
        .unwrap_or_else(|e| panic!("run fsck.erofs (install erofs-utils): {e}"));
    assert!(
        result.status.success(),
        "fsck.erofs: {}: {}{}",
        result.status,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn collect_files(root: &Path, rel: &str, out: &mut Tree) {
    for entry in fs::read_dir(root.join(rel.trim_start_matches('/'))).expect("list") {
        let entry = entry.expect("a directory entry");
        let path = format!("{rel}/{}", entry.file_name().to_str().expect("UTF-8"));
        if entry.file_type().expect("its type").is_dir() {
            collect_files(root, &path, out);
        } else {
            out.insert(path, fs::read(entry.path()).expect("read"));
        }
    }
}

/// `/e/x` is also a directory in the image: its `old` stays deleted.
#[test]
fn a_created_directory_keeps_its_files_below_a_deleted_parent() {
    let v = Volume::with_deleted_parent();
    v.rename("/n", "/e/x");
    v.assert_files(
        &[
            ("/a", "a data"),
            ("/e/x/s", "s data"),
            ("/e/x/sub/t", "t data"),
        ],
        &["/n/s", "/n/sub/t", "/e/k", "/e/x/old"],
    );
}

#[test]
fn a_created_directory_keeps_its_files_below_a_second_missing_level() {
    let v = Volume::with_deleted_parent();
    v.rename("/n", "/e/y/x");
    v.assert_files(
        &[
            ("/a", "a data"),
            ("/e/y/x/s", "s data"),
            ("/e/y/x/sub/t", "t data"),
        ],
        &["/n/s", "/n/sub/t", "/e/k", "/e/x/old"],
    );
}

/// The parent is there again, but the level below it is not.
#[test]
fn a_created_directory_keeps_its_files_below_a_missing_level_in_a_recreated_parent() {
    let v = Volume::with_deleted_parent();
    v.mount.overlay.create_dir("/e", DEFAULT_DIR_MODE);
    v.rename("/n", "/e/y/x");
    v.assert_files(
        &[
            ("/a", "a data"),
            ("/e/y/x/s", "s data"),
            ("/e/y/x/sub/t", "t data"),
        ],
        &["/n/s", "/n/sub/t", "/e/k", "/e/x/old"],
    );
}

/// Guards the choice to recreate the parent: a renamed file does the same.
#[test]
fn a_file_is_kept_below_a_deleted_parent() {
    let v = Volume::with_deleted_parent();
    v.rename("/a", "/e/y/a");
    v.assert_files(
        &[
            ("/e/y/a", "a data"),
            ("/n/s", "s data"),
            ("/n/sub/t", "t data"),
        ],
        &["/a", "/e/k", "/e/x/old"],
    );
}
