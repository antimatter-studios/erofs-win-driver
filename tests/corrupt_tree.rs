//! A corrupt underlay tree is an error, not a crash or an out-of-memory.
//!
//! The mount helper runs as SYSTEM. An image can hold a directory that names
//! itself (or an ancestor), a chain of directories deep enough to exhaust the
//! stack, a tree with far too many entries, or a sparse inode claiming far
//! more bytes than the process can hold. Rename and rebuild walk the merged
//! tree recursively and used to follow a cycle forever, recurse without a
//! depth bound, and load every file whole with no total cap.
//!
//! Each test here builds a real EROFS image (patching only the dirent for the
//! cycle), opens it, and asserts that the operation returns a clean error.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::{rebuild_image, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
use tempfile::NamedTempFile;

const BLOCK: usize = 4096;
/// Deeper than the driver's tree cap.
const DEEP: usize = 180;
/// Larger than the driver's whole-read cap (64 MiB).
const SPARSE_CHUNKS: usize = 65;

fn dir(entries: BTreeMap<String, Node>) -> Node {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries,
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn on_disk(image: &[u8]) -> NamedTempFile {
    let mut tf = NamedTempFile::new().expect("tempfile");
    tf.write_all(image).expect("write the image");
    tf.flush().expect("flush the image");
    tf
}

/// Patch the NID of the dirent called `name` in whichever directory block
/// holds it. Directory blocks are at least one block, so scanning block-wise
/// and validating each candidate with the crate's own dirent reader finds
/// the right one.
fn patch_dirent_nid(image: &mut [u8], name: &[u8], new_nid: u64) {
    for start in (0..image.len().saturating_sub(BLOCK) + 1).step_by(BLOCK) {
        let block = &image[start..start + BLOCK];
        let Ok(entries) = fs_erofs::dir::iter_block(block) else {
            continue;
        };
        if !entries.iter().any(|e| e.name == name) {
            continue;
        }
        let count = entries.len();
        for i in 0..count {
            let off = i * 12;
            let nameoff = u16::from_le_bytes(block[off + 8..off + 10].try_into().unwrap()) as usize;
            let next = if i + 1 < count {
                let next_off = (i + 1) * 12;
                u16::from_le_bytes(block[next_off + 8..next_off + 10].try_into().unwrap()) as usize
            } else {
                let mut end = nameoff;
                while end < block.len() && block[end] != 0 {
                    end += 1;
                }
                end
            };
            if &block[nameoff..next] == name {
                let at = start + off;
                image[at..at + 8].copy_from_slice(&new_nid.to_le_bytes());
                return;
            }
        }
    }
    panic!("no dirent named {:?}", String::from_utf8_lossy(name));
}

/// The root holds `/src` and `/d`, and `/d/loop` has been rewritten to point
/// back at `/d`'s own inode.
fn cyclic_image() -> NamedTempFile {
    // Enough siblings force `/d`'s directory data into ordinary blocks rather
    // than inline after the inode, so its dirent can be found block-wise.
    let mut entries = BTreeMap::from([("loop".to_string(), dir(BTreeMap::new()))]);
    for i in 0..300 {
        entries.insert(format!("z{i:03}"), file(b""));
    }
    let d = dir(entries);
    let root = dir(BTreeMap::from([
        ("src".to_string(), file(b"source")),
        ("d".to_string(), d),
    ]));
    let mut image = build_image(root, 12).expect("build the image");
    let intact = on_disk(&image);
    let mount = Mount::open(intact.path(), None).expect("open the intact image");
    let d_nid = mount.fs.lookup_path("/d").expect("look up /d").nid;
    drop(mount);
    patch_dirent_nid(&mut image, b"loop", d_nid);
    on_disk(&image)
}

#[test]
fn a_directory_cycle_is_refused_by_rename() {
    let image = cyclic_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    let err = mount
        .rename_path("/d", "/moved", false)
        .expect_err("a cyclic directory was staged as a finite tree");
    assert!(!err.is_empty());
}

#[test]
fn a_directory_cycle_is_refused_by_rebuild() {
    let image = cyclic_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    let out = tempfile::tempdir().expect("tempdir");
    let path = out.path().join("rebuilt.erofs");
    let err = rebuild_image(&mount.fs, &mount.overlay, &path)
        .expect_err("a cyclic directory was rebuilt");
    assert!(format!("{err:#}").contains("corrupt"), "{err:#}");
    assert!(!path.exists(), "a failed rebuild left an image");
}

#[test]
fn a_directory_cycle_is_refused_when_tombstoning_the_destination() {
    let image = cyclic_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    mount
        .rename_path("/src", "/d", true)
        .expect_err("a cyclic destination directory was tombstoned");
}

/// An image whose `/d/d/d/...` chain is `DEEP` directories deep.
fn deep_image() -> NamedTempFile {
    let mut node = dir(BTreeMap::new());
    for _ in 0..DEEP {
        node = dir(BTreeMap::from([("d".to_string(), node)]));
    }
    // Make `/d` the top of the chain.
    let root = dir(BTreeMap::from([("d".to_string(), node)]));
    on_disk(&build_image(root, 12).expect("build the image"))
}

#[test]
fn a_deep_directory_chain_is_refused_by_rename() {
    let image = deep_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    mount
        .rename_path("/d", "/moved", false)
        .expect_err("an unbounded deep tree was staged");
}

#[test]
fn a_deep_directory_chain_is_refused_by_rebuild() {
    let image = deep_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    let out = tempfile::tempdir().expect("tempdir");
    let path = out.path().join("rebuilt.erofs");
    let err = rebuild_image(&mount.fs, &mount.overlay, &path)
        .expect_err("an unbounded deep tree was rebuilt");
    assert!(format!("{err:#}").contains("corrupt"), "{err:#}");
    assert!(!path.exists(), "a failed rebuild left an image");
}

/// A sparse file just over the whole-read limit, inside `/d`.
fn sparse_image() -> NamedTempFile {
    let sparse = Node::ChunkedFile {
        mode: DEFAULT_FILE_MODE,
        chunk_bits: 8,
        chunks: vec![None; SPARSE_CHUNKS],
        use_indexed_format: true,
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let root = dir(BTreeMap::from([(
        "d".to_string(),
        dir(BTreeMap::from([("big".to_string(), sparse)])),
    )]));
    on_disk(&build_image(root, 12).expect("build the image"))
}

#[test]
fn a_sparse_file_over_the_limit_is_refused_instead_of_allocated() {
    let image = sparse_image();
    let mount = Mount::open(image.path(), None).expect("open the image");
    assert!(mount.read_path("/d/big").is_err());
    assert!(mount.write_path("/d/big", 0, b"x").is_err());
    assert!(mount.rename_path("/d/big", "/moved", false).is_err());
    assert!(mount.rename_path("/d", "/moved", false).is_err());
    let out = tempfile::tempdir().expect("tempdir");
    let path = out.path().join("rebuilt.erofs");
    let err = rebuild_image(&mount.fs, &mount.overlay, &path)
        .expect_err("an over-limit sparse file was rebuilt");
    assert!(format!("{err:#}").contains("corrupt") || format!("{err:#}").contains("limit"));
    assert!(!path.exists(), "a failed rebuild left an image");
}
