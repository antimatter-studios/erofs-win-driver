//! Renaming a directory into a directory that was deleted and created again
//! keeps the files staged in it (#76).
//!
//! The recreated directory hides what the image has at its path. That must
//! not reach the files that move into it, whether they were changed or
//! created before the rename, and however deep they are.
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
    /// `/src/{f,g}`, `/src/sub/{h,i}` and `/dst/src/{f,old}`, with `/dst`
    /// deleted and created again.
    fn with_recreated_dst() -> Self {
        let root = dir(vec![
            (
                "src",
                dir(vec![
                    ("f", file(b"src f")),
                    ("g", file(b"src g")),
                    (
                        "sub",
                        dir(vec![("h", file(b"sub h")), ("i", file(b"sub i"))]),
                    ),
                ]),
            ),
            (
                "dst",
                dir(vec![(
                    "src",
                    dir(vec![("f", file(b"old f")), ("old", file(b"old"))]),
                )]),
            ),
        ]);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        mount.overlay.delete("/dst");
        mount.overlay.create_dir("/dst", DEFAULT_DIR_MODE);
        Self { scratch, mount }
    }

    fn write(&self, path: &str, data: &[u8]) {
        self.mount.write_path(path, 0, data).expect("write");
    }

    fn create(&self, path: &str, data: &[u8]) {
        self.mount
            .overlay
            .create_file(path, data.to_vec(), DEFAULT_FILE_MODE);
    }

    fn move_src_into_dst(&self) {
        self.mount
            .rename_path("/src", "/dst/src", false)
            .expect("rename");
    }

    /// The volume holds exactly `expected` below `/dst/src`, and nothing at
    /// `gone`, in the mount and in the image a rebuild writes.
    fn assert_moved(&self, expected: &[(&str, &[u8])], gone: &[&str]) {
        let expected: Tree = expected
            .iter()
            .map(|(path, data)| (path.to_string(), data.to_vec()))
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

#[test]
fn files_changed_or_created_before_the_rename_move_with_the_directory() {
    let v = Volume::with_recreated_dst();
    v.write("/src/f", b"SRC");
    v.create("/src/new", b"new");
    v.move_src_into_dst();
    v.assert_moved(
        &[
            ("/dst/src/f", b"SRC f"),
            ("/dst/src/g", b"src g"),
            ("/dst/src/new", b"new"),
            ("/dst/src/sub/h", b"sub h"),
            ("/dst/src/sub/i", b"sub i"),
        ],
        &["/src/f", "/src/new", "/dst/src/old"],
    );
}

#[test]
fn files_changed_or_created_in_a_subdirectory_move_with_the_directory() {
    let v = Volume::with_recreated_dst();
    v.write("/src/sub/h", b"SUB");
    v.create("/src/sub/new", b"new");
    v.move_src_into_dst();
    v.assert_moved(
        &[
            ("/dst/src/f", b"src f"),
            ("/dst/src/g", b"src g"),
            ("/dst/src/sub/h", b"SUB h"),
            ("/dst/src/sub/i", b"sub i"),
            ("/dst/src/sub/new", b"new"),
        ],
        &["/src/sub/h", "/src/sub/new", "/dst/src/old"],
    );
}

/// Guards the fix: what the directory lost before the rename stays lost, and
/// so does what the image has at the destination.
#[test]
fn files_deleted_before_the_rename_stay_deleted() {
    let v = Volume::with_recreated_dst();
    v.mount.overlay.delete("/src/f");
    v.mount.overlay.delete("/src/sub/h");
    v.move_src_into_dst();
    v.assert_moved(
        &[("/dst/src/g", b"src g"), ("/dst/src/sub/i", b"sub i")],
        &["/dst/src/f", "/dst/src/sub/h", "/dst/src/old"],
    );
}
