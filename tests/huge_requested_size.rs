//! A file size or write offset no buffer can hold is an error, not a panic.
//!
//! The overlay keeps a staged file's whole content in memory, so growing one
//! grows a `Vec` to a size the caller chose (#111). A size `Vec` cannot hold
//! panicked, and one the allocator refuses aborted; either ends the process
//! in a release build, and takes every staged change with it.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::Mount;
use erofs_win_driver::overlay::OverlayLookup;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use tempfile::NamedTempFile;

const CONTENT: &[u8] = b"hello\n";

/// One byte more than any `Vec` can hold; the largest size there is; and a
/// size a 64-bit `Vec` can hold, but larger than any 64-bit address space.
const HUGE: [u64; 3] = [i64::MAX as u64 + 1, u64::MAX, 1 << 62];

/// A mount of an image holding `/underlay`, with `/staged` created in the
/// overlay. The file must outlive the mount.
fn mount() -> (NamedTempFile, Mount) {
    let file = Node::File {
        mode: DEFAULT_FILE_MODE,
        data: CONTENT.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::from([("underlay".to_string(), file)]),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let mut image = NamedTempFile::new().expect("tempfile");
    image
        .write_all(&build_image(root, 12).expect("build the image"))
        .expect("write the image");
    image.flush().expect("flush the image");
    let mount = Mount::open(image.path(), None).expect("open the image");
    mount
        .overlay
        .create_file("/staged", CONTENT.to_vec(), DEFAULT_FILE_MODE);
    (image, mount)
}

/// `operation`, given each huge size, is an error for a staged file and for
/// one only the image holds, and leaves the overlay as it was.
fn assert_refused(operation: impl Fn(&Mount, &str, u64) -> Result<(), &'static str>) {
    let (_image, mount) = mount();
    let staged = mount.overlay.lookup("/staged");
    assert!(matches!(staged, OverlayLookup::Hit(_)));
    for size in HUGE {
        for path in ["/staged", "/underlay"] {
            assert!(
                operation(&mount, path, size).is_err(),
                "{path} accepted {size}"
            );
            assert_eq!(mount.overlay.lookup("/staged"), staged, "{path}, {size}");
            assert_eq!(
                mount.overlay.lookup("/underlay"),
                OverlayLookup::Miss,
                "{path}, {size}"
            );
            assert_eq!(mount.read_path(path).expect("read it back"), CONTENT);
        }
    }
}

#[test]
fn set_size_path_refuses_a_huge_size() {
    assert_refused(|m, path, size| m.set_size_path(path, size));
}

#[test]
fn write_path_refuses_a_huge_offset() {
    assert_refused(|m, path, offset| m.write_path(path, offset, b"x"));
}

#[test]
fn an_ordinary_size_still_grows_and_shrinks_a_file() {
    let (_image, mount) = mount();
    for path in ["/staged", "/underlay"] {
        mount.set_size_path(path, 8).expect("grow");
        assert_eq!(mount.read_path(path).expect("read"), b"hello\n\0\0");
        mount.set_size_path(path, 2).expect("shrink");
        assert_eq!(mount.read_path(path).expect("read"), b"he");
        mount.write_path(path, 4, b"y").expect("write past the end");
        assert_eq!(mount.read_path(path).expect("read"), b"he\0\0y");
    }
}
