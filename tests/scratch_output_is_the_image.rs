//! A `--scratch-sidecar` or `--scratch-rebuild` path that is the image being
//! mounted is refused (#63).
//!
//! Both are written over at dismount. Given the mounted image, that replaced
//! it: the filesystem, or on a partitioned disk image the whole disk.
//!
//! Each test runs the `erofs` binary on a small temporary file that is not an
//! EROFS image. A command that names the option was refused before the image
//! was opened; one that complains about EROFS was not. No test here can reach
//! a dismount.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const IMAGE: &[u8] = b"the only copy of somebody's filesystem";

struct Scratch {
    dir: tempfile::TempDir,
    option: &'static str,
}

impl Scratch {
    fn new(option: &'static str) -> Self {
        let dir = tempfile::tempdir().expect("a scratch directory");
        fs::write(dir.path().join("disk.img"), IMAGE).expect("write the image");
        Self { dir, option }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn mount(&self, image: &Path, output: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_erofs"))
            .current_dir(self.dir.path())
            .arg("mount")
            .arg(image)
            .args(["--drive", "X:", self.option])
            .arg(output)
            .output()
            .expect("run erofs")
    }

    fn assert_refused(&self, image: impl AsRef<Path>, output: impl AsRef<Path>) {
        let (image, output) = (image.as_ref(), output.as_ref());
        let out = self.mount(image, output);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && stderr.contains(self.option)
                && stderr.contains("nothing was mounted"),
            "image {} and {} {} were accepted: {stderr}",
            image.display(),
            self.option,
            output.display()
        );
        self.assert_image_unchanged();
    }

    /// The output was accepted: the image, which is not EROFS, is what failed.
    fn assert_accepted(&self, image: impl AsRef<Path>, output: impl AsRef<Path>) {
        let out = self.mount(image.as_ref(), output.as_ref());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("opening EROFS on"), "{stderr}");
        assert!(!stderr.contains(self.option), "{stderr}");
        self.assert_image_unchanged();
    }

    fn assert_image_unchanged(&self) {
        assert_eq!(fs::read(self.path("disk.img")).unwrap(), IMAGE);
    }
}

fn the_image_itself(s: Scratch) {
    s.assert_refused("disk.img", "disk.img");
    s.assert_refused(s.path("disk.img"), s.path("disk.img"));
}

fn relative_and_absolute(s: Scratch) {
    fs::create_dir(s.path("sub")).expect("create a directory");
    s.assert_refused("disk.img", s.path("disk.img"));
    s.assert_refused(s.path("disk.img"), "disk.img");
    s.assert_refused("disk.img", Path::new("sub").join("..").join("disk.img"));
}

fn symlink(s: Scratch) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(s.path("disk.img"), s.path("link.out")).expect("make a symlink");
    // Needs an administrator, as a CI runner is, or developer mode.
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(s.path("disk.img"), s.path("link.out"))
        .expect("make a symlink");
    s.assert_refused("disk.img", "link.out");
    s.assert_refused("link.out", "disk.img");
}

fn hard_link(s: Scratch) {
    fs::hard_link(s.path("disk.img"), s.path("link.out")).expect("make a hard link");
    s.assert_refused("disk.img", "link.out");
    s.assert_refused("link.out", "disk.img");
}

/// A raw disk or partition is refused whichever image is mounted: a partition
/// of the mounted disk has another name and another identity, and writing to
/// it overwrites the filesystem all the same.
fn device(s: Scratch) {
    #[cfg(unix)]
    let device = "/dev/null";
    #[cfg(windows)]
    let device = r"\\.\PhysicalDrive0";
    s.assert_refused("disk.img", device);
    s.assert_refused(device, device);
}

#[cfg(windows)]
fn windows_spellings(s: Scratch) {
    let absolute = s.path("disk.img");
    let text = absolute.to_str().expect("a UTF-8 path").to_string();
    s.assert_refused("disk.img", "DISK.IMG");
    s.assert_refused(&absolute, text.to_uppercase());
    s.assert_refused(&absolute, text.replace('\\', "/"));
    s.assert_refused("disk.img", "disk.img.");
    // `canonicalize` answers with a `\\?\` path.
    let verbatim = fs::canonicalize(&absolute).expect("canonicalize");
    assert!(verbatim.to_str().unwrap().starts_with(r"\\?\"));
    s.assert_refused(&absolute, &verbatim);
    s.assert_refused(&verbatim, &absolute);
    s.assert_refused(&absolute, format!(r"\\.\{text}"));
}

/// `drive` is the test's own: the tests run at the same time.
#[cfg(windows)]
fn another_drive_letter(s: Scratch, drive: &'static str) {
    struct Subst(&'static str);
    impl Drop for Subst {
        fn drop(&mut self) {
            let _ = Command::new("subst").args([self.0, "/D"]).status();
        }
    }
    let made = Command::new("subst")
        .arg(drive)
        .arg(s.dir.path())
        .status()
        .expect("run subst");
    assert!(made.success(), "subst could not make {drive}");
    let _subst = Subst(drive);
    let through = format!(r"{drive}\disk.img");
    s.assert_refused("disk.img", &through);
    s.assert_refused(&through, "disk.img");
}

/// The control: a file with the image's own bytes is still another file.
fn another_file(s: Scratch) {
    fs::write(s.path("earlier.out"), IMAGE).expect("write an earlier output");
    s.assert_accepted("disk.img", "earlier.out");
    assert_eq!(fs::read(s.path("earlier.out")).unwrap(), IMAGE);
}

/// The usual case: an output that does not exist cannot be the image.
fn no_file_yet(s: Scratch) {
    s.assert_accepted("disk.img", "new.out");
    assert!(!s.path("new.out").exists());
}

macro_rules! tests_of {
    ($module:ident, $option:literal, $drive:literal) => {
        mod $module {
            use super::Scratch;

            #[test]
            fn the_image_itself_is_refused() {
                super::the_image_itself(Scratch::new($option));
            }

            #[test]
            fn a_relative_and_an_absolute_spelling_are_the_same_file() {
                super::relative_and_absolute(Scratch::new($option));
            }

            #[test]
            fn a_symlink_to_the_image_is_refused() {
                super::symlink(Scratch::new($option));
            }

            #[test]
            fn a_hard_link_to_the_image_is_refused() {
                super::hard_link(Scratch::new($option));
            }

            #[test]
            fn a_device_is_refused() {
                super::device(Scratch::new($option));
            }

            #[cfg(windows)]
            #[test]
            fn windows_spellings_of_the_image_are_refused() {
                super::windows_spellings(Scratch::new($option));
            }

            #[cfg(windows)]
            #[test]
            fn the_image_through_another_drive_letter_is_refused() {
                super::another_drive_letter(Scratch::new($option), $drive);
            }

            #[test]
            fn another_file_is_accepted_and_left_as_it_was() {
                super::another_file(Scratch::new($option));
            }

            #[test]
            fn an_output_that_does_not_exist_yet_is_accepted_and_not_created() {
                super::no_file_yet(Scratch::new($option));
            }
        }
    };
}

tests_of!(scratch_sidecar, "--scratch-sidecar", "Q:");
tests_of!(scratch_rebuild, "--scratch-rebuild", "R:");
