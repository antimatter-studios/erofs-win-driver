//! A file created at, or renamed to, a deleted directory's path does not
//! bring the deleted directory's files back (#84).
//!
//! The image still has them beneath that path. A file has nothing beneath it,
//! so they must stay hidden once the file takes the directory's place.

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

/// `/src/f` and `/dst/{only,sub/deep}`, with `/dst` deleted in the mount.
fn volume_with_dst_deleted() -> (tempfile::TempDir, Mount) {
    let root = dir(vec![
        ("src", dir(vec![("f", file(b"src f"))])),
        (
            "dst",
            dir(vec![
                ("only", file(b"dst only")),
                ("sub", dir(vec![("deep", file(b"dst deep"))])),
            ]),
        ),
    ]);
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let image = scratch.path().join("underlay.img");
    fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
    let mount = Mount::open_direct(&image).expect("open the image");
    assert_eq!(mount.read_path("/dst/only"), Ok(b"dst only".to_vec()));
    mount.overlay.delete("/dst");
    assert_eq!(mount.read_path("/dst/only"), Err("not found"));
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

/// A write or resize beneath `/dst` gets the error a deleted path gives.
fn assert_writes_beneath_are_refused(mount: &Mount) {
    for path in ["/dst/only", "/dst/sub/deep"] {
        assert_eq!(
            mount.write_path(path, 0, b"X"),
            Err("write on tombstoned path"),
            "write {path}"
        );
        assert_eq!(
            mount.set_size_path(path, 1),
            Err("set_size on tombstoned path"),
            "resize {path}"
        );
    }
}

fn create_dst(mount: &Mount) {
    mount
        .overlay
        .create_file("/dst", b"new file".to_vec(), DEFAULT_FILE_MODE);
}

#[test]
fn a_file_renamed_to_a_deleted_directory_hides_its_files_from_reads() {
    let (scratch, mount) = volume_with_dst_deleted();
    mount.rename_path("/src/f", "/dst", false).expect("rename");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst", Some("src f")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
            ("/src/f", None),
        ],
    );
}

#[test]
fn a_file_renamed_to_a_deleted_directory_hides_its_files_from_writes() {
    let (_scratch, mount) = volume_with_dst_deleted();
    mount.rename_path("/src/f", "/dst", false).expect("rename");
    assert_writes_beneath_are_refused(&mount);
}

#[test]
fn a_file_created_at_a_deleted_directory_hides_its_files_from_reads() {
    let (scratch, mount) = volume_with_dst_deleted();
    create_dst(&mount);
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst", Some("new file")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
        ],
    );
}

#[test]
fn a_file_created_at_a_deleted_directory_hides_its_files_from_writes() {
    let (_scratch, mount) = volume_with_dst_deleted();
    create_dst(&mount);
    assert_writes_beneath_are_refused(&mount);
}

/// Writing to the new file, or resizing it, stages it again.
#[test]
fn the_deleted_directorys_files_stay_hidden_after_the_new_file_is_written() {
    let (scratch, mount) = volume_with_dst_deleted();
    create_dst(&mount);
    mount.write_path("/dst", 0, b"NEW").expect("write");
    mount.set_size_path("/dst", 6).expect("resize");
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst", Some("NEW fi")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
        ],
    );
    assert_writes_beneath_are_refused(&mount);
}

/// Guards the fix: once the file is deleted too, a directory can be created
/// at the path and holds its own files only.
#[test]
fn a_directory_created_after_the_file_is_deleted_holds_only_its_own_files() {
    let (scratch, mount) = volume_with_dst_deleted();
    create_dst(&mount);
    mount.overlay.delete("/dst");
    mount.overlay.create_dir("/dst", DEFAULT_DIR_MODE);
    mount
        .overlay
        .create_file("/dst/n", b"new n".to_vec(), DEFAULT_FILE_MODE);
    assert_reads(
        &scratch,
        &mount,
        &[
            ("/dst/n", Some("new n")),
            ("/dst/only", None),
            ("/dst/sub/deep", None),
        ],
    );
}
