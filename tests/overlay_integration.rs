//! End-to-end integration tests for the read-write overlay layered
//! atop a real EROFS image.
//!
//! Strategy: we build a small EROFS image with `fs_erofs::mkfs::build_image`,
//! open it through `Mount::open_direct`, then exercise the overlay-aware
//! read / write helpers (`Mount::read_path`, `Mount::write_path`,
//! `Mount::overlay`) which mirror the WinFsp callbacks' precedence rules.
//! The WinFsp adapter itself is Windows + `feature = "mount"` only, so
//! tests on macOS / Linux can't drive the C ABI directly — instead they
//! verify the cross-platform layer the adapter uses internally.
//!
//! Each scenario maps to one or more deliverable items from the task
//! brief: read existing, write existing, create / delete / rename, plus
//! the three dismount policies (Discard, Sidecar, Rebuild).
//!
//! License: GPL-3.0-or-later (matches the surrounding crate).

use std::collections::BTreeMap;
use std::io::Write;

use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use fs_erofs::Filesystem;

use erofs_win_driver::mount::{underlay_children, DismountPolicy, Mount};
use erofs_win_driver::overlay::OverlayLookup;

/// Build a small EROFS image with:
/// - `/hello.txt` → "hi from underlay\n"
/// - `/dir/inner.txt` → "inner\n"
///
/// Returns the raw bytes ready to be written to a tempfile.
fn build_underlay_image() -> Vec<u8> {
    let mut root_entries: BTreeMap<String, Node> = BTreeMap::new();
    root_entries.insert(
        "hello.txt".into(),
        Node::File {
            mode: DEFAULT_FILE_MODE,
            data: b"hi from underlay\n".to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    let mut dir_entries: BTreeMap<String, Node> = BTreeMap::new();
    dir_entries.insert(
        "inner.txt".into(),
        Node::File {
            mode: DEFAULT_FILE_MODE,
            data: b"inner\n".to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    root_entries.insert(
        "dir".into(),
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: dir_entries,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    build_image(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root_entries,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
    )
    .expect("build_image")
}

fn write_tempimg(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(bytes).expect("write");
    tf.flush().expect("flush");
    tf
}

#[test]
fn read_existing_underlay_file_returns_underlay_content() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");
    let content = m.read_path("/hello.txt").expect("read /hello.txt");
    assert_eq!(content, b"hi from underlay\n".to_vec());
}

#[test]
fn write_to_existing_file_overrides_underlay_for_subsequent_reads() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    // Mirror the WinFsp create-truncating-write sequence: shrink to
    // zero first, then write the new bytes. The native `write`
    // callback patches in place; truncation comes through
    // `set_file_size` (or the create-replacing flag).
    m.set_size_path("/hello.txt", 0).expect("truncate");
    m.write_path("/hello.txt", 0, b"OVERWRITTEN\n")
        .expect("write");
    let content = m.read_path("/hello.txt").expect("read after write");
    assert_eq!(content, b"OVERWRITTEN\n".to_vec());

    // Re-open the underlay independently — its bytes must be unchanged.
    let dev = fs_core::FileDevice::open(tf.path()).expect("reopen device");
    use std::sync::Arc;
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(dev);
    let underlay = Filesystem::open(dev).expect("reopen underlay");
    let inode = underlay.lookup_path("/hello.txt").expect("underlay lookup");
    let mut buf = vec![0u8; inode.size as usize];
    underlay
        .read_file(&inode, 0, &mut buf)
        .expect("underlay read");
    assert_eq!(buf, b"hi from underlay\n".to_vec());
}

#[test]
fn create_new_file_then_read_returns_new_content() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay
        .create_file("/fresh.txt", b"fresh content".to_vec(), 0o100644);
    let content = m.read_path("/fresh.txt").expect("read fresh");
    assert_eq!(content, b"fresh content".to_vec());

    // Underlay-side lookup should fail (the file never existed there).
    assert!(m.fs.lookup_path("/fresh.txt").is_err());
}

#[test]
fn delete_file_makes_reads_fail_with_not_found() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay.delete("/hello.txt");
    let err = m.read_path("/hello.txt").unwrap_err();
    assert_eq!(err, "not found");
}

#[test]
fn rename_moves_underlay_file_via_overlay() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    // Stage source by reading the underlay then creating-at-dest +
    // deleting-source — mirrors what the WinFsp `rename` callback does.
    let src = m.read_path("/hello.txt").expect("read src");
    m.overlay.create_file("/renamed.txt", src.clone(), 0o100644);
    m.overlay.delete("/hello.txt");

    assert_eq!(m.read_path("/renamed.txt").expect("read dst"), src);
    assert_eq!(m.read_path("/hello.txt").unwrap_err(), "not found");
}

