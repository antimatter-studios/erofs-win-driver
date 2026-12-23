//! Looking at a staged file does not copy its content.
//!
//! `Overlay::lookup` used to hand out a clone of the whole entry, so every
//! stat, open and read of a staged file allocated its size again, and the
//! process ended, with every staged change, when memory had no room for
//! that (#113).
//!
//! The allocator here records the largest request a thread makes, and can
//! refuse large ones on that thread alone, so nothing needs a large file or a
//! machine short of memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write;
use std::process::Command;

use erofs_win_driver::mount::{rebuild_image, Mount};
use erofs_win_driver::overlay::{Overlay, OverlayEntry, OverlayLookup};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE};
use tempfile::NamedTempFile;

/// The system allocator, recording and optionally refusing per thread.
struct Watching;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    static REFUSE_FROM: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// Record a request, and say whether it is granted.
fn granted(size: usize) -> bool {
    let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(size)));
    REFUSE_FROM.try_with(|from| size < from.get()).unwrap_or(true)
}

unsafe impl GlobalAlloc for Watching {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if granted(layout.size()) {
            System.alloc(layout)
        } else {
            std::ptr::null_mut()
        }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if granted(layout.size()) {
            System.alloc_zeroed(layout)
        } else {
            std::ptr::null_mut()
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if granted(new_size) {
            System.realloc(ptr, layout, new_size)
        } else {
            std::ptr::null_mut()
        }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Watching = Watching;

/// The staged file's size.
const STAGED: usize = 4 << 20;
/// Far more than a lookup needs for itself, far less than the content.
const MODEST: usize = 64 << 10;
const MODE: u16 = 0o100644;
const PATH: &str = "/staged.bin";

/// The largest single request `body` makes on this thread.
fn largest_request<T>(body: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.with(|largest| largest.set(0));
    let result = body();
    (result, LARGEST.with(Cell::get))
}

/// Run `body` with every request of the staged file's size or more refused.
fn without_room_for_a_copy<T>(body: impl FnOnce() -> T) -> T {
    REFUSE_FROM.with(|from| from.set(STAGED));
    let result = body();
    REFUSE_FROM.with(|from| from.set(usize::MAX));
    result
}

/// Run `body`, which may end the process, in a child running only test `name`.
fn in_a_child(name: &str, body: impl FnOnce()) {
    const CHILD: &str = "STAGED_CONTENT_CHILD";
    if std::env::var_os(CHILD).is_some_and(|child| child == name) {
        return body();
    }
    let output = Command::new(std::env::current_exe().expect("this test's path"))
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .output()
        .expect("run the child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name}: the child ended with {}\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A mount of an empty image with [`PATH`] staged. The image file is returned
/// so that it outlives the mount.
fn mount_with_staged_file() -> (Mount, NamedTempFile) {
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::new(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let mut image = NamedTempFile::new().expect("tempfile");
    image
        .write_all(&build_image(root, 12).expect("build the image"))
        .expect("write the image");
    image.flush().expect("flush the image");
    let mount = Mount::open(image.path(), None).expect("open the image");
    mount.overlay.create_file(PATH, vec![7; STAGED], MODE);
    (mount, image)
}

/// The staged file is there and is as it was staged.
fn assert_still_staged(overlay: &Overlay) {
    let OverlayLookup::Hit(entry) = overlay.lookup(PATH) else {
        panic!("the staged file is gone");
    };
    let content = entry.content().expect("a file has content");
    assert_eq!(content.len(), STAGED);
    assert!(content.iter().all(|&byte| byte == 7));
}

#[test]
fn a_lookup_does_not_copy_the_content() {
    let overlay = Overlay::new();
    overlay.create_file("/created", vec![7; STAGED], MODE);
    overlay.write_file("/modified", vec![7; STAGED], MODE);
    for path in ["/created", "/modified"] {
        let (found, largest) = largest_request(|| overlay.lookup(path));
        let OverlayLookup::Hit(entry) = found else {
            panic!("{path} is not staged");
        };
        assert_eq!(entry.content().map(<[u8]>::len), Some(STAGED));
        assert!(largest < MODEST, "looking up {path} asked for {largest} bytes");
    }
}

#[test]
fn a_directory_listing_does_not_copy_the_content() {
    let overlay = Overlay::new();
    overlay.create_file(PATH, vec![7; STAGED], MODE);
    let (listed, largest) = largest_request(|| overlay.iter_dir("/"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.content().map(<[u8]>::len), Some(STAGED));
    assert!(largest < MODEST, "listing asked for {largest} bytes");
}

#[test]
fn a_rename_does_not_copy_the_content() {
    let (mount, _image) = mount_with_staged_file();
    let (renamed, largest) = largest_request(|| mount.rename_path(PATH, "/moved.bin", false));
    renamed.expect("rename the staged file");
    assert!(largest < MODEST, "renaming asked for {largest} bytes");
    let moved = mount.read_path("/moved.bin").expect("read the moved file");
    assert_eq!(moved.len(), STAGED);
}

#[test]
fn a_lookup_needs_no_room_for_a_copy() {
    in_a_child("a_lookup_needs_no_room_for_a_copy", || {
        let (mount, _image) = mount_with_staged_file();
        without_room_for_a_copy(|| mount.overlay.lookup(PATH));
        without_room_for_a_copy(|| mount.security_by_name_path(PATH)).expect("its attributes");
        assert_still_staged(&mount.overlay);
    });
}

#[test]
fn a_read_with_no_room_for_its_copy_is_an_error() {
    in_a_child("a_read_with_no_room_for_its_copy_is_an_error", || {
        let (mount, _image) = mount_with_staged_file();
        let read = without_room_for_a_copy(|| mount.read_path(PATH));
        assert!(read.is_err());
        assert_still_staged(&mount.overlay);
    });
}

#[test]
fn a_write_with_no_room_for_its_copy_is_an_error() {
    in_a_child("a_write_with_no_room_for_its_copy_is_an_error", || {
        let (mount, _image) = mount_with_staged_file();
        let written = without_room_for_a_copy(|| mount.write_path(PATH, 0, b"new"));
        assert!(written.is_err());
        assert_still_staged(&mount.overlay);
    });
}

#[test]
fn a_resize_with_no_room_for_its_copy_is_an_error() {
    in_a_child("a_resize_with_no_room_for_its_copy_is_an_error", || {
        let (mount, _image) = mount_with_staged_file();
        let resized = without_room_for_a_copy(|| mount.set_size_path(PATH, 1));
        assert!(resized.is_err());
        assert_still_staged(&mount.overlay);
    });
}

/// A modified file has a rebuild path of its own: its owner and xattrs come
/// from the image.
#[test]
fn a_rebuild_with_no_room_for_a_modified_file_is_an_error() {
    in_a_child("a_rebuild_with_no_room_for_a_modified_file_is_an_error", || {
        let (mount, image) = mount_with_staged_file();
        mount.overlay.clear();
        mount.overlay.write_file(PATH, vec![7; STAGED], MODE);
        let OverlayLookup::Hit(OverlayEntry::Modified { .. }) = mount.overlay.lookup(PATH) else {
            panic!("the staged file is not a modified one");
        };
        let out = image.path().with_extension("rebuilt");
        let rebuilt = without_room_for_a_copy(|| rebuild_image(&mount.fs, &mount.overlay, &out));
        assert!(rebuilt.is_err());
        assert!(!out.exists(), "a failed rebuild left an image");
        assert_still_staged(&mount.overlay);
    });
}

#[test]
fn a_rebuild_with_no_room_for_its_copy_is_an_error() {
    in_a_child("a_rebuild_with_no_room_for_its_copy_is_an_error", || {
        let (mount, image) = mount_with_staged_file();
        let out = image.path().with_extension("rebuilt");
        let rebuilt = without_room_for_a_copy(|| rebuild_image(&mount.fs, &mount.overlay, &out));
        assert!(rebuilt.is_err());
        assert!(!out.exists(), "a failed rebuild left an image");
        assert_still_staged(&mount.overlay);
    });
}
