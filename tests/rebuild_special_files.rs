//! A rebuild keeps special files: device nodes, FIFOs and sockets.
//!
//! `--scratch-rebuild` walks the merged tree and writes a new EROFS
//! image. Underlay inodes that were not directories, regular files or
//! symlinks used to be skipped, so character devices, block devices,
//! FIFOs and sockets disappeared from the rebuilt image while the rebuild
//! reported success.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use erofs_win_driver::mount::rebuild_image;
use erofs_win_driver::overlay::Overlay;
use fs_core::BlockRead;
use fs_erofs::mkfs::{build_image_with, BuildOptions, Node, NodeMeta, XattrSpec, DEFAULT_DIR_MODE};
use fs_erofs::xattr::ns;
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

fn xattrs_map(fs: &Filesystem, path: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let inode = fs.lookup_path(path).expect("lookup path");
    fs.xattrs(&inode)
        .expect("read xattrs")
        .into_iter()
        .collect()
}

/// Encode Linux's "new" 32-bit `dev_t` from its major and minor.
fn encode_rdev(major: u32, minor: u32) -> u32 {
    ((minor & 0xFFF00) << 12) | ((major & 0xFFF) << 8) | (minor & 0xFF)
}

fn special_image() -> Vec<u8> {
    let meta = |uid, gid, mtime, mtime_nsec| NodeMeta {
        uid,
        gid,
        mtime,
        mtime_nsec,
    };
    let mut root_entries = BTreeMap::new();
    root_entries.insert(
        "char-dev".to_string(),
        Node::Device {
            mode: 0o020640,
            rdev: encode_rdev(0xAB, 0x12345),
            meta: meta(2001, 201, 1_700_000_101, 111_111_111),
            xattrs: vec![
                XattrSpec::new(ns::USER, b"kind", b"char"),
                XattrSpec::new(ns::TRUSTED, b"marker", b"char-device"),
            ],
        },
    );
    root_entries.insert(
        "block-dev".to_string(),
        Node::Device {
            mode: 0o060660,
            rdev: encode_rdev(8, 2),
            meta: meta(2002, 202, 1_700_000_102, 222_222_222),
            xattrs: vec![XattrSpec::new(ns::USER, b"kind", b"block")],
        },
    );
    root_entries.insert(
        "fifo".to_string(),
        Node::Special {
            mode: 0o010644,
            meta: meta(2003, 203, 1_700_000_103, 333_333_333),
            xattrs: vec![XattrSpec::new(ns::SECURITY, b"label", b"fifo-label")],
        },
    );
    root_entries.insert(
        "socket".to_string(),
        Node::Special {
            mode: 0o140755,
            meta: meta(2004, 204, 1_700_000_104, 444_444_444),
            xattrs: vec![XattrSpec::new(ns::USER, b"kind", b"socket")],
        },
    );
    build_image_with(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root_entries,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
        BuildOptions::default(),
    )
    .expect("build the special-files image")
}

struct ExpectedSpecial {
    path: &'static str,
    mode: u16,
    uid: u32,
    gid: u32,
    mtime: u64,
    nsec: u32,
    rdev: Option<(u32, u32)>,
    xattrs: &'static [(&'static str, &'static [u8])],
}

/// A no-change rebuild keeps a character device, a block device, a FIFO
/// and a socket, with their types, rdevs, modes and metadata.
#[test]
fn a_no_change_rebuild_keeps_device_nodes_fifos_and_sockets() {
    let img = special_image();
    let tf = write_tempfile(&img);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    rebuild_image(&fs, &Overlay::new(), out.path()).expect("rebuild the image");
    let rebuilt = open_bytes(std::fs::read(out.path()).expect("read rebuilt image"));

    let expected = [
        ExpectedSpecial {
            path: "/char-dev",
            mode: 0o020640,
            uid: 2001,
            gid: 201,
            mtime: 1_700_000_101,
            nsec: 111_111_111,
            rdev: Some((0xAB, 0x12345)),
            xattrs: &[("user.kind", b"char"), ("trusted.marker", b"char-device")],
        },
        ExpectedSpecial {
            path: "/block-dev",
            mode: 0o060660,
            uid: 2002,
            gid: 202,
            mtime: 1_700_000_102,
            nsec: 222_222_222,
            rdev: Some((8, 2)),
            xattrs: &[("user.kind", b"block")],
        },
        ExpectedSpecial {
            path: "/fifo",
            mode: 0o010644,
            uid: 2003,
            gid: 203,
            mtime: 1_700_000_103,
            nsec: 333_333_333,
            rdev: None,
            xattrs: &[("security.label", b"fifo-label")],
        },
        ExpectedSpecial {
            path: "/socket",
            mode: 0o140755,
            uid: 2004,
            gid: 204,
            mtime: 1_700_000_104,
            nsec: 444_444_444,
            rdev: None,
            xattrs: &[("user.kind", b"socket")],
        },
    ];

    for e in expected {
        let inode = rebuilt
            .lookup_path(e.path)
            .unwrap_or_else(|err| panic!("rebuilt image is missing {}: {err}", e.path));
        assert_eq!(inode.mode, e.mode, "{} keeps its mode", e.path);
        match e.path {
            "/char-dev" => assert!(inode.is_chrdev(), "/char-dev stays a character device"),
            "/block-dev" => assert!(inode.is_blkdev(), "/block-dev stays a block device"),
            "/fifo" => assert!(inode.is_fifo(), "/fifo stays a FIFO"),
            "/socket" => assert!(inode.is_sock(), "/socket stays a socket"),
            _ => unreachable!(),
        }
        assert_eq!(inode.rdev(), e.rdev, "{} keeps its rdev", e.path);
        assert_eq!(inode.uid, e.uid, "{} keeps its uid", e.path);
        assert_eq!(inode.gid, e.gid, "{} keeps its gid", e.path);
        assert_eq!(inode.mtime, e.mtime, "{} keeps its mtime", e.path);
        assert_eq!(inode.mtime_nsec, e.nsec, "{} keeps its mtime_nsec", e.path);
        let mut xattrs = BTreeMap::new();
        for (name, value) in e.xattrs {
            xattrs.insert(name.as_bytes().to_vec(), value.to_vec());
        }
        assert_eq!(
            xattrs_map(&rebuilt, e.path),
            xattrs,
            "{} keeps its xattrs",
            e.path
        );
    }
}

/// Metadata on a special file that cannot be represented -- here an xattr
/// in the raw namespace, whose full name has no known prefix -- fails the
/// rebuild naming the path instead of omitting the entry.
#[test]
fn a_rebuild_fails_naming_the_path_for_unrepresentable_special_metadata() {
    let mut root = BTreeMap::new();
    root.insert(
        "bad-fifo".to_string(),
        Node::Special {
            mode: 0o010644,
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
    .expect("build the image with a raw-namespace xattr on a FIFO");
    let tf = write_tempfile(&img);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");
    let inode = fs.lookup_path("/bad-fifo").expect("lookup /bad-fifo");
    let attrs = fs.xattrs(&inode).expect("read raw xattr");
    assert_eq!(attrs.len(), 1);
    assert_eq!(attrs[0].0, b"raw-only-marker");
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    let err = match rebuild_image(&fs, &Overlay::new(), out.path()) {
        Ok(()) => {
            panic!("an unrepresentable special-file xattr was accepted and the rebuild reported success")
        }
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("/bad-fifo"),
        "the error names the path, got: {err}"
    );
}
