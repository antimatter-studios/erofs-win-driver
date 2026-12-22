//! A `--scratch-sidecar` or `--scratch-rebuild` that cannot be done is an
//! error, never a warning beside exit 0 (#62).
//!
//! Both write the changes made to a mounted volume, and only at dismount. A
//! path that cannot be written was accepted at mount time; the failure was
//! then printed as a warning, the changes were dropped, and `erofs mount`
//! exited 0.
//!
//! The tests of the path run the `erofs` binary on an image that does not
//! exist, so a bad path has to be refused before the image is opened. The
//! tests of the dismount run `AtDismount`, which the WinFsp adapter returns
//! the result of; the `dismount-failure-exit-code` matrix scenario reads the
//! exit code after a real one.
//!
//! The sidecar tests need the `overlay-sidecar` feature: without it every
//! sidecar fails, whatever its path. CI runs this file with it on.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use erofs_win_driver::mount::{AtDismount, DismountPolicy, Mount};
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE};
use tempfile::TempDir;

fn scratch() -> TempDir {
    tempfile::tempdir().expect("a scratch directory")
}

/// What `erofs mount` prints for an image that does not exist, with this
/// option. It fails either way; the text says at what.
fn mount_missing_image(dir: &Path, option: &str, output: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_erofs"))
        .arg("mount")
        .arg(dir.join("no-such-image.img"))
        .args(["--drive", "X:", option])
        .arg(output)
        .output()
        .expect("run the erofs binary");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{stderr}");
    stderr
}

fn assert_refused(dir: &Path, option: &str, output: &Path) {
    let stderr = mount_missing_image(dir, option, output);
    assert!(
        !stderr.contains("opening EROFS on"),
        "the image was opened before {} was refused: {stderr}",
        output.display()
    );
    assert!(
        stderr.contains(option) && stderr.contains(&output.display().to_string()),
        "the error does not name the option and the path: {stderr}"
    );
}

/// The path was accepted: the missing image is what failed.
fn assert_accepted(dir: &Path, option: &str, output: &Path) {
    let stderr = mount_missing_image(dir, option, output);
    assert!(stderr.contains("opening EROFS on"), "{stderr}");
}

fn missing_directory_is_refused(option: &str) {
    let dir = scratch();
    let missing = dir.path().join("no-such-directory");
    assert_refused(dir.path(), option, &missing.join("output"));
    assert!(!missing.exists(), "the check created the directory");
}

fn directory_is_refused(option: &str) {
    let dir = scratch();
    let taken = dir.path().join("a-directory");
    fs::create_dir(&taken).expect("create the directory");
    assert_refused(dir.path(), option, &taken);
    assert!(taken.is_dir(), "the check removed the directory");
}

/// The file already there may be the only copy of somebody's changes.
fn existing_file_is_unchanged(option: &str) {
    let dir = scratch();
    let output = dir.path().join("output");
    fs::write(&output, b"from an earlier mount").expect("write the earlier file");
    let before = fs::metadata(&output).unwrap().modified().unwrap();
    assert_accepted(dir.path(), option, &output);
    assert_eq!(fs::read(&output).unwrap(), b"from an earlier mount");
    assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), before);
}

fn no_file_is_left_behind(option: &str) {
    let dir = scratch();
    assert_accepted(dir.path(), option, &dir.path().join("output"));
    let left = fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 0, "the check left a file behind");
}

/// The dismount replaces an existing output with a new file made beside it, so
/// a file that can be written is not enough: its directory must be writable.
#[cfg(unix)]
fn file_in_a_read_only_directory_is_refused(option: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let locked = dir.path().join("read-only");
    fs::create_dir(&locked).expect("create the directory");
    let output = locked.join("output");
    fs::write(&output, b"from an earlier mount").expect("write the earlier file");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("lock the directory");
    let stderr = mount_missing_image(dir.path(), option, &output);
    // Unlocked before anything can fail, so that the directory can be removed.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock the directory");
    assert!(
        !stderr.contains("opening EROFS on") && stderr.contains(option),
        "{stderr}"
    );
    assert_eq!(fs::read(&output).unwrap(), b"from an earlier mount");
}

#[test]
fn a_rebuild_into_a_missing_directory_is_refused_before_the_image_is_opened() {
    missing_directory_is_refused("--scratch-rebuild");
}

#[test]
fn a_rebuild_onto_a_directory_is_refused_before_the_image_is_opened() {
    directory_is_refused("--scratch-rebuild");
}