#[test]
fn dismount_discard_resets_overlay_state() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Discard);

    m.overlay
        .create_file("/scratch.txt", b"x".to_vec(), 0o100644);
    m.overlay.delete("/hello.txt");
    assert!(m.overlay.changes_count() > 0);
    m.apply_dismount_policy().expect("apply discard");
    assert_eq!(m.overlay.changes_count(), 0);
    // Underlay-only contents visible again.
    assert_eq!(
        m.read_path("/hello.txt").expect("post-discard read"),
        b"hi from underlay\n".to_vec()
    );
}

#[cfg(feature = "overlay-sidecar")]
#[test]
fn dismount_sidecar_writes_json_with_expected_schema() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let sidecar_dir = tempfile::tempdir().expect("tempdir");
    let sidecar_path = sidecar_dir.path().join("overlay.json");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Sidecar(sidecar_path.clone()));

    m.overlay
        .create_file("/new.txt", b"created".to_vec(), 0o100644);
    m.overlay.delete("/hello.txt");
    m.apply_dismount_policy().expect("apply sidecar");

    let raw = std::fs::read(&sidecar_path).expect("read sidecar");
    let json: serde_json::Value = serde_json::from_slice(&raw).expect("parse json");
    let arr = json.as_array().expect("array");
    let by_path: BTreeMap<String, &serde_json::Value> = arr
        .iter()
        .filter_map(|tuple| {
            let parts = tuple.as_array()?;
            let path = parts.first()?.as_str()?.to_string();
            Some((path, parts.get(1)?))
        })
        .collect();
    assert!(by_path.contains_key("/new.txt"));
    assert!(by_path.contains_key("/hello.txt"));
    // Tombstone surfaces as the bare string "Deleted" (serde's default
    // tagging for unit variants).
    let hello = by_path["/hello.txt"];
    assert!(
        hello.as_str() == Some("Deleted") || hello.is_object(),
        "expected Deleted tag, got {hello:?}"
    );
}

#[cfg(feature = "overlay-sidecar")]
#[test]
fn sidecar_records_where_a_renamed_entry_came_from() {
    use erofs_win_driver::overlay::OverlayEntry;

    let tf = write_tempimg(&build_underlay_image());
    let sidecar_dir = tempfile::tempdir().expect("tempdir");
    let sidecar_path = sidecar_dir.path().join("overlay.json");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Sidecar(sidecar_path.clone()));
    m.overlay
        .create_file("/new.txt", b"created".to_vec(), 0o100644);
    m.rename_path("/hello.txt", "/moved.txt", false)
        .expect("rename");
    m.apply_dismount_policy().expect("apply sidecar");

    let raw = std::fs::read(&sidecar_path).expect("read sidecar");
    let entries: Vec<(String, OverlayEntry)> = serde_json::from_slice(&raw).expect("parse");
    assert_eq!(entries, m.overlay.snapshot());

    let json: serde_json::Value = serde_json::from_slice(&raw).expect("parse json");
    let created = |path: &str| {
        json.as_array()
            .expect("array")
            .iter()
            .find(|pair| pair[0] == path)
            .map(|pair| pair[1]["Created"].clone())
            .expect("the entry")
    };
    assert_eq!(created("/moved.txt")["origin"], "/hello.txt");
    // A new file's entry is written as it was before `origin` existed, and
    // an entry without it still parses.
    assert!(created("/new.txt").get("origin").is_none());
}

#[cfg(not(feature = "overlay-sidecar"))]
#[test]
fn dismount_sidecar_without_feature_errors_clearly() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let sidecar_dir = tempfile::tempdir().expect("tempdir");
    let sidecar_path = sidecar_dir.path().join("overlay.json");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Sidecar(sidecar_path.clone()));
    m.overlay
        .create_file("/new.txt", b"created".to_vec(), 0o100644);
    let err = m
        .apply_dismount_policy()
        .expect_err("sidecar without feature must error");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("overlay-sidecar"),
        "expected feature-gate hint in error, got: {msg}"
    );
    // No sidecar file should have been created.
    assert!(!sidecar_path.exists());
}

