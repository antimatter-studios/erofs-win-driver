//! A rebuild keeps the inode metadata the underlay and overlay carry.
//!
//! `--scratch-rebuild` walks the merged tree and writes a new EROFS
//! image. Every node used to be emitted with the default mode,
//! zero ownership and timestamps, and no xattrs, so a no-change
//! rebuild discarded permissions, owners, times, ACLs, SELinux labels
//! and custom-prefix xattrs. These tests build images with
//! non-default metadata, rebuild them, and read the values back.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use erofs_win_driver::mount::rebuild_image;
use erofs_win_driver::overlay::{Overlay, OverlayLookup};
use fs_core::BlockRead;
use fs_erofs::mkfs::{
    build_image_with, encode_posix_acl, BuildOptions, Node, NodeMeta, XattrSpec, DEFAULT_DIR_MODE,
    DEFAULT_FILE_MODE,
};
use fs_erofs::xattr::{ns, XattrLongPrefix, EROFS_XATTR_LONG_PREFIX};
use fs_erofs::Filesystem;

struct MemDevice {
    bytes: Vec<u8>,
}

impl BlockRead for MemDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let start = offset as usize;
        let end = start + buf.len();
        if end > self.bytes.len() {
            return Err(fs_core::Error::Io(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        buf.copy_from_slice(&self.bytes[start..end]);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }
}

fn open_bytes(bytes: Vec<u8>) -> Filesystem {
    let dev: Arc<dyn BlockRead> = Arc::new(MemDevice { bytes });
    Filesystem::open(dev).expect("open the image")
}

fn write_tempfile(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(bytes).expect("write");
    tf.flush().expect("flush");
    tf
}

fn open_underlay(bytes: &[u8]) -> (tempfile::NamedTempFile, Filesystem) {
    let tf = write_tempfile(bytes);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");
    (tf, fs)
}

fn xattrs_map(fs: &Filesystem, path: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let inode = fs.lookup_path(path).expect("lookup path");
    fs.xattrs(&inode)
        .expect("read xattrs")
        .into_iter()
        .collect()
}

const SELINUX: &[u8] = b"system_u:object_r:vendor_file:s0";

fn xattrs(entries: &[(&str, u8, &[u8], &[u8])]) -> Vec<XattrSpec> {
    entries
        .iter()
        .map(|(_, index, name, value)| XattrSpec::new(*index, *name, *value))
        .collect()
}

fn expected_xattrs(entries: &[(&str, u8, &[u8], &[u8])]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut map = BTreeMap::new();
    for (full, _, _, value) in entries {
        map.insert(full.as_bytes().to_vec(), value.to_vec());
    }
    map
}

fn metadata_image() -> Vec<u8> {
    let options = BuildOptions {
        xattr_prefixes: vec![XattrLongPrefix {
            base_index: ns::USER,
            infix: b"dataitem".to_vec(),
        }],
        ..BuildOptions::default()
    };

    let selinux = (
        "security.selinux",
        ns::SECURITY,
        b"selinux".as_slice(),
        SELINUX,
    );
    let custom = (
        "user.dataitem.thing",
        EROFS_XATTR_LONG_PREFIX,
        b".thing".as_slice(),
        b"custom-value".as_slice(),
    );
    let acl_file = encode_posix_acl(&[(0x01, 6, 0), (0x04, 4, 0), (0x20, 4, 0)]);
    let acl_dir = encode_posix_acl(&[(0x01, 7, 0), (0x04, 5, 0), (0x20, 0, 0)]);
    let acl_link = encode_posix_acl(&[(0x01, 6, 0), (0x04, 7, 0), (0x20, 5, 0)]);

    let root_xattrs = xattrs(&[
        selinux,
        custom,
        (
            "system.posix_acl_access",
            ns::POSIX_ACL_ACCESS,
            b"",
            acl_dir.as_slice(),
        ),
    ]);
    let file_xattrs = xattrs(&[
        ("user.inline", ns::USER, b"inline", b"inline-value"),
        custom,
        selinux,
        (
            "system.posix_acl_access",
            ns::POSIX_ACL_ACCESS,
            b"",
            acl_file.as_slice(),
        ),
    ]);
    let dir_xattrs = xattrs(&[
        selinux,
        custom,
        (
            "system.posix_acl_default",
            ns::POSIX_ACL_DEFAULT,
            b"",
            acl_dir.as_slice(),
        ),
    ]);
    let link_xattrs = xattrs(&[
        selinux,
        ("user.link", ns::USER, b"link", b"link-value"),
        (
            "system.posix_acl_access",
            ns::POSIX_ACL_ACCESS,
            b"",
            acl_link.as_slice(),
        ),
    ]);

    let mut dir_entries = BTreeMap::new();
    dir_entries.insert(
        "link".to_string(),
        Node::Symlink {
            mode: 0o120755,
            target: "../file.bin".to_string(),
            meta: NodeMeta {
                uid: 1003,
                gid: 103,
                mtime: 1_700_000_004,
                mtime_nsec: 456_789_123,
            },
            xattrs: link_xattrs,
        },
    );

    let mut root_entries = BTreeMap::new();
    root_entries.insert(
        "file.bin".to_string(),
        Node::File {
            mode: 0o100640,
            data: b"metadata payload\n".to_vec(),
            meta: NodeMeta {
                uid: 1001,
                gid: 101,
                mtime: 1_700_000_002,
                mtime_nsec: 234_567_891,
            },
            xattrs: file_xattrs,
        },
    );
    root_entries.insert(
        "dir".to_string(),
        Node::Dir {
            mode: 0o040710,
            entries: dir_entries,
            meta: NodeMeta {
                uid: 1002,
                gid: 102,
                mtime: 1_700_000_003,
                mtime_nsec: 345_678_912,
            },
            xattrs: dir_xattrs,
        },
    );

    build_image_with(
        Node::Dir {
            mode: 0o040750,
            entries: root_entries,
            meta: NodeMeta {
                uid: 1000,
                gid: 100,
                mtime: 1_700_000_001,
                mtime_nsec: 123_456_789,
            },
            xattrs: root_xattrs,
        },
        12,
        options,
    )
    .expect("build the metadata image")
}

struct Expected {
    path: &'static str,
    mode: u16,
    uid: u32,
    gid: u32,
    mtime: u64,
    nsec: u32,
}

type ExpectedNode = (Expected, BTreeMap<Vec<u8>, Vec<u8>>);

fn expected_nodes(acl_dir: &[u8], acl_file: &[u8], acl_link: &[u8]) -> Vec<ExpectedNode> {
    let selinux = ("security.selinux", 0, b"".as_slice(), SELINUX);
    let custom = (
        "user.dataitem.thing",
        0,
        b"".as_slice(),
        b"custom-value".as_slice(),
    );
    vec![
        (
            Expected {
                path: "/",
                mode: 0o040750,
                uid: 1000,
                gid: 100,
                mtime: 1_700_000_001,
                nsec: 123_456_789,
            },
            expected_xattrs(&[
                selinux,
                custom,
                ("system.posix_acl_access", 0, b"", acl_dir),
            ]),
        ),
        (
            Expected {
                path: "/file.bin",
                mode: 0o100640,
                uid: 1001,
                gid: 101,
                mtime: 1_700_000_002,
                nsec: 234_567_891,
            },
            expected_xattrs(&[
                ("user.inline", 0, b"", b"inline-value"),
                custom,
                selinux,
                ("system.posix_acl_access", 0, b"", acl_file),
            ]),
        ),
        (
            Expected {
                path: "/dir",
                mode: 0o040710,
                uid: 1002,
                gid: 102,
                mtime: 1_700_000_003,
                nsec: 345_678_912,
            },
            expected_xattrs(&[
                selinux,
                custom,
                ("system.posix_acl_default", 0, b"", acl_dir),
            ]),
        ),
        (
            Expected {
                path: "/dir/link",
                mode: 0o120755,
                uid: 1003,
                gid: 103,
                mtime: 1_700_000_004,
                nsec: 456_789_123,
            },
            expected_xattrs(&[
                selinux,
                ("user.link", 0, b"", b"link-value"),
                ("system.posix_acl_access", 0, b"", acl_link),
            ]),
        ),
    ]
}

/// A no-change rebuild keeps an underlay inode's mode, uid, gid, mtime,
/// mtime_nsec and xattrs (inline, shared, custom-prefix and ACL) for
/// directories, regular files and symlinks.
#[test]
fn a_no_change_rebuild_keeps_underlay_metadata() {
    let img = metadata_image();
    let (_tf, fs) = open_underlay(&img);
    let out = tempfile::NamedTempFile::new().expect("out tempfile");
    rebuild_image(&fs, &Overlay::new(), out.path()).expect("rebuild the image");
    let rebuilt = open_bytes(std::fs::read(out.path()).expect("read rebuilt image"));

    let acl_dir = encode_posix_acl(&[(0x01, 7, 0), (0x04, 5, 0), (0x20, 0, 0)]);
    let acl_file = encode_posix_acl(&[(0x01, 6, 0), (0x04, 4, 0), (0x20, 4, 0)]);
    let acl_link = encode_posix_acl(&[(0x01, 6, 0), (0x04, 7, 0), (0x20, 5, 0)]);

    for (expected, xattrs) in expected_nodes(&acl_dir, &acl_file, &acl_link) {
        let inode = rebuilt
            .lookup_path(expected.path)
            .unwrap_or_else(|e| panic!("rebuilt image is missing {}: {e}", expected.path));
        assert_eq!(
            inode.mode, expected.mode,
            "{} keeps its mode",
            expected.path
        );
        assert_eq!(inode.uid, expected.uid, "{} keeps its uid", expected.path);
        assert_eq!(inode.gid, expected.gid, "{} keeps its gid", expected.path);
        assert_eq!(
            inode.mtime, expected.mtime,
            "{} keeps its mtime",
            expected.path
        );
        assert_eq!(
            inode.mtime_nsec, expected.nsec,
            "{} keeps its mtime_nsec",
            expected.path
        );
        assert_eq!(
            xattrs_map(&rebuilt, expected.path),
            xattrs,
            "{} keeps its xattrs",
            expected.path
        );
    }
    let link = rebuilt.lookup_path("/dir/link").expect("lookup /dir/link");
    assert_eq!(
        rebuilt.read_symlink_target(&link).expect("read target"),
        b"../file.bin"
    );
    assert_eq!(
        rebuilt.xattr_prefix_dict().expect("read prefix dict"),
        &[XattrLongPrefix {
            base_index: ns::USER,
            infix: b"dataitem".to_vec(),
        }],
        "the custom xattr prefix dictionary is preserved",
    );
}

fn small_underlay() -> Vec<u8> {
    let mut root = BTreeMap::new();
    root.insert(
        "existing.txt".to_string(),
        Node::File {
            mode: DEFAULT_FILE_MODE,
            data: b"before\n".to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    build_image_with(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
        BuildOptions::default(),
    )
    .expect("build the underlay")
}

fn stored_mode_mtime(overlay: &Overlay, path: &str) -> (u16, u64) {
    match overlay.lookup(path) {
        OverlayLookup::Hit(entry) => (entry.mode(), entry.mtime()),
        other => panic!("{path} is not in the overlay: {other:?}"),
    }
}

/// An overlay-created and overlay-modified entry keeps its stored mode
/// and mtime in the rebuilt image, and overlay-created directories do too.
#[test]
fn a_rebuild_keeps_overlay_entry_mode_and_mtime() {
    let (_tf, fs) = open_underlay(&small_underlay());
    let overlay = Overlay::new();
    overlay.create_file("/created.txt", b"created\n".to_vec(), 0o100751);
    overlay.write_file("/existing.txt", b"modified\n".to_vec(), 0o100600);
    overlay.create_dir("/newdir", 0o040711);
    overlay.create_file("/newdir/child.txt", b"child\n".to_vec(), 0o100700);

    let created = stored_mode_mtime(&overlay, "/created.txt");
    let modified = stored_mode_mtime(&overlay, "/existing.txt");
    let newdir = stored_mode_mtime(&overlay, "/newdir");
    let child = stored_mode_mtime(&overlay, "/newdir/child.txt");

    let out = tempfile::NamedTempFile::new().expect("out tempfile");
    rebuild_image(&fs, &overlay, out.path()).expect("rebuild the image");
    let rebuilt = open_bytes(std::fs::read(out.path()).expect("read rebuilt image"));

    for (path, (mode, mtime)) in [
        ("/created.txt", created),
        ("/existing.txt", modified),
        ("/newdir", newdir),
        ("/newdir/child.txt", child),
    ] {
        let inode = rebuilt
            .lookup_path(path)
            .unwrap_or_else(|e| panic!("rebuilt image is missing {path}: {e}"));
        assert_eq!(inode.mode, mode, "{path} keeps its overlay mode");
        assert_eq!(inode.mtime, mtime, "{path} keeps its overlay mtime");
    }

    let created_inode = rebuilt.lookup_path("/created.txt").expect("created");
    let mut buf = vec![0u8; created_inode.size as usize];
    rebuilt
        .read_file(&created_inode, 0, &mut buf)
        .expect("read created");
    assert_eq!(buf, b"created\n");
    let modified_inode = rebuilt.lookup_path("/existing.txt").expect("modified");
    let mut buf = vec![0u8; modified_inode.size as usize];
    rebuilt
        .read_file(&modified_inode, 0, &mut buf)
        .expect("read modified");
    assert_eq!(buf, b"modified\n");
}

/// Metadata that cannot be represented -- here an xattr in the raw
/// namespace, whose full name has no known prefix -- fails the rebuild
/// naming the path instead of being silently dropped or defaulted.
#[test]
fn a_rebuild_fails_naming_the_path_for_an_unrepresentable_xattr() {
    let mut root = BTreeMap::new();
    root.insert(
        "bad.txt".to_string(),
        Node::File {
            mode: DEFAULT_FILE_MODE,
            data: b"bad xattr\n".to_vec(),
            meta: NodeMeta::default(),
            xattrs: vec![XattrSpec::new(0, b"raw-only-marker", b"raw-value")],
        },
    );
    let img = build_image_with(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
        BuildOptions::default(),
    )
    .expect("build the image with a raw-namespace xattr");
    let (_tf, fs) = open_underlay(&img);
    let inode = fs.lookup_path("/bad.txt").expect("lookup /bad.txt");
    let attrs = fs.xattrs(&inode).expect("read raw xattr");
    assert_eq!(attrs.len(), 1);
    assert_eq!(attrs[0].0, b"raw-only-marker");
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    let err = match rebuild_image(&fs, &Overlay::new(), out.path()) {
        Ok(()) => panic!("an unrepresentable xattr was accepted and the rebuild reported success"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("/bad.txt"),
        "the error names the path, got: {err}"
    );
}
