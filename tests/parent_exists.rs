//! Nothing can be renamed to, or created at, a path whose parent never
//! existed (#95).
//!
//! No directory leads to such a path, so a rebuild drops whatever is staged
//! there. A rename that succeeded had already deleted its source, and the
//! data was in neither place. A parent deleted in the mount is different: the
//! overlay recreates it.

use std::collections::BTreeMap;
use std::fs;

use erofs_win_driver::mount::{rebuild_image, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn dir(entries: Vec<(&str, Node<'static>)>) -> Node<'static> {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

/// The files `/a`, `/d/f`, `/d/sub/g` and `/e/k` in the image, and `/n/s`
/// staged in a directory created in the mount.
const VOLUME_FILES: [&str; 5] = ["/a", "/d/f", "/d/sub/g", "/e/k", "/n/s"];

fn volume() -> (tempfile::TempDir, Mount) {
    let root = dir(vec![
        ("a", file(b"a data")),
        (
            "d",
            dir(vec![
                ("f", file(b"f data")),
                ("sub", dir(vec![("g", file(b"g data"))])),
            ]),
        ),
        ("e", dir(vec![("k", file(b"k data"))])),
    ]);
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let image = scratch.path().join("underlay.img");
    fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
    let mount = Mount::open_direct(&image).expect("open the image");
    mount.create_path("/n", true).expect("create /n");
    mount.create_path("/n/s", false).expect("create /n/s");
    mount.write_path("/n/s", 0, b"s data").expect("write /n/s");
    (scratch, mount)
}

type Reads = BTreeMap<String, Result<String, &'static str>>;

fn reads(mount: &Mount, paths: &[&str]) -> Reads {
    paths
        .iter()
        .map(|path| {
            let got = mount
                .read_path(path)
                .map(|data| String::from_utf8(data).expect("UTF-8"));
            (path.to_string(), got)
        })
        .collect()
}

/// What `paths` read as in the image a rebuild writes.
fn rebuilt_reads(scratch: &tempfile::TempDir, mount: &Mount, paths: &[&str]) -> Reads {
    let image = scratch.path().join("rebuilt.img");
    rebuild_image(&mount.fs, &mount.overlay, &image).expect("rebuild the image");
    let rebuilt = Mount::open_direct(&image).expect("open the rebuilt image");
    reads(&rebuilt, paths)
}

/// Runs `change`, which must be refused, for each of `parents`, none of which
/// ever existed, with a target `x` below it. Every file must still read as
/// before, in the mount and in the rebuilt image, and nothing may be at the
/// target or at `x_file`, a path relative to the parent. Every parent is tried
/// before the test fails, so the failure shows all that are wrong.
fn assert_refused(x_file: &str, change: impl Fn(&Mount, &str) -> Result<(), &'static str>) {
    let mut wrong = Vec::new();
    for parent in ["/none", "/none/deeper", "/e/none", "/n/none"] {
        let (scratch, mount) = volume();
        let target = format!("{parent}/x");
        let below = format!("{parent}/{x_file}");
        let mut paths = VOLUME_FILES.to_vec();
        paths.extend([parent, target.as_str(), below.as_str()]);
        let want = reads(&mount, &paths);
        for path in &paths {
            assert_eq!(want[*path].is_ok(), VOLUME_FILES.contains(path), "{path}");
        }

        if change(&mount, &target).is_ok() {
            wrong.push(format!("{target}: succeeded"));
        }
        let got = reads(&mount, &paths);
        if got != want {
            wrong.push(format!("{target}: the mount reads {got:?}"));
        }
        let got = rebuilt_reads(&scratch, &mount, &paths);
        if got != want {
            wrong.push(format!("{target}: the rebuilt image reads {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn a_file_is_not_renamed_below_a_missing_parent() {
    assert_refused("x", |mount, to| mount.rename_path("/a", to, false));
}

#[test]
fn a_file_is_not_renamed_below_a_missing_parent_when_replacing() {
    assert_refused("x", |mount, to| mount.rename_path("/a", to, true));
}

#[test]
fn a_directory_is_not_renamed_below_a_missing_parent() {
    assert_refused("x/f", |mount, to| mount.rename_path("/d", to, false));
}

/// A directory that is only staged moves on its own way through the rename.
#[test]
fn a_created_directory_is_not_renamed_below_a_missing_parent() {
    let mut wrong = Vec::new();
    for to in ["/none/x", "/none/deeper/x", "/e/none/x"] {
        let (scratch, mount) = volume();
        let moved = format!("{to}/s");
        let paths = ["/n/s", moved.as_str()];
        let want = reads(&mount, &paths);
        assert_eq!(want["/n/s"], Ok("s data".to_string()));

        if mount.rename_path("/n", to, false).is_ok() {
            wrong.push(format!("{to}: succeeded"));
        }
        let got = reads(&mount, &paths);
        if got != want {
            wrong.push(format!("{to}: the mount reads {got:?}"));
        }
        let got = rebuilt_reads(&scratch, &mount, &paths);
        if got != want {
            wrong.push(format!("{to}: the rebuilt image reads {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn a_file_is_not_created_below_a_missing_parent() {
    assert_refused("x", |mount, at| mount.create_path(at, false));
}

#[test]
fn a_directory_is_not_created_below_a_missing_parent() {
    assert_refused("x", |mount, at| mount.create_path(at, true));
}

/// Guards the fix: a parent deleted in the mount is still recreated, and what
/// is renamed or created below it is in the rebuilt image.
#[test]
fn a_parent_deleted_in_the_mount_is_still_recreated() {
    let (scratch, mount) = volume();
    mount.overlay.delete("/e");
    mount.rename_path("/a", "/e/a", false).expect("a file");
    mount.overlay.delete("/n");
    mount.rename_path("/d", "/n/d", false).expect("a directory");
    mount.create_path("/e/c", false).expect("create a file");
    mount.write_path("/e/c", 0, b"c data").expect("write it");
    mount.create_path("/e/m", true).expect("create a directory");
    mount.create_path("/e/m/i", false).expect("a file in it");
    mount.write_path("/e/m/i", 0, b"i data").expect("write it");
    let paths = ["/e/a", "/e/k", "/e/c", "/e/m/i", "/n/d/f", "/n/d/sub/g"];
    let want: Reads = [
        ("/e/a", Ok("a data")),
        ("/e/k", Err("not found")),
        ("/e/c", Ok("c data")),
        ("/e/m/i", Ok("i data")),
        ("/n/d/f", Ok("f data")),
        ("/n/d/sub/g", Ok("g data")),
    ]
    .into_iter()
    .map(|(path, data)| (path.to_string(), data.map(str::to_string)))
    .collect();
    assert_eq!(reads(&mount, &paths), want, "in the mount");
    assert_eq!(
        rebuilt_reads(&scratch, &mount, &paths),
        want,
        "in the rebuilt image"
    );
}
