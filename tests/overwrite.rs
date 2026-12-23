//! Overwriting an existing file (`CREATE_ALWAYS`, `TRUNCATE_EXISTING`)
//! through `Mount::overwrite_path`, which the WinFsp `overwrite`
//! callback calls.
//!
//! The contract is Windows' own: an overwrite sets the file size to
//! zero, and the caller's `AllocationSize` is space set aside for the
//! file, reported as its allocation and never as its length. What the
//! caller did not ask to change, the file's mode, stays as it was.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::{ntstatus, Mount, WriteMode};
use erofs_win_driver::overlay::OverlayLookup;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_SYMLINK_MODE};

const EXECUTABLE: u16 = 0o100755;
const PRIVATE: u16 = 0o100600;

fn dir(entries: BTreeMap<String, Node>) -> Node {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries,
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

/// `/run.sh` (0755), `/link` -> `run.sh`, and the directory `/sub`.
fn mount() -> (tempfile::NamedTempFile, Mount) {
    let mut root = BTreeMap::new();
    root.insert(
        "run.sh".to_string(),
        Node::File {
            mode: EXECUTABLE,
            data: b"#!/bin/sh\necho hello\n".to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    root.insert(
        "link".to_string(),
        Node::Symlink {
            mode: DEFAULT_SYMLINK_MODE,
            target: "run.sh".to_string(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    root.insert("sub".to_string(), dir(BTreeMap::new()));
    let image = build_image(dir(root), 12).expect("build the image");
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(&image).expect("write");
    tf.flush().expect("flush");
    let m = Mount::open_direct(tf.path()).expect("open");
    (tf, m)
}

fn overlay_mode(m: &Mount, path: &str) -> u16 {
    match m.overlay.lookup(path) {
        OverlayLookup::Hit(entry) => entry.mode(),
        other => panic!("{path} is not in the overlay: {other:?}"),
    }
}

#[test]
fn overwriting_an_underlay_file_keeps_its_mode() {
    let (_tf, m) = mount();
    m.overwrite_path("/run.sh", 0).expect("overwrite");
    assert_eq!(m.read_path("/run.sh").expect("read"), b"");
    assert_eq!(overlay_mode(&m, "/run.sh"), EXECUTABLE);

    m.write_path("/run.sh", 0, b"new\n").expect("write");
    assert_eq!(m.read_path("/run.sh").expect("read"), b"new\n");
    assert_eq!(overlay_mode(&m, "/run.sh"), EXECUTABLE);
}

#[test]
fn overwriting_an_overlay_file_keeps_its_mode() {
    let (_tf, m) = mount();
    m.overlay
        .create_file("/secret", b"old secret".to_vec(), PRIVATE);
    m.overwrite_path("/secret", 0).expect("overwrite");
    assert_eq!(m.read_path("/secret").expect("read"), b"");
    assert_eq!(overlay_mode(&m, "/secret"), PRIVATE);
}

#[test]
fn an_allocation_size_is_reported_and_is_not_the_file_size() {
    let (_tf, m) = mount();
    // Allocation is reported in whole 4 KiB units, as it is elsewhere.
    for (requested, reported) in [(0, 0), (1, 4096), (4096, 4096), (10_000, 12_288)] {
        assert_eq!(
            m.overwrite_path("/run.sh", requested),
            Ok(reported),
            "allocation reported for a request of {requested} bytes"
        );
        assert_eq!(
            m.read_path("/run.sh").expect("read").len(),
            0,
            "an overwritten file is empty whatever its allocation"
        );
        assert_eq!(overlay_mode(&m, "/run.sh"), EXECUTABLE);
    }
}

#[test]
fn an_allocation_size_past_any_memory_does_not_abort_the_mount() {
    let (_tf, m) = mount();
    let reported = m
        .overwrite_path("/run.sh", u64::MAX)
        .expect("the allocation size is a hint");
    assert_eq!(reported % 4096, 0);
    assert!(reported > 0, "the request was dropped");
    assert_eq!(m.read_path("/run.sh").expect("read"), b"");
}

#[test]
fn only_an_existing_regular_file_is_overwritten() {
    let (_tf, m) = mount();
    m.overlay.create_dir("/made", DEFAULT_DIR_MODE);
    m.overlay.create_file("/gone", Vec::new(), PRIVATE);
    m.overlay.delete("/gone");
    for (path, status) in [
        ("/sub", ntstatus::INVALID_DEVICE_REQUEST),
        ("/made", ntstatus::INVALID_DEVICE_REQUEST),
        ("/link", ntstatus::INVALID_DEVICE_REQUEST),
        ("/gone", ntstatus::OBJECT_NAME_NOT_FOUND),
        ("/missing", ntstatus::OBJECT_NAME_NOT_FOUND),
    ] {
        assert_eq!(m.overwrite_path(path, 4096), Err(status), "{path}");
    }
}

#[test]
fn a_read_only_mount_rejects_an_overwrite() {
    let (_tf, m) = mount();
    let m = m.with_write_mode(WriteMode::ReadOnly);
    for path in ["/run.sh", "/sub"] {
        assert_eq!(
            m.overwrite_path(path, 4096),
            Err(ntstatus::MEDIA_WRITE_PROTECTED),
            "{path}"
        );
    }
    assert_eq!(m.overlay.changes_count(), 0);
}
