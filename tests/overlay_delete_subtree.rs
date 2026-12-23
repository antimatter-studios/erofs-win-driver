//! Deleting a directory hides its whole subtree from the overlay's reads,
//! directory listings and `--scratch-rebuild` output, whether the children
//! came from the underlay or were created in the overlay.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use fs_erofs::Filesystem;

use erofs_win_driver::mount::{underlay_children, DismountPolicy, Mount};
use erofs_win_driver::overlay::{Overlay, OverlayEntry, OverlayLookup};

/// `/hello.txt`, `/dir/child`, `/dir/nested/deep`, `/other/child`.
fn build_delete_image() -> Vec<u8> {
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

    let mut nested = BTreeMap::new();
    nested.insert("deep".into(), file(b"deep\n"));

    let mut dir_entries = BTreeMap::new();
    dir_entries.insert("child".into(), file(b"underlay child\n"));
    dir_entries.insert("nested".into(), dir(nested));

    let mut other_entries = BTreeMap::new();
    other_entries.insert("child".into(), file(b"other child\n"));

    let mut root_entries = BTreeMap::new();
    root_entries.insert("hello.txt".into(), file(b"hi from underlay\n"));
    root_entries.insert("dir".into(), dir(dir_entries));
    root_entries.insert("other".into(), dir(other_entries));

    build_image(dir(root_entries), 12).expect("build_image")
}

fn write_tempimg(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(bytes).expect("write");
    tf.flush().expect("flush");
    tf
}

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

fn open_rebuilt(out_path: &std::path::Path) -> Filesystem {
    let dev = fs_core::FileDevice::open(out_path).expect("open rebuilt");
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(dev);
    Filesystem::open(dev).expect("reopen rebuilt")
}

#[test]
fn delete_underlay_directory_hides_descendants() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay.delete("/dir");

    assert!(matches!(
        m.overlay.lookup("/dir/child"),
        OverlayLookup::Deleted
    ));
    assert!(matches!(
        m.overlay.lookup("/dir/nested/deep"),
        OverlayLookup::Deleted
    ));
    assert_eq!(m.read_path("/dir/child").unwrap_err(), "not found");
    assert_eq!(m.read_path("/dir/nested/deep").unwrap_err(), "not found");
    assert!(merged_names(&m, "/dir").is_empty());
    assert!(!merged_names(&m, "/").contains(&"dir".to_string()));
    // The sibling underlay subtree remains visible.
    assert_eq!(
        m.read_path("/other/child").expect("sibling child"),
        b"other child\n"
    );
}

#[test]
fn delete_overlay_created_directory_hides_descendants() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay.create_dir("/scratch", 0o040755);
    m.overlay.create_dir("/scratch/nested", 0o040755);
    m.overlay
        .create_file("/scratch/child", b"fresh child\n".to_vec(), 0o100644);
    m.overlay
        .create_file("/scratch/nested/deep", b"fresh deep\n".to_vec(), 0o100644);

    m.overlay.delete("/scratch");

    for path in [
        "/scratch",
        "/scratch/child",
        "/scratch/nested",
        "/scratch/nested/deep",
    ] {
        assert!(
            matches!(m.overlay.lookup(path), OverlayLookup::Deleted),
            "{path} must be hidden by its deleted ancestor"
        );
    }
    assert_eq!(m.read_path("/scratch/child").unwrap_err(), "not found");
    assert_eq!(
        m.read_path("/scratch/nested/deep").unwrap_err(),
        "not found"
    );
    assert!(merged_names(&m, "/scratch").is_empty());
    assert!(!merged_names(&m, "/").contains(&"scratch".to_string()));
}

#[test]
fn delete_directory_hides_overlay_child_that_overrides_underlay() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay
        .create_file("/dir/child", b"overlay child\n".to_vec(), 0o100644);
    assert_eq!(
        m.read_path("/dir/child").expect("overridden child"),
        b"overlay child\n"
    );

    m.overlay.delete("/dir");

    assert!(matches!(
        m.overlay.lookup("/dir/child"),
        OverlayLookup::Deleted
    ));
    assert_eq!(m.read_path("/dir/child").unwrap_err(), "not found");
    assert!(merged_names(&m, "/dir").is_empty());
}

