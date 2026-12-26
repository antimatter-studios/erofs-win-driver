//! A corrupt file size is an error, not a panic.
//!
//! A file's size comes from the image, and an extended inode carries 64 bits
//! of it. The driver used to allocate a buffer of that size before reading
//! anything (#107): a size `Vec` cannot hold panicked, which ends the process
//! in a release build, and a smaller one asked for that much memory.
//!
//! A size larger than the image is not corrupt in itself: holes and
//! compression both make one. The last tests here hold that line.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write;
use std::process::Command;

use erofs_win_driver::mount::{rebuild_image, Mount};
use erofs_win_driver::overlay::OverlayLookup;
use fs_erofs::mkfs::{
    build_image, CompressedAlgo, CompressedFileSpec, Node, NodeMeta, DEFAULT_DIR_MODE,
    DEFAULT_FILE_MODE,
};
use tempfile::NamedTempFile;

/// The system allocator, noting the largest request each thread makes.
struct Recording;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(size)));
}

unsafe impl GlobalAlloc for Recording {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Recording = Recording;

/// The most one request may ask for while reading an image of a few blocks.
const MODEST: usize = 16 << 20;

const BLOCK: usize = 4096;
const CONTENT: &[u8] = b"hello\n";
/// Far beyond the image, and small enough that every host grants the request
/// lazily, so a driver that makes it is caught by its size and not by an abort.
const BEYOND_THE_IMAGE: u64 = 1 << 30;

fn meta() -> NodeMeta {
    // A modification time makes the inode extended, with a 64-bit size.
    NodeMeta {
        mtime: 1,
        ..NodeMeta::default()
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

fn file(data: &[u8]) -> Node<'_> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: meta(),
        xattrs: Vec::new(),
    }
}

fn on_disk(image: &[u8]) -> NamedTempFile {
    let mut tf = NamedTempFile::new().expect("tempfile");
    tf.write_all(image).expect("write the image");
    tf.flush().expect("flush the image");
    tf
}

/// An image holding one file, `/d/f`, whose inode says it is `size` bytes.
fn image_with_size(size: u64) -> NamedTempFile {
    let d = dir(BTreeMap::from([("f".to_string(), file(CONTENT))]));
    let mut image =
        build_image(dir(BTreeMap::from([("d".to_string(), d)])), 12).expect("build the image");

    let intact = on_disk(&image);
    let mount = Mount::open(intact.path(), None).expect("open the intact image");
    assert_eq!(mount.read_path("/d/f").expect("read it intact"), CONTENT);
    let nid = mount.fs.lookup_path("/d/f").expect("look up /d/f").nid;

    // The metadata area starts at block 1; the size is at offset 8.
    let inode = BLOCK + nid as usize * 32;
    assert_eq!(image[inode] & 1, 1, "the inode is not an extended one");
    let field = &mut image[inode + 8..inode + 16];
    assert_eq!(field, (CONTENT.len() as u64).to_le_bytes());
    field.copy_from_slice(&size.to_le_bytes());

    let corrupt = on_disk(&image);
    let mount = Mount::open(corrupt.path(), None).expect("open the corrupt image");
    let inode = mount.fs.lookup_path("/d/f").expect("look up /d/f");
    assert_eq!(inode.size, size);
    corrupt
}

/// `operation` on an image whose file claims each corrupt size is an error,
/// asks for no more than a modest amount of memory, and stages nothing.
fn assert_refused<T>(operation: impl Fn(&Mount) -> Result<T, String>) {
    for size in [u64::MAX, BEYOND_THE_IMAGE] {
        let image = image_with_size(size);
        let mount = Mount::open(image.path(), None).expect("open the image");
        LARGEST.set(0);
        let outcome = operation(&mount);
        let largest = LARGEST.get();
        assert!(outcome.is_err(), "a file of {size} bytes was read");
        assert!(
            largest <= MODEST,
            "a size of {size} made the driver ask for {largest} bytes"
        );
        for path in ["/d", "/d/f", "/g"] {
            assert!(
                matches!(mount.overlay.lookup(path), OverlayLookup::Miss),
                "the failed operation left {path} in the overlay"
            );
        }
    }
}

#[test]
fn cat_reports_a_corrupt_size() {
    for size in [u64::MAX, BEYOND_THE_IMAGE] {
        let image = image_with_size(size);
        let out = Command::new(env!("CARGO_BIN_EXE_erofs"))
            .arg("cat")
            .arg(image.path())
            .arg("/d/f")
            .output()
            .expect("run erofs cat");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "size {size}: {stderr}");
        assert!(stderr.contains("read /d/f"), "size {size}: {stderr}");
        assert!(out.stdout.is_empty(), "size {size}: bytes were printed");
    }
}