#[test]
fn dismount_rebuild_emits_new_image_with_merged_tree() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("rebuilt.img");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Rebuild(out_path.clone()));

    // Mutations to commit:
    //  - Modify /hello.txt (truncate-then-write to mirror Explorer's
    //    overwrite-in-place sequence)
    //  - Create /fresh.txt
    //  - Delete /dir/inner.txt
    m.set_size_path("/hello.txt", 0).expect("truncate");
    m.write_path("/hello.txt", 0, b"REBUILT\n").expect("write");
    m.overlay
        .create_file("/fresh.txt", b"new\n".to_vec(), 0o100644);
    m.overlay.delete("/dir/inner.txt");

    m.apply_dismount_policy().expect("apply rebuild");
    assert!(out_path.exists(), "rebuilt image must exist on disk");

    // Open the rebuilt image and assert the merged tree is present.
    let dev = fs_core::FileDevice::open(&out_path).expect("open rebuilt");
    use std::sync::Arc;
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(dev);
    let rebuilt = Filesystem::open(dev).expect("reopen rebuilt");

    let hello = rebuilt.lookup_path("/hello.txt").expect("hello");
    let mut buf = vec![0u8; hello.size as usize];
    rebuilt.read_file(&hello, 0, &mut buf).expect("read");
    assert_eq!(buf, b"REBUILT\n".to_vec());

    let fresh = rebuilt.lookup_path("/fresh.txt").expect("fresh");
    let mut buf = vec![0u8; fresh.size as usize];
    rebuilt.read_file(&fresh, 0, &mut buf).expect("read fresh");
    assert_eq!(buf, b"new\n".to_vec());

    // Deleted entry must be gone in the rebuild.
    assert!(rebuilt.lookup_path("/dir/inner.txt").is_err());
}

#[test]
fn dismount_rebuild_round_trip_preserves_unchanged_files() {
    let img = build_underlay_image();
    let tf = write_tempimg(&img);
    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("rebuilt.img");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Rebuild(out_path.clone()));
    // No mutations at all — rebuild emits a faithful copy of the
    // underlay's regular-file + dir tree.
    m.apply_dismount_policy().expect("apply rebuild");

    let dev = fs_core::FileDevice::open(&out_path).expect("open rebuilt");
    use std::sync::Arc;
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(dev);
    let rebuilt = Filesystem::open(dev).expect("reopen rebuilt");
    let hello = rebuilt.lookup_path("/hello.txt").expect("hello");
    let mut buf = vec![0u8; hello.size as usize];
    rebuilt.read_file(&hello, 0, &mut buf).expect("read");
    assert_eq!(buf, b"hi from underlay\n".to_vec());
    let inner = rebuilt.lookup_path("/dir/inner.txt").expect("inner");
    let mut buf = vec![0u8; inner.size as usize];
    rebuilt.read_file(&inner, 0, &mut buf).expect("read inner");
    assert_eq!(buf, b"inner\n".to_vec());
}

fn build_rename_image() -> Vec<u8> {
    fn file(data: &[u8]) -> Node<'static> {
        Node::File {
            mode: DEFAULT_FILE_MODE,
            data: data.to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        }
    }
    fn dir(entries: BTreeMap<String, Node>) -> Node {
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        }
    }

    let mut nested_entries = BTreeMap::new();
    nested_entries.insert("deep.txt".into(), file(b"deep\n"));

    let mut dir_entries = BTreeMap::new();
    dir_entries.insert("inner.txt".into(), file(b"inner\n"));
    dir_entries.insert("nested".into(), dir(nested_entries));

    let mut dst_entries = BTreeMap::new();
    dst_entries.insert("old.txt".into(), file(b"old\n"));

    let mut root_entries = BTreeMap::new();
    root_entries.insert("dir".into(), dir(dir_entries));
    root_entries.insert("dst".into(), dir(dst_entries));

    build_image(dir(root_entries), 12).expect("build_image")
}

/// Names visible in `dir` through the merged overlay + underlay surface,
/// including only direct children.
fn merged_names(m: &Mount, dir: &str) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    if let Ok(inode) = m.fs.lookup_path(dir) {
        if inode.is_dir() {
            for (name, _) in
                underlay_children(&m.fs, &m.overlay, &inode, dir).expect("list underlay children")
            {
                names.insert(name);
            }
        }
    }
    for (leaf, entry) in m.overlay.iter_dir(dir) {
        if entry.is_deleted() {
            names.remove(&leaf);
        } else {
            names.insert(leaf);
        }
    }
    names.into_iter().collect()
}

