//! A `--scratch-sidecar` file says which of the image's files are gone when
//! their directory was deleted and a new one took its place (#120).
//!
//! Such a directory's entry has `"opaque": true`: the image's files beneath
//! it are hidden. The tests read the sidecar as an outside reader does, from
//! its JSON and the image's paths alone, and compare that with the mount.

#![cfg(feature = "overlay-sidecar")]

use std::collections::BTreeMap;
use std::fs;

use erofs_win_driver::mount::{DismountPolicy, Mount};
use erofs_win_driver::overlay::OverlayEntry;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use serde_json::Value;

/// Every file of the image.
const IMAGE_FILES: [&str; 4] = ["/dst/only", "/dst/sub/deep", "/keep/k", "/src/f"];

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

/// Mounts an image of [`IMAGE_FILES`], makes `changes`, writes the sidecar,
/// and returns the mount and the sidecar's entries by path.
fn sidecar_after(changes: impl FnOnce(&Mount)) -> (Mount, BTreeMap<String, Value>) {
    let root = dir(vec![
        (
            "dst",
            dir(vec![
                ("only", file(b"dst only")),
                ("sub", dir(vec![("deep", file(b"dst deep"))])),
            ]),
        ),
        ("keep", dir(vec![("k", file(b"keep k"))])),
        ("src", dir(vec![("f", file(b"src f"))])),
    ]);
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let image = scratch.path().join("underlay.img");
    let sidecar = scratch.path().join("overlay.json");
    fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
    let mount = Mount::open_direct(&image)
        .expect("open the image")
        .with_dismount_policy(DismountPolicy::Sidecar(sidecar.clone()));
    changes(&mount);
    mount.apply_dismount_policy().expect("write the sidecar");

    let raw = fs::read(&sidecar).expect("read the sidecar");
    let typed: Vec<(String, OverlayEntry)> = serde_json::from_slice(&raw).expect("parse");
    assert_eq!(typed, mount.overlay.snapshot(), "the sidecar reads back");
    let pairs: Vec<(String, Value)> = serde_json::from_slice(&raw).expect("parse as JSON");
    (mount, pairs.into_iter().collect())
}

fn is_opaque(entry: &Value) -> bool {
    entry["CreatedDir"]["opaque"] == true
}

/// The image's files that the sidecar leaves in place: neither replaced by an
/// entry of their own, nor below a path that hides what the image has there.
fn left_by_sidecar(entries: &BTreeMap<String, Value>) -> Vec<&'static str> {
    let hides = |entry: &Value| entry.get("CreatedDir").is_none() || is_opaque(entry);
    IMAGE_FILES
        .into_iter()
        .filter(|path| {
            let below_hidden = path
                .match_indices('/')
                .skip(1)
                .any(|(end, _)| entries.get(&path[..end]).is_some_and(hides));
            !entries.contains_key(*path) && !below_hidden
        })
        .collect()
}

/// The image's files that the mount still shows.
fn left_in_mount(mount: &Mount) -> Vec<&'static str> {
    IMAGE_FILES
        .into_iter()
        .filter(|path| mount.read_path(path).is_ok())
        .collect()
}

#[test]
fn a_recreated_directorys_old_files_are_gone_in_the_sidecar() {
    let (mount, entries) = sidecar_after(|m| {
        m.overlay.delete("/dst");
        m.overlay.create_dir("/dst", DEFAULT_DIR_MODE);
    });
    assert_eq!(left_in_mount(&mount), ["/keep/k", "/src/f"]);
    assert_eq!(left_by_sidecar(&entries), ["/keep/k", "/src/f"]);
}

#[test]
fn a_directory_renamed_over_a_deleted_one_hides_its_files_in_the_sidecar() {
    let (mount, entries) = sidecar_after(|m| {
        m.overlay.delete("/dst");
        m.rename_path("/src", "/dst", false).expect("rename");
    });
    assert_eq!(mount.read_path("/dst/f"), Ok(b"src f".to_vec()));
    assert_eq!(left_in_mount(&mount), ["/keep/k"]);
    assert_eq!(left_by_sidecar(&entries), ["/keep/k"]);
}

#[test]
fn a_deleted_parent_recreated_by_a_creation_hides_its_files_in_the_sidecar() {
    let (mount, entries) = sidecar_after(|m| {
        m.overlay.delete("/dst");
        m.overlay
            .create_file("/dst/sub/new", b"new".to_vec(), DEFAULT_FILE_MODE);
    });
    assert_eq!(mount.read_path("/dst/sub/new"), Ok(b"new".to_vec()));
    assert_eq!(left_in_mount(&mount), ["/keep/k", "/src/f"]);
    assert_eq!(left_by_sidecar(&entries), ["/keep/k", "/src/f"]);
}

/// Guards the fix: a directory that hides nothing is written as it always
/// was, and does not claim that files are gone.
#[test]
fn a_directory_that_hides_nothing_is_not_opaque_in_the_sidecar() {
    let (mount, entries) = sidecar_after(|m| {
        m.overlay.create_dir("/new", DEFAULT_DIR_MODE);
        m.overlay.create_dir("/dst", DEFAULT_DIR_MODE);
    });
    for path in ["/new", "/dst"] {
        let created = &entries[path]["CreatedDir"];
        assert!(created.is_object(), "{path}: {created}");
        assert!(created.get("opaque").is_none(), "{path}: {created}");
    }
    assert_eq!(left_in_mount(&mount), IMAGE_FILES);
    assert_eq!(left_by_sidecar(&entries), IMAGE_FILES);
}

/// A sidecar written before the marker existed still parses.
#[test]
fn a_sidecar_without_the_marker_still_parses() {
    let old = r#"[["/dst", {"CreatedDir": {"mode": 16877, "mtime": 1}}], ["/f", "Deleted"]]"#;
    let entries: Vec<(String, OverlayEntry)> = serde_json::from_str(old).expect("parse");
    assert!(entries[0].1.is_dir());
    assert!(entries[1].1.is_deleted());
}