#[cfg(unix)]
#[test]
fn a_rebuild_over_a_file_in_a_read_only_directory_is_refused_before_the_image_is_opened() {
    file_in_a_read_only_directory_is_refused("--scratch-rebuild");
}

#[test]
fn the_check_leaves_an_existing_rebuild_as_it_was() {
    existing_file_is_unchanged("--scratch-rebuild");
}

#[test]
fn the_check_of_a_rebuild_leaves_no_file_behind() {
    no_file_is_left_behind("--scratch-rebuild");
}

/// A mounted image with one staged change, and the directory it is in.
fn mounted(policy: impl FnOnce(&Path) -> DismountPolicy) -> (TempDir, PathBuf, Mount) {
    let dir = scratch();
    let image = dir.path().join("volume.img");
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::new(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    fs::write(&image, build_image(root, 12).expect("build the image")).expect("write the image");
    let mount = Mount::open(&image, None)
        .expect("open the image")
        .with_dismount_policy(policy(dir.path()));
    mount
        .overlay
        .create_file("/added.txt", b"staged\n".to_vec(), 0o100644);
    (dir, image, mount)
}

/// The dismount failed, and says for which path.
fn assert_dismount_fails(mount: &Mount, named: &Path) {
    let error = AtDismount::of(mount)
        .apply()
        .expect_err("the staged changes were lost, and the dismount reports success");
    let error = format!("{error:#}");
    assert!(error.contains(&named.display().to_string()), "{error}");
}

#[test]
fn a_rebuild_that_cannot_be_written_fails_the_dismount() {
    let (dir, _, mount) =
        mounted(|dir| DismountPolicy::Rebuild(dir.join("removed-since").join("new.img")));
    assert_dismount_fails(&mount, &dir.path().join("removed-since"));
}

#[test]
fn an_image_that_cannot_be_reopened_for_the_rebuild_fails_the_dismount() {
    let (dir, image, mount) = mounted(|dir| DismountPolicy::Rebuild(dir.join("new.img")));
    fs::rename(&image, dir.path().join("moved-away.img")).expect("move the image away");
    assert_dismount_fails(&mount, &image);
}

#[test]
fn a_rebuild_that_can_be_written_holds_the_staged_changes() {
    let (dir, _, mount) = mounted(|dir| DismountPolicy::Rebuild(dir.join("new.img")));
    AtDismount::of(&mount).apply().expect("rebuild");
    let rebuilt = Mount::open(&dir.path().join("new.img"), None).expect("open the rebuilt image");
    assert_eq!(rebuilt.read_path("/added.txt").unwrap(), b"staged\n");
}

#[cfg(feature = "overlay-sidecar")]
mod sidecar {
    use super::*;

    #[test]
    fn a_sidecar_in_a_missing_directory_is_refused_before_the_image_is_opened() {
        missing_directory_is_refused("--scratch-sidecar");
    }

    #[test]
    fn a_sidecar_onto_a_directory_is_refused_before_the_image_is_opened() {
        directory_is_refused("--scratch-sidecar");
    }

    #[cfg(unix)]
    #[test]
    fn a_sidecar_over_a_file_in_a_read_only_directory_is_refused_before_the_image_is_opened() {
        file_in_a_read_only_directory_is_refused("--scratch-sidecar");
    }

    #[test]
    fn the_check_leaves_an_existing_sidecar_as_it_was() {
        existing_file_is_unchanged("--scratch-sidecar");
    }

    #[test]
    fn the_check_of_a_sidecar_leaves_no_file_behind() {
        no_file_is_left_behind("--scratch-sidecar");
    }

    #[test]
    fn a_sidecar_that_cannot_be_written_fails_the_dismount() {
        let (dir, _, mount) =
            mounted(|dir| DismountPolicy::Sidecar(dir.join("removed-since").join("changes.json")));
        assert_dismount_fails(&mount, &dir.path().join("removed-since"));
    }

    #[test]
    fn a_sidecar_that_can_be_written_names_the_staged_change() {
        let (dir, _, mount) = mounted(|dir| DismountPolicy::Sidecar(dir.join("changes.json")));
        AtDismount::of(&mount).apply().expect("write the sidecar");
        let written = fs::read_to_string(dir.path().join("changes.json")).unwrap();
        assert!(written.contains("/added.txt"), "{written}");
    }
}
