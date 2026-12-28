//! Open handles target the object they were opened on, not whatever later
//! occupies the original path (#138).
//!
//! The WinFsp adapter is Windows-only, so the portable handle layer it uses
//! is exercised here through `Mount`: rename, recreation, delete-on-close and
//! symlink deletion.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::{ntstatus, Mount};
use fs_erofs::mkfs::{
    build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE, DEFAULT_SYMLINK_MODE,
};

const OLD: &str = "original bytes\n";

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

fn mount() -> (tempfile::NamedTempFile, Mount) {
    let mut root = BTreeMap::new();
    root.insert("a.txt".to_string(), file(OLD.as_bytes()));
    root.insert("target.txt".to_string(), file(b"target data\n"));
    root.insert(
        "link".to_string(),
        Node::Symlink {
            mode: DEFAULT_SYMLINK_MODE,
            target: "target.txt".to_string(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    let image = build_image(dir(root), 12).expect("build the image");
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(&image).expect("write");
    tf.flush().expect("flush");
    let m = Mount::open_direct(tf.path()).expect("open");
    (tf, m)
}

#[test]
fn an_open_handle_follows_rename_and_leaves_the_recreated_path_alone() {
    let (_tf, m) = mount();
    let handle = m.open_handle("/a.txt").expect("open /a.txt");

    m.rename_path("/a.txt", "/b.txt", false).expect("rename");
    m.create_path("/a.txt", false).expect("recreate /a.txt");

    m.handle_write(&handle, 0, b"NEW")
        .expect("write via old handle");
    assert_eq!(m.read_path("/b.txt").unwrap(), b"NEWginal bytes\n");
    assert_eq!(
        m.read_path("/a.txt").unwrap(),
        b"",
        "the recreated path must stay untouched"
    );
}

#[test]
fn a_handle_is_stale_after_its_object_is_deleted_and_the_path_recreated() {
    let (_tf, m) = mount();
    let old = m.open_handle("/a.txt").expect("open /a.txt");
    let deleter = m.open_handle("/a.txt").expect("open second handle");
    m.handle_set_delete(&deleter, true).expect("mark delete");
    m.handle_cleanup(&deleter, true).expect("cleanup delete");
    assert_eq!(m.read_path("/a.txt"), Err("not found"));

    m.create_path("/a.txt", false).expect("recreate /a.txt");
    assert_eq!(
        m.handle_write(&old, 0, b"STALE").unwrap_err(),
        ntstatus::FILE_CLOSED,
        "writing through the handle of the deleted object must fail cleanly"
    );
    assert_eq!(
        m.read_path("/a.txt").unwrap(),
        b"",
        "the recreated object must not receive the stale write"
    );
}

#[test]
fn delete_on_close_deletes_the_renamed_object_and_not_the_old_path() {
    let (_tf, m) = mount();
    let renamed = m.open_handle("/a.txt").expect("open /a.txt");
    m.rename_path("/a.txt", "/b.txt", false).expect("rename");
    m.create_path("/a.txt", false).expect("recreate /a.txt");
    let recreated = m.open_handle("/a.txt").expect("open recreated /a.txt");
    m.handle_write(&recreated, 0, b"KEEP")
        .expect("write recreated path");

    m.handle_set_delete(&renamed, true).expect("mark delete");
    m.handle_cleanup(&renamed, true).expect("cleanup delete");

    assert_eq!(m.read_path("/b.txt"), Err("not found"));
    assert_eq!(
        m.read_path("/a.txt").unwrap(),
        b"KEEP",
        "delete-on-close on the renamed handle must not delete the recreated path"
    );
}

#[test]
fn a_cleanup_delete_disposition_deletes_the_object_without_set_delete() {
    let (_tf, m) = mount();
    let handle = m.open_handle("/a.txt").expect("open /a.txt");
    m.handle_cleanup(&handle, true).expect("cleanup delete");
    assert_eq!(m.read_path("/a.txt"), Err("not found"));
    assert_eq!(m.read_path("/target.txt").unwrap(), b"target data\n");
}

#[test]
fn deleting_a_symlink_handle_removes_only_the_link() {
    let (_tf, m) = mount();
    let link = m.open_handle("/link").expect("open symlink");
    m.handle_set_delete(&link, true).expect("mark delete");
    m.handle_cleanup(&link, true).expect("cleanup delete");

    assert_eq!(m.read_path("/link"), Err("not found"));
    assert_eq!(
        m.read_path("/target.txt").unwrap(),
        b"target data\n",
        "deleting the symlink must leave its target alone"
    );
    let target = m.open_handle("/target.txt").expect("open target");
    m.handle_cleanup(&target, true).expect("delete target");
    assert_eq!(m.read_path("/target.txt"), Err("not found"));
}
