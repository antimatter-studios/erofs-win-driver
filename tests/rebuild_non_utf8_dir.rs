//! A rebuild must not silently drop directory entries whose names are not UTF-8.
//!
//! `--scratch-rebuild` walks the underlay directory and skips any child name
//! that is not valid UTF-8, reporting success with an image missing the
//! entry. These build an image with a non-UTF-8 child name under `/parent`
//! and assert the rebuild fails naming the parent directory rather than
//! writing an image without it.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use erofs_win_driver::mount::rebuild_image;
use erofs_win_driver::overlay::Overlay;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use fs_erofs::Filesystem;

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn image() -> Vec<u8> {
    let mut parent = BTreeMap::new();
    parent.insert("nonutf8-child-marker".to_string(), file(b"kept\n"));
    parent.insert("sibling.txt".to_string(), file(b"sibling\n"));
    let mut root = BTreeMap::new();
    root.insert(
        "parent".to_string(),
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: parent,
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

fn write_tempfile(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(bytes).expect("write");
    tf.flush().expect("flush");
    tf
}

/// A directory entry name that is not UTF-8 fails the rebuild, naming the
/// parent directory, rather than being dropped from the new image.
#[test]
fn a_rebuild_rejects_a_non_utf8_directory_entry_name() {
    let mut img = image();
    let needle = b"nonutf8-child-marker";
    let positions: Vec<usize> = img
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i))
        .collect();
    assert_eq!(positions.len(), 1, "one child name in the image");
    let pos = positions[0];
    img[pos] = 0xFF;

    let tf = write_tempfile(&img);
    let dev = Arc::new(fs_core::FileDevice::open(tf.path()).expect("open underlay device"));
    let fs = Filesystem::open_with_cache(dev, 0).expect("open underlay image");

    // The image still reads: the mutated name is present, and the sibling
    // with a UTF-8 name is readable.
    let parent = fs.lookup_path("/parent").expect("look up /parent");
    let names: Vec<Vec<u8>> = fs
        .read_dir(&parent)
        .expect("list /parent")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(
        names.iter().any(|n| n == b"\xffonutf8-child-marker"),
        "the non-UTF-8 child name is readable, got {names:?}"
    );
    let sibling = fs
        .lookup_path("/parent/sibling.txt")
        .expect("look up the UTF-8 sibling");
    let mut buf = vec![0u8; sibling.size as usize];
    if !buf.is_empty() {
        fs.read_file(&sibling, 0, &mut buf)
            .expect("read the UTF-8 sibling");
    }
    assert_eq!(buf, b"sibling\n");

    let out = tempfile::NamedTempFile::new().expect("out tempfile");
    let err = match rebuild_image(&fs, &Overlay::new(), out.path()) {
        Ok(()) => {
            panic!("a non-UTF-8 directory entry name was dropped and the rebuild reported success")
        }
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("/parent"),
        "the error names the parent directory, got: {err}"
    );
}
