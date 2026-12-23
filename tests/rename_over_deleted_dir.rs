//! Renaming a directory over a deleted one does not bring the deleted
//! directory's files back (#77).
//!
//! The image still has them at the destination. They must stay hidden there
//! once the renamed directory takes the deleted one's place, and the renamed
//! directory's own files, staged ones included, must all arrive.

use std::collections::BTreeMap;
use std::fs;

use erofs_win_driver::mount::{rebuild_image, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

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

/// `/src/{f,sub/{h,i}}` and `/dst/{f,only,sub/{h,deep}}`.
fn volume() -> (tempfile::TempDir, Mount) {
    let root = dir(vec![
        (
            "src",
            dir(vec![
                ("f", file(b"src f")),
                (
                    "sub",
                    dir(vec![("h", file(b"src h")), ("i", file(b"src i"))]),
                ),
            ]),
        ),
        (
            "dst",
            dir(vec![
                ("f", file(b"dst f")),
                ("only", file(b"dst only")),
                (
                    "sub",
                    dir(vec![("h", file(b"dst h")), ("deep", file(b"dst deep"))]),
                ),
            ]),
        ),
    ]);
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let image = scratch.path().join("underlay.img");
    fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
    let mount = Mount::open_direct(&image).expect("open the image");
    (scratch, mount)
}

/// Each path of `expected` reads as given, `None` being `not found`, in the
/// mount and in the image a rebuild writes. Whole maps are compared, so a
/// failure shows every path that is wrong.
fn assert_reads(scratch: &tempfile::TempDir, mount: &Mount, expected: &[(&str, Option<&str>)]) {
    let read = |mount: &Mount| -> BTreeMap<String, Result<String, &'static str>> {
        expected
            .iter()
            .map(|(path, _)| {
                let got = mount
                    .read_path(path)
                    .map(|data| String::from_utf8(data).expect("UTF-8"));
                (path.to_string(), got)
            })
            .collect()
    };
    let want: BTreeMap<String, Result<String, &'static str>> = expected
        .iter()
        .map(|(path, data)| {
            (
                path.to_string(),
                data.map(str::to_string).ok_or("not found"),
            )
        })
        .collect();
    assert_eq!(read(mount), want, "in the mount");

    let image = scratch.path().join("rebuilt.img");
    rebuild_image(&mount.fs, &mount.overlay, &image).expect("rebuild the image");
    let rebuilt = Mount::open_direct(&image).expect("open the rebuilt image");
    assert_eq!(read(&rebuilt), want, "in the rebuilt image");
}

#[test]
fn a_deleted_directorys_files_stay_gone_when_another_takes_its_place() {
    let (scratch, mount) = volume();
    mount.overlay.delete("/dst");
    assert_eq!(mount.read_path("/dst/only"), Err("not found"));
    mount.rename_path("/src", "/dst", false).expect("rename");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst/f", Some("src f")),
            ("/dst/sub/h", Some("src h")),
            ("/dst/sub/i", Some("src i")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
            ("/src/f", None),
        ],
    );
}

/// Moving a directory away leaves the same deletion marker as deleting it.
#[test]
fn a_moved_directorys_files_stay_gone_when_another_takes_its_place() {
    let (scratch, mount) = volume();
    mount.rename_path("/dst", "/old", false).expect("move away");
    mount.rename_path("/src", "/dst", false).expect("rename");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst/f", Some("src f")),
            ("/dst/sub/h", Some("src h")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
            ("/old/only", Some("dst only")),
            ("/old/sub/deep", Some("dst deep")),
        ],
    );
}

/// A directory created in the mount has no image files to stage, and takes
/// its own way through the rename.
#[test]
fn a_deleted_directorys_files_stay_gone_when_a_created_one_takes_its_place() {
    let (scratch, mount) = volume();
    mount.overlay.create_dir("/new", DEFAULT_DIR_MODE);
    mount
        .overlay
        .create_file("/new/n", b"new n".to_vec(), DEFAULT_FILE_MODE);
    mount.overlay.delete("/dst");
    mount.rename_path("/new", "/dst", false).expect("rename");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst/n", Some("new n")),
            ("/dst/f", None),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
        ],
    );
}

/// Guards the fix: hiding the deleted directory's files must not take the
/// renamed directory's staged ones, also where the two share a name.
#[test]
fn staged_files_arrive_when_their_directory_takes_a_deleted_ones_place() {
    let (scratch, mount) = volume();
    mount.write_path("/src/f", 0, b"SRC").expect("write");
    mount.write_path("/src/sub/h", 0, b"SRC").expect("write");
    mount
        .overlay
        .create_file("/src/sub/new", b"new".to_vec(), DEFAULT_FILE_MODE);
    mount.overlay.delete("/src/sub/i");
    mount.overlay.delete("/dst");
    mount.rename_path("/src", "/dst", false).expect("rename");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst/f", Some("SRC f")),
            ("/dst/sub/h", Some("SRC h")),
            ("/dst/sub/new", Some("new")),
            ("/dst/sub/i", None),
        ],
    );
}
