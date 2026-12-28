//! Looking at a staged file does not copy its content.
//!
//! `Overlay::lookup` used to hand out a clone of the whole entry, so every
//! stat, open and read of a staged file allocated its size again, and the
//! process ended, with every staged change, when memory had no room for
//! that (#113).
//!
//! Nor does a dismount need room for its whole output, or for a whole file of
//! the image, to save the staged changes (#115).
//!
//! The allocator here records the largest request a thread makes, and can
//! refuse large ones on that thread alone, so nothing needs a large file or a
//! machine short of memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use erofs_win_driver::mount::{rebuild_image, DismountPolicy, Mount};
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
    REFUSE_FROM
        .try_with(|from| size < from.get())
        .unwrap_or(true)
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
    refusing_from(STAGED, body)
}

/// Run `body` with every request of `size` bytes or more refused.
fn refusing_from<T>(size: usize, body: impl FnOnce() -> T) -> T {
    REFUSE_FROM.with(|from| from.set(size));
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
        assert!(
            largest < MODEST,
            "looking up {path} asked for {largest} bytes"
        );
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
    in_a_child(
        "a_rebuild_with_no_room_for_a_modified_file_is_an_error",
        || {
            let (mount, image) = mount_with_staged_file();
            mount.overlay.clear();
            mount.overlay.write_file(PATH, vec![7; STAGED], MODE);
            let OverlayLookup::Hit(OverlayEntry::Modified { .. }) = mount.overlay.lookup(PATH)
            else {
                panic!("the staged file is not a modified one");
            };
            let out = image.path().with_extension("rebuilt");
            let rebuilt =
                without_room_for_a_copy(|| rebuild_image(&mount.fs, &mount.overlay, &out));
            rebuilt.expect("a rebuild streams the staged file without copying it");
            assert!(
                image_has_the_staged_file(&out),
                "the image lacks the staged file"
            );
            assert_still_staged(&mount.overlay);
        },
    );
}

#[test]
fn a_rebuild_with_no_room_for_its_copy_is_an_error() {
    in_a_child("a_rebuild_with_no_room_for_its_copy_is_an_error", || {
        let (mount, image) = mount_with_staged_file();
        let out = image.path().with_extension("rebuilt");
        let rebuilt = without_room_for_a_copy(|| rebuild_image(&mount.fs, &mount.overlay, &out));
        rebuilt.expect("a rebuild streams the staged file without copying it");
        assert!(
            image_has_the_staged_file(&out),
            "the image lacks the staged file"
        );
        assert_still_staged(&mount.overlay);
    });
}

const OLD_OUTPUT: &[u8] = b"an earlier output";

/// Dismount `mount` over an earlier output with every request of `size` bytes
/// or more refused. The output is written, as `is_output` tells, or the
/// dismount is an error and the earlier output is whole.
fn dismount_refusing_from(
    size: usize,
    mount: Mount,
    policy: fn(PathBuf) -> DismountPolicy,
    is_output: fn(&Path) -> bool,
) -> Mount {
    let dir = tempfile::tempdir().expect("a directory for the output");
    let output = dir.path().join("output");
    std::fs::write(&output, OLD_OUTPUT).expect("write the earlier output");
    let mount = mount.with_dismount_policy(policy(output.clone()));
    match refusing_from(size, || mount.apply_dismount_policy()) {
        Ok(()) => assert!(is_output(&output), "success, and the output is wrong"),
        Err(error) => assert!(
            std::fs::read(&output).expect("read the earlier output") == OLD_OUTPUT,
            "a failed dismount damaged the earlier output: {error:#}"
        ),
    }
    let left = std::fs::read_dir(dir.path()).expect("list the directory");
    assert_eq!(left.count(), 1, "the dismount left another file");
    mount
}

/// Whether the image at `path` has the staged file, whole.
fn image_has_the_staged_file(path: &Path) -> bool {
    Mount::open(path, None)
        .is_ok_and(|mount| mount.read_path(PATH).is_ok_and(|read| read == [7; STAGED]))
}

#[cfg(feature = "overlay-sidecar")]
#[test]
fn a_sidecar_needs_no_room_for_its_whole_output() {
    use erofs_win_driver::overlay::OverlayEntry;

    fn is_output(path: &Path) -> bool {
        let json = std::fs::read(path).expect("read the sidecar");
        let entries: Vec<(String, OverlayEntry)> =
            serde_json::from_slice(&json).expect("parse the sidecar");
        matches!(&entries[..], [(path, entry)]
            if path == PATH && entry.content().is_some_and(|content| content == [7; STAGED]))
    }

    in_a_child("a_sidecar_needs_no_room_for_its_whole_output", || {
        let (mount, _image) = mount_with_staged_file();
        let mount = dismount_refusing_from(STAGED, mount, DismountPolicy::Sidecar, is_output);
        assert_still_staged(&mount.overlay);
    });
}

/// There is room for a copy of the staged file, and not for an image with it.
#[test]
fn a_rebuild_needs_no_room_for_its_whole_output() {
    in_a_child("a_rebuild_needs_no_room_for_its_whole_output", || {
        let (mount, _image) = mount_with_staged_file();
        let mount = dismount_refusing_from(
            STAGED + 1,
            mount,
            DismountPolicy::Rebuild,
            image_has_the_staged_file,
        );
        assert_still_staged(&mount.overlay);
    });
}

/// The large file is on the image, and the staged one is small.
#[test]
fn a_rebuild_needs_no_room_for_a_file_of_the_image() {
    fn is_output(path: &Path) -> bool {
        image_has_the_staged_file(path)
            && Mount::open(path, None)
                .is_ok_and(|mount| mount.read_path("/small").as_deref() == Ok(b"small"))
    }

    in_a_child("a_rebuild_needs_no_room_for_a_file_of_the_image", || {
        let (mount, _image) = mount_with_staged_file();
        let image = NamedTempFile::new().expect("tempfile");
        rebuild_image(&mount.fs, &mount.overlay, image.path()).expect("build the image");
        let mount = Mount::open(image.path(), None).expect("open the image");
        mount.overlay.create_file("/small", b"small".to_vec(), MODE);
        let mount = dismount_refusing_from(STAGED, mount, DismountPolicy::Rebuild, is_output);
        let OverlayLookup::Hit(entry) = mount.overlay.lookup("/small") else {
            panic!("the staged file is gone");
        };
        assert_eq!(entry.content(), Some(&b"small"[..]));
    });
}