#[test]
fn read_path_refuses_a_corrupt_size() {
    assert_refused(|m| m.read_path("/d/f").map_err(String::from));
}

#[test]
fn write_path_refuses_a_corrupt_size() {
    assert_refused(|m| m.write_path("/d/f", 0, b"x").map_err(String::from));
}

#[test]
fn set_size_path_refuses_a_corrupt_size() {
    assert_refused(|m| m.set_size_path("/d/f", 3).map_err(String::from));
}

#[test]
fn renaming_the_file_refuses_a_corrupt_size() {
    assert_refused(|m| m.rename_path("/d/f", "/g", false).map_err(String::from));
}

#[test]
fn renaming_its_directory_refuses_a_corrupt_size() {
    assert_refused(|m| m.rename_path("/d", "/g", false).map_err(String::from));
}

#[test]
fn a_rebuild_refuses_a_corrupt_size() {
    let out = tempfile::tempdir().expect("tempdir");
    let path = out.path().join("rebuilt.erofs");
    assert_refused(|m| rebuild_image(&m.fs, &m.overlay, &path).map_err(|e| format!("{e:#}")));
    assert!(!path.exists(), "the failed rebuild left an image");
}

/// Read `/f` back from an image holding only `node`; returns the image length.
fn assert_reads_back(node: Node, want: &[u8]) -> usize {
    let image =
        build_image(dir(BTreeMap::from([("f".to_string(), node)])), 12).expect("build the image");
    let tf = on_disk(&image);
    let mount = Mount::open(tf.path(), None).expect("open the image");
    let got = mount.read_path("/f").expect("read /f");
    assert_eq!(got.len(), want.len());
    assert!(got == want, "the content differs");
    image.len()
}

#[test]
fn a_plain_file_of_several_mebibytes_reads_back() {
    let want: Vec<u8> = (0..(5usize << 20) + 123)
        .map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8)
        .collect();
    assert_reads_back(file(&want), &want);
}

#[test]
fn a_sparse_file_larger_than_its_image_reads_back() {
    // Chunks of 1 MiB: data, forty holes, data.
    let chunk = 1usize << 20;
    let mut chunks = vec![Some(vec![0xA5; chunk])];
    chunks.extend(std::iter::repeat_n(None, 40));
    chunks.push(Some(vec![0x5A; chunk]));
    let mut want = vec![0u8; 42 * chunk];
    want[..chunk].fill(0xA5);
    want[41 * chunk..].fill(0x5A);
    let node = Node::ChunkedFile {
        mode: DEFAULT_FILE_MODE,
        chunk_bits: 8,
        chunks,
        use_indexed_format: true,
        meta: meta(),
        xattrs: Vec::new(),
    };
    let image = assert_reads_back(node, &want);
    assert!(image < want.len(), "the image is not smaller than the file");
}

#[test]
fn a_compressed_file_larger_than_its_image_reads_back() {
    let want: Vec<u8> = (0..(3usize << 20) + 77).map(|i| (i >> 12) as u8).collect();
    let node = Node::CompressedFile(CompressedFileSpec {
        mode: DEFAULT_FILE_MODE,
        data: want.clone(),
        algo: CompressedAlgo::Lz4,
        lclusterbits: 0,
        meta: meta(),
        xattrs: Vec::new(),
        index_format: CompressedFileSpec::default_index_format(),
        ztailpacking: false,
        target_pcluster_blocks: CompressedFileSpec::default_target_pcluster_blocks(),
    });
    let image = assert_reads_back(node, &want);
    assert!(image < want.len(), "the image is not smaller than the file");
}
