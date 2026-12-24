//! A build that has no WinFsp mount says so with an error.
//!
//! `Mount::run` blocks until the volume is dismounted, so its success
//! means a volume was mounted and later dismounted. A build without the
//! `mount` feature, or for a target other than Windows, can do neither,
//! and the exit status of `erofs mount` is all a launcher or a script can
//! see (#51).
//!
//! Both tests open a real image first, built by `fs_erofs::mkfs`, so the
//! error they see is the stub's and not a failure to read the disk.

#![cfg(not(all(windows, feature = "mount")))]

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Command;

use erofs_win_driver::mount::Mount;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE};

/// What this build lacks, as the error has to name it.
fn missing() -> &'static str {
    if cfg!(feature = "mount") {
        "the target is not Windows"
    } else {
        "the `mount` feature is not enabled"
    }
}

/// An EROFS image holding an empty root directory.
fn image() -> tempfile::NamedTempFile {
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::new(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(&build_image(root, 12).expect("build the image"))
        .expect("write");
    tf.flush().expect("flush");
    tf
}

#[test]
fn a_build_without_the_mount_returns_an_error_naming_what_is_missing() {
    let img = image();
    let m = Mount::open(img.path(), None).expect("open the image");

    let message = match m.run("X:") {
        Ok(()) => panic!("the mount stub reported success with nothing mounted"),
        Err(e) => e.to_string(),
    };
    assert!(message.contains("erofs"), "{message}");
    assert!(message.contains(missing()), "{message}");
}

#[test]
fn the_mount_command_exits_non_zero_when_the_build_has_no_mount() {
    let img = image();
    let out = Command::new(env!("CARGO_BIN_EXE_erofs"))
        .arg("mount")
        .arg(img.path())
        .args(["--drive", "X:"])
        .output()
        .expect("run the erofs binary");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "`erofs mount` exited {} with nothing mounted: {stderr}",
        out.status
    );
    assert!(stderr.contains(missing()), "{stderr}");
}
