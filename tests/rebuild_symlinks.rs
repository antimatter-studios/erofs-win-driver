//! A rebuild keeps the symlinks the underlay carries.
//!
//! `--scratch-rebuild` walks the merged tree and writes a new EROFS
//! image. A symlink in the underlay was silently skipped, so the
//! rebuild reported success and wrote an image with every symlink gone.
//! These build images with `fs_erofs::mkfs`, rebuild them with no
//! overlay changes, and open the result to check the links are still
//! there, with their targets and modes.

use std::collections::BTreeMap;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;

use erofs_win_driver::mount::rebuild_image;
use erofs_win_driver::overlay::Overlay;
use fs_core::BlockRead;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use fs_erofs::Filesystem;

const ROOT_LINK_MODE: u16 = 0o120777;
const NESTED_LINK_MODE: u16 = 0o120700;

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn symlink(target: &str, mode: u16) -> Node<'static> {
    Node::Symlink {
        mode,
        target: target.to_string(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn image() -> Vec<u8> {
    let mut sub = BTreeMap::new();
    sub.insert("rel".to_string(), symlink("../hello.bin", NESTED_LINK_MODE));
    let mut root = BTreeMap::new();
    root.insert("hello.txt".to_string(), file(b"hello erofs\n"));
    root.insert("link".to_string(), symlink("target-marker.txt", ROOT_LINK_MODE));
    root.insert(
        "sub".to_string(),
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: sub,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
    );
    build_image(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
    )
    .expect("build the image")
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

/// A no-change rebuild keeps every symlink, with its target and mode.
#[test]
fn a_no_change_rebuild_keeps_symlinks() {
    let img = image();
    let tf = write_tempfile(&img);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    rebuild_image(&fs, &Overlay::new(), out.path()).expect("rebuild the image");

    let rebuilt = std::fs::read(out.path()).expect("read the rebuilt image");
    let rebuilt = open_bytes(rebuilt);

    let link = rebuilt
        .lookup_path("/link")
        .expect("the rebuilt image still has /link");
    assert!(link.is_symlink(), "/link is still a symlink");
    assert_eq!(
        rebuilt
            .read_symlink_target(&link)
            .expect("read the rebuilt /link target"),
        b"target-marker.txt",
    );
    assert_eq!(link.mode, ROOT_LINK_MODE, "/link keeps its mode");

    let rel = rebuilt
        .lookup_path("/sub/rel")
        .expect("the rebuilt image still has /sub/rel");
    assert!(rel.is_symlink(), "/sub/rel is still a symlink");
    assert_eq!(
        rebuilt
            .read_symlink_target(&rel)
            .expect("read the rebuilt /sub/rel target"),
        b"../hello.bin",
    );
    assert_eq!(
        rel.mode, NESTED_LINK_MODE,
        "/sub/rel keeps its mode"
    );
}

/// A symlink target that is not UTF-8 fails the rebuild, naming the
/// path, rather than dropping the symlink and reporting success.
#[test]
fn a_rebuild_rejects_a_non_utf8_symlink_target() {
    let mut img = image();
    // The target text is stored verbatim in the image; turn one byte
    // into an invalid UTF-8 byte.
    let needle = b"target-marker.txt";
    let positions: Vec<usize> = img
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i))
        .collect();
    assert_eq!(positions.len(), 1, "one /link target in the image");
    let pos = positions[0];
    img[pos] = 0xFF;

    let tf = write_tempfile(&img);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    let err = match rebuild_image(&fs, &Overlay::new(), out.path()) {
        Ok(()) => panic!("a non-UTF-8 symlink target was dropped and the rebuild reported success"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("/link"),
        "the error names the path, got: {err}"
    );
}

/// A symlink whose target cannot be read fails the rebuild, naming the
/// path, rather than being left out of the new image.
#[test]
fn a_rebuild_fails_when_a_symlink_target_cannot_be_read() {
    // A target longer than an inline tail so it lives in its own block: with
    // the inode it is more than the 4096 bytes of one.
    let target = "t".repeat(4090);
    let mut root = BTreeMap::new();
    root.insert(
        "long-link".to_string(),
        symlink(&target, ROOT_LINK_MODE),
    );
    let img = build_image(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: root,
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
    )
    .expect("build the image with a long symlink");
    let pos = img
        .windows(target.len())
        .position(|w| w == target.as_bytes())
        .expect("the long symlink target is in the image");
    let dev = Arc::new(FailingRangeDevice {
        bytes: img,
        fail: pos as u64..(pos + 1) as u64,
    });
    let fs = Filesystem::open_with_cache(dev.clone() as Arc<dyn BlockRead>, 0)
        .expect("open the image");
    // The symlink's inode is readable; only its target is not.
    let link = fs
        .lookup_path("/long-link")
        .expect("look up /long-link");
    assert!(link.is_symlink());
    let out = tempfile::NamedTempFile::new().expect("out tempfile");

    let err = match rebuild_image(&fs, &Overlay::new(), out.path()) {
        Ok(()) => panic!("a symlink whose target could not be read was dropped and the rebuild reported success"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("/long-link"),
        "the error names the path, got: {err}"
    );
}

struct FailingRangeDevice {
    bytes: Vec<u8>,
    fail: Range<u64>,
}

impl BlockRead for FailingRangeDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let end = offset + buf.len() as u64;
        if offset < self.fail.end && self.fail.start < end {
            return Err(fs_core::Error::Io(std::io::Error::other(
                "injected read failure",
            )));
        }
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