#[test]
fn rename_directory_moves_underlay_and_overlay_children() {
    let img = build_rename_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay
        .create_file("/dir/created.txt", b"created\n".to_vec(), 0o100644);
    m.overlay.create_dir("/dir/overlay_sub", 0o040755);
    m.overlay
        .create_file("/dir/overlay_sub/leaf.txt", b"leaf\n".to_vec(), 0o100644);

    let before = merged_names(&m, "/dir");
    assert_eq!(
        before,
        vec!["created.txt", "inner.txt", "nested", "overlay_sub"]
    );

    m.rename_path("/dir", "/newname", false)
        .expect("rename directory");

    assert_eq!(merged_names(&m, "/newname"), before);
    assert!(merged_names(&m, "/dir").is_empty());
    assert_eq!(
        m.read_path("/newname/inner.txt")
            .expect("read moved underlay child"),
        b"inner\n"
    );
    assert_eq!(
        m.read_path("/newname/nested/deep.txt")
            .expect("read moved nested child"),
        b"deep\n"
    );
    assert_eq!(
        m.read_path("/newname/created.txt")
            .expect("read moved overlay child"),
        b"created\n"
    );
    assert_eq!(
        m.read_path("/newname/overlay_sub/leaf.txt")
            .expect("read moved overlay nested child"),
        b"leaf\n"
    );
    assert_eq!(m.read_path("/dir/inner.txt").unwrap_err(), "not found");
    assert_eq!(
        m.read_path("/dir/nested/deep.txt").unwrap_err(),
        "not found"
    );
    assert_eq!(m.read_path("/dir/created.txt").unwrap_err(), "not found");
    assert!(matches!(
        m.overlay.lookup("/dir/inner.txt"),
        OverlayLookup::Deleted
    ));
}

#[test]
fn rename_directory_replaces_existing_destination_and_rebuilds_moved_subtree() {
    let img = build_rename_image();
    let tf = write_tempimg(&img);
    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("rebuilt.img");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Rebuild(out_path.clone()));

    m.overlay
        .create_file("/dir/created.txt", b"created\n".to_vec(), 0o100644);

    let err = m
        .rename_path("/dir", "/dst", false)
        .expect_err("existing destination must fail without replace_if_exists");
    assert!(err.contains("exists"), "unexpected error: {err}");
    assert_eq!(
        m.read_path("/dir/inner.txt")
            .expect("source survives collision"),
        b"inner\n"
    );
    assert_eq!(
        m.read_path("/dst/old.txt").expect("destination untouched"),
        b"old\n"
    );

    m.rename_path("/dir", "/dst", true)
        .expect("replace destination directory");

    assert_eq!(
        m.read_path("/dst/inner.txt").expect("moved underlay child"),
        b"inner\n"
    );
    assert_eq!(
        m.read_path("/dst/nested/deep.txt")
            .expect("moved nested child"),
        b"deep\n"
    );
    assert_eq!(
        m.read_path("/dst/created.txt")
            .expect("moved overlay child"),
        b"created\n"
    );
    assert_eq!(m.read_path("/dst/old.txt").unwrap_err(), "not found");
    assert_eq!(m.read_path("/dir/inner.txt").unwrap_err(), "not found");

    m.apply_dismount_policy().expect("apply rebuild");

    let dev = fs_core::FileDevice::open(&out_path).expect("open rebuilt");
    use std::sync::Arc;
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(dev);
    let rebuilt = Filesystem::open(dev).expect("reopen rebuilt");

    for (path, expected) in [
        ("/dst/inner.txt", b"inner\n".as_slice()),
        ("/dst/nested/deep.txt", b"deep\n".as_slice()),
        ("/dst/created.txt", b"created\n".as_slice()),
    ] {
        let inode = rebuilt
            .lookup_path(path)
            .unwrap_or_else(|e| panic!("lookup rebuilt {path}: {e}"));
        let mut buf = vec![0u8; inode.size as usize];
        rebuilt
            .read_file(&inode, 0, &mut buf)
            .unwrap_or_else(|e| panic!("read rebuilt {path}: {e}"));
        assert_eq!(buf, expected, "content of {path} in rebuilt image");
    }
    assert!(rebuilt.lookup_path("/dst/old.txt").is_err());
    assert!(rebuilt.lookup_path("/dir/inner.txt").is_err());
}
