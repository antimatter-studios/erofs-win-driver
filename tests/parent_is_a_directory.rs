//! Nothing can be renamed to, or created at, a path below a file (#87).
//!
//! A file has nothing beneath it, so a rebuild drops whatever is staged
//! there. A rename that succeeded had already deleted its source, and the
//! data was in neither place.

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

/// Where the file `/p` that is used as a parent comes from.
#[derive(Debug, Clone, Copy)]
enum Parent {
    Image,
    Written,
    Created,
}

const PARENTS: [Parent; 3] = [Parent::Image, Parent::Written, Parent::Created];

/// The files `/a`, `/d/f` and `/d/sub/g`, the directory `/e` with a file
/// `/e/k`, and the file `/p` as `parent` says. `/p` reads `p data`.
fn volume(parent: Parent) -> (tempfile::TempDir, Mount) {
    let mut entries = vec![
        ("a", file(b"a data")),
        (
            "d",
            dir(vec![
                ("f", file(b"f data")),
                ("sub", dir(vec![("g", file(b"g data"))])),
            ]),
        ),
        ("e", dir(vec![("k", file(b"k data"))])),
    ];
    match parent {
        Parent::Image => entries.push(("p", file(b"p data"))),
        Parent::Written => entries.push(("p", file(b"P data"))),
        Parent::Created => {}
    }
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let image = scratch.path().join("underlay.img");
    fs::write(
        &image,
        build_image(dir(entries), 12).expect("build the image"),
    )
    .expect("write it");
    let mount = Mount::open_direct(&image).expect("open the image");
    match parent {
        Parent::Image => {}
        Parent::Written => mount.write_path("/p", 0, b"p").expect("write /p"),
        Parent::Created => {
            mount.create_path("/p", false).expect("create /p");
            mount.write_path("/p", 0, b"p data").expect("write /p");
        }
    }
    assert_eq!(mount.read_path("/p"), Ok(b"p data".to_vec()));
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

const VOLUME_FILES: [&str; 5] = ["/a", "/d/f", "/d/sub/g", "/e/k", "/p"];

/// Runs `change`, which must be refused, on a volume for each kind of parent
/// file, and checks that every file still reads as before in the mount and in
/// the rebuilt image, and that nothing is at `target`. Every parent is tried
/// before the test fails, so the failure shows all that are wrong.
fn assert_refused(target: &str, change: impl Fn(&Mount) -> Result<(), &'static str>) {
    let mut wrong = Vec::new();
    for parent in PARENTS {
        let (scratch, mount) = volume(parent);
        let mut paths = VOLUME_FILES.to_vec();
        paths.push(target);
        let mut want = reads(&mount, &VOLUME_FILES);
        assert!(want.values().all(Result::is_ok), "{want:?}");
        want.insert(target.to_string(), Err("not found"));

        let result = change(&mount);
        if result.is_ok() {
            wrong.push(format!("{parent:?}: succeeded"));
        }
        let got = reads(&mount, &paths);
        if got != want {
            wrong.push(format!("{parent:?}: the mount reads {got:?}"));
        }
        let got = rebuilt_reads(&scratch, &mount, &paths);
        if got != want {
            wrong.push(format!("{parent:?}: the rebuilt image reads {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{target}:\n{}", wrong.join("\n"));
}

#[test]
fn a_file_is_not_renamed_below_a_file() {
    assert_refused("/p/x", |mount| mount.rename_path("/a", "/p/x", false));
}

#[test]
fn a_file_is_not_renamed_below_a_file_when_replacing() {
    assert_refused("/p/x", |mount| mount.rename_path("/a", "/p/x", true));
}

#[test]
fn a_file_is_not_renamed_deeper_below_a_file() {
    assert_refused("/p/x/y", |mount| mount.rename_path("/a", "/p/x/y", false));
}

#[test]
fn a_directory_is_not_renamed_below_a_file() {
    assert_refused("/p/x/f", |mount| mount.rename_path("/d", "/p/x", false));
}

/// A directory with staged changes moves its overlay entries on their own way
/// through the rename.
#[test]
fn a_changed_directory_is_not_renamed_below_a_file() {
    let mut wrong = Vec::new();
    for parent in PARENTS {
        let (scratch, mount) = volume(parent);
        mount.write_path("/d/f", 0, b"F").expect("write /d/f");
        mount.create_path("/d/new", false).expect("create /d/new");
        mount.write_path("/d/new", 0, b"new").expect("write it");
        let paths = ["/d/f", "/d/new", "/d/sub/g", "/p", "/p/x/f"];
        let want = reads(&mount, &paths);
        assert_eq!(want["/d/f"], Ok("F data".to_string()));
        assert_eq!(want["/d/new"], Ok("new".to_string()));

        if mount.rename_path("/d", "/p/x", false).is_ok() {
            wrong.push(format!("{parent:?}: succeeded"));
        }
        let got = reads(&mount, &paths);
        if got != want {
            wrong.push(format!("{parent:?}: the mount reads {got:?}"));
        }
        let got = rebuilt_reads(&scratch, &mount, &paths);
        if got != want {
            wrong.push(format!("{parent:?}: the rebuilt image reads {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn a_file_is_not_created_below_a_file() {
    assert_refused("/p/x", |mount| mount.create_path("/p/x", false));
}

#[test]
fn a_directory_is_not_created_below_a_file() {
    assert_refused("/p/x", |mount| mount.create_path("/p/x", true));
}

/// Guards the fix: a parent that is a directory takes renames and creations,
/// whether the image has it, the mount created it, or it replaced a file.
#[test]
fn a_directory_still_takes_renames_and_creations() {
    let (scratch, mount) = volume(Parent::Image);
    mount.overlay.delete("/p");
    mount.create_path("/p", true).expect("create the directory");
    mount.rename_path("/a", "/p/a", false).expect("into /p");
    mount.rename_path("/d", "/e/d", false).expect("into /e");
    mount.create_path("/p/sub", true).expect("create /p/sub");
    mount.create_path("/p/sub/n", false).expect("create a file");
    mount.write_path("/p/sub/n", 0, b"n data").expect("write");
    let paths = ["/p/a", "/p/sub/n", "/e/d/f", "/e/d/sub/g", "/e/k", "/a"];
    let want: Reads = [
        ("/p/a", Ok("a data")),
        ("/p/sub/n", Ok("n data")),
        ("/e/d/f", Ok("f data")),
        ("/e/d/sub/g", Ok("g data")),
        ("/e/k", Ok("k data")),
        ("/a", Err("not found")),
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