#[test]
fn recreate_directory_after_delete_hides_old_underlay_subtree() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay.delete("/dir");
    m.overlay.create_dir("/dir", 0o040755);
    m.overlay
        .create_file("/dir/child", b"fresh child\n".to_vec(), 0o100644);

    assert_eq!(
        m.read_path("/dir/child").expect("fresh child"),
        b"fresh child\n"
    );
    assert!(matches!(
        m.overlay.lookup("/dir/nested"),
        OverlayLookup::Deleted
    ));
    assert_eq!(m.read_path("/dir/nested/deep").unwrap_err(), "not found");
    assert_eq!(merged_names(&m, "/dir"), vec!["child".to_string()]);
}

#[test]
fn new_child_after_deleting_directory_recreates_visible_parent() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let m = Mount::open_direct(tf.path()).expect("open");

    m.overlay.delete("/dir");
    m.overlay
        .create_file("/dir/child", b"fresh child\n".to_vec(), 0o100644);

    assert_eq!(
        m.read_path("/dir/child").expect("fresh child"),
        b"fresh child\n"
    );
    assert!(matches!(
        m.overlay.lookup("/dir"),
        OverlayLookup::Hit(OverlayEntry::CreatedDir { .. })
    ));
    assert_eq!(m.read_path("/dir/nested/deep").unwrap_err(), "not found");
    assert_eq!(merged_names(&m, "/dir"), vec!["child".to_string()]);
}

#[test]
fn overlay_iter_dir_and_lookup_hide_created_descendants_of_a_tombstone() {
    let ov = Overlay::new();
    ov.create_dir("/dir", 0o040755);
    ov.create_dir("/dir/sub", 0o040755);
    ov.create_file("/dir/child", b"old\n".to_vec(), 0o100644);
    ov.create_file("/dir/sub/leaf", b"leaf\n".to_vec(), 0o100644);
    ov.delete("/dir");

    assert!(matches!(ov.lookup("/dir/child"), OverlayLookup::Deleted));
    assert!(matches!(ov.lookup("/dir/sub"), OverlayLookup::Deleted));
    assert!(matches!(ov.lookup("/dir/sub/leaf"), OverlayLookup::Deleted));
    assert!(ov.iter_dir("/dir").is_empty());
    assert!(ov.iter_dir("/dir/sub").is_empty());
}

#[test]
fn scratch_rebuild_drops_deleted_directory_subtrees() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("rebuilt.img");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Rebuild(out_path.clone()));

    m.overlay.delete("/dir");
    m.overlay.create_dir("/scratch", 0o040755);
    m.overlay
        .create_file("/scratch/child", b"fresh\n".to_vec(), 0o100644);
    m.overlay.delete("/scratch");

    m.apply_dismount_policy().expect("apply rebuild");
    let rebuilt = open_rebuilt(&out_path);

    assert!(rebuilt.lookup_path("/dir").is_err());
    assert!(rebuilt.lookup_path("/dir/child").is_err());
    assert!(rebuilt.lookup_path("/dir/nested/deep").is_err());
    assert!(rebuilt.lookup_path("/scratch").is_err());
    assert!(rebuilt.lookup_path("/scratch/child").is_err());
    assert!(rebuilt.lookup_path("/hello.txt").is_ok());
    assert!(rebuilt.lookup_path("/other/child").is_ok());
}

#[test]
fn scratch_rebuild_keeps_a_recreated_child_and_drops_the_old_subtree() {
    let img = build_delete_image();
    let tf = write_tempimg(&img);
    let out_dir = tempfile::tempdir().expect("tempdir");
    let out_path = out_dir.path().join("rebuilt.img");
    let m = Mount::open_direct(tf.path())
        .expect("open")
        .with_dismount_policy(DismountPolicy::Rebuild(out_path.clone()));

    m.overlay.delete("/dir");
    m.overlay
        .create_file("/dir/child", b"fresh child\n".to_vec(), 0o100644);

    m.apply_dismount_policy().expect("apply rebuild");
    let rebuilt = open_rebuilt(&out_path);

    let child = rebuilt
        .lookup_path("/dir/child")
        .expect("rebuilt recreated child");
    let mut buf = vec![0u8; child.size as usize];
    rebuilt
        .read_file(&child, 0, &mut buf)
        .expect("read recreated child");
    assert_eq!(buf, b"fresh child\n".to_vec());
    assert!(rebuilt.lookup_path("/dir/nested").is_err());
    assert!(rebuilt.lookup_path("/dir/nested/deep").is_err());
    assert!(rebuilt.lookup_path("/other/child").is_ok());
}
