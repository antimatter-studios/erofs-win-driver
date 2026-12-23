//! A `--scratch-sidecar` or `--scratch-rebuild` path that becomes a link to
//! the image while the volume is mounted does not cost the image (#68).
//!
//! The path is chosen before the mount and written at the dismount, which can
//! be hours later. No check made before the mount can see what it is by then.
//!
//! Each test opens an image with an output path that is fine, stages a change,
//! changes what the path is, and then applies the dismount policy. None of it
//! needs WinFsp.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use erofs_win_driver::mount::{DismountPolicy, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

const BEFORE: &[u8] = b"as it was on the image";
const STAGED: &[u8] = b"AS CHANGED IN THE MOUNT";
const OLD_OUTPUT: &[u8] = b"an earlier output";

/// One `--scratch-*` option: its policy, and whether a file is its output.
#[derive(Clone, Copy)]
struct Choice {
    policy: fn(PathBuf) -> DismountPolicy,
    is_output: fn(&Path) -> bool,
}

const REBUILD: Choice = Choice {
    policy: DismountPolicy::Rebuild,
    is_output: |path| {
        Mount::open_direct(path).is_ok_and(|m| m.read_path("/a.txt").as_deref() == Ok(STAGED))
    },
};

#[cfg(feature = "overlay-sidecar")]
const SIDECAR: Choice = Choice {
    policy: DismountPolicy::Sidecar,
    is_output: |path| {
        fs::read(path).is_ok_and(|bytes| {
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|json| json.to_string().contains("/a.txt"))
        })
    },
};

struct Mounted {
    dir: tempfile::TempDir,
    image: Vec<u8>,
    choice: Choice,
    mount: Mount,
}

impl Mounted {
    /// Mount `disk.img` with `output` as the output path, and stage a change.
    fn new(choice: Choice, old_output: Option<&[u8]>) -> Self {
        let file = Node::File {
            mode: DEFAULT_FILE_MODE,
            data: BEFORE.to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        };
        let root = Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: BTreeMap::from([("a.txt".to_string(), file)]),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        };
        let image = build_image(root, 12).expect("build the image");
        let dir = tempfile::tempdir().expect("a scratch directory");
        fs::write(dir.path().join("disk.img"), &image).expect("write the image");
        let output = dir.path().join("output");
        if let Some(bytes) = old_output {
            fs::write(&output, bytes).expect("write the earlier output");
        }
        let mount = Mount::open_direct(&dir.path().join("disk.img"))
            .expect("open the image")
            .with_dismount_policy((choice.policy)(output));
        mount
            .write_path("/a.txt", 0, STAGED)
            .expect("stage a change");
        Self {
            dir,
            image,
            choice,
            mount,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Dismount. The image keeps its bytes, nothing extra is left beside it,
    /// and success means that the output path holds the output.
    fn dismount(&self) -> anyhow::Result<()> {
        let result = self.mount.apply_dismount_policy();
        assert!(
            fs::read(self.path("disk.img")).expect("read the image") == self.image,
            "the dismount wrote over the image, and returned {result:?}"
        );
        for entry in fs::read_dir(self.dir.path()).expect("list the directory") {
            let name = entry.expect("a directory entry").file_name();
            assert!(name == "disk.img" || name == "output", "left {name:?}");
        }
        if result.is_ok() {
            assert!(
                (self.choice.is_output)(&self.path("output")),
                "the dismount reported a write that did not happen"
            );
        }
        result
    }
}

fn symlink_to_image(link: &Path, image: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(image, link).expect("make a symlink");
    // Needs an administrator, as a CI runner is, or developer mode.
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(image, link).expect("make a symlink");
}

fn hard_link_to_image(link: &Path, image: &Path) {
    fs::hard_link(image, link).expect("make a hard link");
}

/// The output path is missing, or an earlier output, when the volume is
/// mounted, and a link to the image when it is dismounted.
fn becomes_a_link(choice: Choice, link: fn(&Path, &Path)) {
    for old_output in [None, Some(OLD_OUTPUT)] {
        let m = Mounted::new(choice, old_output);
        if old_output.is_some() {
            fs::remove_file(m.path("output")).expect("remove the earlier output");
        }
        link(&m.path("output"), &m.path("disk.img"));
        // Written or refused: `dismount` checks that the answer is true.
        let _ = m.dismount();
    }
}

fn becomes_a_directory(choice: Choice) {
    let m = Mounted::new(choice, None);
    fs::create_dir(m.path("output")).expect("create a directory");
    m.dismount()
        .expect_err("an output that was not written is reported");
}

fn stays_missing(choice: Choice) {
    Mounted::new(choice, None)
        .dismount()
        .expect("write a new output");
}

fn stays_a_file(choice: Choice) {
    Mounted::new(choice, Some(OLD_OUTPUT))
        .dismount()
        .expect("write over an earlier output");
}

macro_rules! for_option {
    ($option:ident, $choice:expr) => {
        mod $option {
            use super::*;

            #[test]
            fn a_path_that_becomes_a_symlink_to_the_image() {
                becomes_a_link($choice, symlink_to_image);
            }

            #[test]
            fn a_path_that_becomes_a_hard_link_to_the_image() {
                becomes_a_link($choice, hard_link_to_image);
            }

            #[test]
            fn a_path_that_becomes_a_directory_is_an_error() {
                becomes_a_directory($choice);
            }

            #[test]
            fn a_missing_path_is_written() {
                stays_missing($choice);
            }

            #[test]
            fn an_ordinary_file_is_written_over() {
                stays_a_file($choice);
            }
        }
    };
}

for_option!(rebuild, REBUILD);
// Without the feature every sidecar is an error, whatever its path. CI runs
// this file with the feature on.
#[cfg(feature = "overlay-sidecar")]
for_option!(sidecar, SIDECAR);
