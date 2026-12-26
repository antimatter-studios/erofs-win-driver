//! Renaming a directory over an existing one keeps the renamed directory's
//! staged changes, also where the replaced directory has the same names (#83).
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
use erofs_win_driver::overlay::OverlayEntry;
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

/// Every path the image has a file at, below `/src` and `/dst`.
const IMAGE_FILES: [&str; 11] = [
    "/src/f",
    "/src/g",
    "/src/n",
    "/src/sub/h",
    "/src/sub/i",
    "/dst/f",
    "/dst/g",
    "/dst/new",
    "/dst/only",
    "/dst/sub/h",
    "/dst/sub/deep",
];

struct Volume {
    scratch: tempfile::TempDir,
    mount: Mount,
}

impl Volume {
    /// Each file of `IMAGE_FILES`, holding its own path.
    fn new() -> Self {
        let f = |path: &str| file(path.as_bytes());
        let root = dir(vec![
            (
                "src",
                dir(vec![
                    ("f", f("/src/f")),
                    ("g", f("/src/g")),
                    ("n", f("/src/n")),
                    (
                        "sub",
                        dir(vec![("h", f("/src/sub/h")), ("i", f("/src/sub/i"))]),
                    ),
                ]),
            ),
            (
                "dst",
                dir(vec![
                    ("f", f("/dst/f")),
                    ("g", f("/dst/g")),
                    ("new", f("/dst/new")),
                    ("only", f("/dst/only")),
                    (
                        "sub",
                        dir(vec![("h", f("/dst/sub/h")), ("deep", f("/dst/sub/deep"))]),
                    ),
                ]),
            ),
        ]);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        Self { scratch, mount }
    }

    /// Overwrite the first four bytes of a file.
    fn change(&self, path: &str) {
        self.mount.write_path(path, 0, b"EDIT").expect("write");
    }

    fn create(&self, path: &str, data: &str) {
        self.mount
            .overlay
            .create_file(path, data.as_bytes().to_vec(), DEFAULT_FILE_MODE);
    }

    fn rename_src_over_dst(&self) {
        self.mount
            .rename_path("/src", "/dst", true)
            .expect("rename");
    }

    /// The volume holds exactly the files `expected`, in the mount and in the
    /// image a rebuild writes. The mount is asked for those and for every
    /// path of `IMAGE_FILES`; the extracted image is listed.
    fn assert_files(&self, expected: &[(&str, &str)]) {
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
                .chain(IMAGE_FILES)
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

/// `f` is in both directories, `n` only in the renamed one, and `g` is in
/// both and not changed.
#[test]
fn changed_files_arrive_where_the_replaced_directory_has_their_names() {
    let v = Volume::new();
    v.change("/src/f");
    v.change("/src/n");
    v.rename_src_over_dst();
    v.assert_files(&[
        ("/dst/f", "EDIT/f"),
        ("/dst/g", "/src/g"),
        ("/dst/n", "EDIT/n"),
        ("/dst/sub/h", "/src/sub/h"),
        ("/dst/sub/i", "/src/sub/i"),
    ]);
}

/// One at a name the replaced directory has too, and one in a subdirectory
/// that both have.
#[test]
fn files_created_before_the_rename_arrive() {
    let v = Volume::new();
    v.create("/src/new", "created");
    v.create("/src/sub/new", "created below");
    v.rename_src_over_dst();
    v.assert_files(&[
        ("/dst/f", "/src/f"),
        ("/dst/g", "/src/g"),
        ("/dst/n", "/src/n"),
        ("/dst/new", "created"),
        ("/dst/sub/h", "/src/sub/h"),
        ("/dst/sub/i", "/src/sub/i"),
        ("/dst/sub/new", "created below"),
    ]);
}

/// `h` is in both subdirectories, `i` only in the renamed one.
#[test]
fn changed_files_arrive_in_a_subdirectory_both_directories_have() {
    let v = Volume::new();
    v.change("/src/sub/h");
    v.change("/src/sub/i");
    v.rename_src_over_dst();
    v.assert_files(&[
        ("/dst/f", "/src/f"),
        ("/dst/g", "/src/g"),
        ("/dst/n", "/src/n"),
        ("/dst/sub/h", "EDIT/sub/h"),
        ("/dst/sub/i", "EDIT/sub/i"),
    ]);
}

/// Guards the fix: keeping the staged files must not bring back the replaced
/// directory's own, nor the one at a name that was deleted before the rename.
#[test]
fn files_only_in_the_replaced_directory_are_gone() {
    let v = Volume::new();
    v.mount.overlay.delete("/src/g");
    v.rename_src_over_dst();
    v.assert_files(&[
        ("/dst/f", "/src/f"),
        ("/dst/n", "/src/n"),
        ("/dst/sub/h", "/src/sub/h"),
        ("/dst/sub/i", "/src/sub/i"),
    ]);
    // A `--scratch-sidecar` holds this snapshot and nothing else, so each of
    // those files needs its own deletion there.
    let snapshot: BTreeMap<_, _> = v.mount.overlay.snapshot().into_iter().collect();
    for path in ["/dst/g", "/dst/new", "/dst/only", "/dst/sub/deep"] {
        assert_eq!(snapshot.get(path), Some(&OverlayEntry::Deleted), "{path}");
    }
}
