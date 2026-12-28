//! Writes a dismount output without writing through what is at its path (#68).
//!
//! The path was chosen before the mount. By the dismount it can be a link to
//! the mounted image, and opening it to write would truncate the image. Or its
//! directory can be a link to the image's, and the path the image itself
//! (#70).

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::image_file::ImageFile;

/// Make `path` a new file holding what `write` writes.
///
/// The output goes to a new file in the same directory, which is then renamed
/// over `path`. A link there is replaced and what it points to is left alone.
/// On an error, whatever was at `path` is still there and whole.
///
/// It is an error if `path` has come to name `image`. That is asked just
/// before the rename. On Windows the directory is held meanwhile, so that it
/// cannot be swapped between the two. Elsewhere, where nothing is mounted, it
/// still could be; so could the file itself, on any platform.
pub(crate) fn replace_file_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    image: Option<&ImageFile>,
) -> io::Result<()> {
    let (path, _held) = settle(path)?;
    replace_with(&path, write, || {
        image.map_or(Ok(()), |image| image.refuse_to_replace(&path))
    })
}

/// Fail if [`replace_file_with`] could not replace `path` as things are now.
///
/// It takes the same steps, up to the first byte: what is at `path` is left
/// as it was, and the new file made beside it is removed again.
pub(crate) fn check_replaceable(path: &Path) -> io::Result<()> {
    let (path, _held) = settle(path)?;
    let permissions = replaced_permissions(&path)?;
    let (temporary, file) = create_beside(&path, permissions.is_some())?;
    drop(file);
    fs::remove_file(temporary)
}

/// `path` with the links in its directory resolved once, so that changing one
/// of them no longer changes which directory it names, and a hold on that
/// directory.
fn settle(path: &Path) -> io::Result<(PathBuf, Option<File>)> {
    // On Windows this also drops the trailing dots and spaces that a resolved
    // path would take literally.
    let path = std::path::absolute(path)?;
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "it does not name a file",
        ));
    };
    // Some Windows filesystems cannot resolve a path, and a directory may not
    // allow being held. The check before the rename does not need either.
    let directory = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let held = hold(&directory);
    Ok((directory.join(name), held))
}

/// While this is open, Windows lets nobody delete or rename the directory or
/// one above it. A directory that is not empty cannot become a junction, and
/// the temporary file is in this one.
#[cfg(windows)]
fn hold(directory: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_AND_WRITE: u32 = 0x1 | 0x2;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_AND_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)
        .ok()
}

#[cfg(not(windows))]
fn hold(_directory: &Path) -> Option<File> {
    None
}

/// The permissions the new file takes over from the file at `path`, if there
/// is one. An error if what is there must not be replaced.
fn replaced_permissions(path: &Path) -> io::Result<Option<fs::Permissions>> {
    // The path itself, not what a link there points to.
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(found) if found.is_symlink() => Ok(None),
        Ok(found) if found.is_file() => {
            // A rename needs no permission on the file it replaces. Opening
            // it, without truncating it, keeps a write-protected file safe.
            OpenOptions::new().write(true).open(path)?;
            Ok(Some(found.permissions()))
        }
        Ok(_) => Err(io::Error::new(
            ErrorKind::InvalidInput,
            "it is not a regular file",
        )),
    }
}

fn replace_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    may_replace: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let permissions = replaced_permissions(path)?;
    let (temporary, mut file) = create_beside(path, permissions.is_some())?;
    // The permissions come first, so that a private file's new contents are
    // never readable by others (#91).
    let written = permissions
        .map_or(Ok(()), |p| file.set_permissions(p))
        .and_then(|()| write(&mut file))
        // On the disk before the rename, so that a crash cannot leave the
        // new name on missing bytes.
        .and_then(|()| file.sync_all());
    // Windows does not rename every file that is open.
    drop(file);
    let replaced = written
        .and_then(|()| may_replace())
        .and_then(|()| fs::rename(&temporary, path));
    if replaced.is_err() {
        // The first error is the one to report.
        let _ = fs::remove_file(&temporary);
    }
    replaced
}

/// A new, empty file in the directory of `path`: a rename does not cross
/// filesystems. `create_new` never opens a file or a link that exists.
///
/// With `private`, only its owner can open it, until it is given other
/// permissions: whoever opens it before that can read what is written after.
/// Off Unix it has no effect.
fn create_beside(path: &Path, private: bool) -> io::Result<(PathBuf, File)> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut attempt = 0u32;
    loop {
        let name = format!(".erofs-output-{}-{attempt}.tmp", std::process::id());
        let temporary = path.with_file_name(name);
        match options.open(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 1000 => attempt += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_failed_write_leaves_the_earlier_output_whole() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::write(&output, b"earlier").unwrap();
        replace_with(
            &output,
            |file| {
                file.write_all(b"half of the")?;
                Err(io::Error::other("the disk is full"))
            },
            || Ok(()),
        )
        .expect_err("the write failed");
        assert_eq!(fs::read(&output).unwrap(), b"earlier");
        assert_eq!(names(dir.path()), ["output"]);
    }

    #[test]
    fn a_failed_write_creates_no_output() {
        let dir = tempfile::tempdir().unwrap();
        replace_with(
            &dir.path().join("output"),
            |file| {
                file.write_all(b"half of the")?;
                Err(io::Error::other("the disk is full"))
            },
            || Ok(()),
        )
        .expect_err("the write failed");
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn a_leftover_temporary_file_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        let (leftover, _) = create_beside(&output, false).unwrap();
        fs::write(&leftover, b"leftover").unwrap();
        replace_file_with(&output, |file| file.write_all(b"new"), None).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert_eq!(fs::read(&leftover).unwrap(), b"leftover");
    }

    /// The directory is swapped as late as it can be: after everything but
    /// the check and the rename.
    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_during_the_write_does_not_cost_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, out) = (dir.path().join("disk.img"), dir.path().join("out"));
        fs::write(&disk, b"the image").unwrap();
        fs::create_dir(&out).unwrap();
        let image = ImageFile::new(&disk).unwrap();
        let output = out.join("disk.img");
        let swap = |_: &mut File| {
            fs::rename(&out, dir.path().join("old"))?;
            std::os::unix::fs::symlink(dir.path(), &out)
        };
        replace_with(&output, swap, || image.refuse_to_replace(&output))
            .expect_err("the path names the image");
        assert_eq!(fs::read(&disk).unwrap(), b"the image");
    }

    /// The hold is what keeps the check true until the rename.
    #[cfg(windows)]
    #[test]
    fn a_directory_cannot_be_swapped_while_it_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let (out, old) = (dir.path().join("out"), dir.path().join("old"));
        fs::create_dir(&out).unwrap();
        let (_, held) = settle(&out.join("disk.img")).unwrap();
        assert!(held.is_some());
        fs::rename(&out, &old).expect_err("it is held");
        fs::remove_dir(&out).expect_err("it is held");
        drop(held);
        fs::rename(&out, &old).expect("it is not held");
    }

    #[cfg(unix)]
    #[test]
    fn an_earlier_output_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::write(&output, b"earlier").unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600)).unwrap();
        replace_file_with(&output, |file| file.write_all(b"new"), None).unwrap();
        let mode = fs::metadata(&output).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// Asked inside the write: a mode that is right only afterwards has let
    /// others read the new contents meanwhile (#91).
    #[cfg(unix)]
    #[test]
    fn a_private_output_is_private_while_it_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::write(&output, b"earlier").unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600)).unwrap();
        let mut during = None;
        replace_with(
            &output,
            |file| {
                during = Some(file.metadata()?.permissions().mode() & 0o777);
                file.write_all(b"new")
            },
            || Ok(()),
        )
        .unwrap();
        assert_eq!(during.map(|m| format!("{m:o}")).as_deref(), Some("600"));
        assert_eq!(fs::read(&output).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn a_private_temporary_file_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (_, file) = create_beside(&dir.path().join("output"), true).unwrap();
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }

    /// Only an output that replaces a file takes its mode from one.
    /// On Windows a destination's DACL is not part of `fs::Permissions`, so
    /// the old replacement inherited the directory's DACL instead. The
    /// destination here has a restricted protected DACL inside a permissive
    /// directory, and must still have it after replacement.
    #[cfg(all(windows, feature = "mount"))]
    #[test]
    fn a_restricted_dacl_destination_keeps_its_dacl_across_replacement() {
        use windows::core::{BOOL, PCWSTR};
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
            SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows::Win32::Security::{
            GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        };

        fn wide(path: &Path) -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }

        fn set_dacl(path: &Path, sddl: &str) {
            let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl_wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )
            }
            .expect("parse SDDL");
            let mut present = BOOL(0);
            let mut acl: *mut ACL = std::ptr::null_mut();
            let mut defaulted = BOOL(0);
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
            }
            .expect("read DACL from SDDL");
            let path_wide = wide(path);
            let err = unsafe {
                SetNamedSecurityInfoW(
                    PCWSTR(path_wide.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(acl as *const ACL),
                    None,
                )
            };
            assert_eq!(
                err, ERROR_SUCCESS,
                "SetNamedSecurityInfoW failed: {}",
                err.0
            );
            unsafe {
                let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            }
        }

        fn dacl_sddl(path: &Path) -> String {
            let path_wide = wide(path);
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let err = unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(path_wide.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                    &mut descriptor,
                )
            };
            assert_eq!(
                err, ERROR_SUCCESS,
                "GetNamedSecurityInfoW failed: {}",
                err.0
            );
            let mut text = windows::core::PWSTR(std::ptr::null_mut());
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    None,
                )
            }
            .expect("convert DACL to SDDL");
            let mut len = 0usize;
            unsafe {
                while *text.0.add(len) != 0 {
                    len += 1;
                }
            }
            let sddl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text.0, len) });
            unsafe {
                let _ = LocalFree(Some(HLOCAL(text.0.cast())));
                let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            }
            sddl
        }

        let dir = tempfile::tempdir().unwrap();
        // The directory is permissive: a new file that inherits from it is
        // writable by Everyone.
        set_dacl(dir.path(), "D:P(A;OICI;FA;;;WD)");
        let output = dir.path().join("output");
        fs::write(&output, b"earlier").unwrap();
        // The destination is restricted: owner full control, Everyone read.
        set_dacl(&output, "D:P(A;;FA;;;OW)(A;;GRGX;;;WD)");

        replace_with(&output, |file| file.write_all(b"new"), || Ok(())).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        let after = dacl_sddl(&output);
        assert!(
            after.contains("D:P(A;;FA;;;OW)(A;;GRGX;;;WD)"),
            "the destination's protected DACL was not preserved: {after}"
        );

        // A new output in the same permissive directory is owner-only too.
        let fresh = dir.path().join("fresh");
        replace_with(&fresh, |file| file.write_all(b"private"), || Ok(())).unwrap();
        let fresh_sddl = dacl_sddl(&fresh);
        assert!(
            fresh_sddl.contains("D:P(A;;FA;;;OW)"),
            "a new output inherited permissions from the directory: {fresh_sddl}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_first_output_has_the_default_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (output, plain) = (dir.path().join("output"), dir.path().join("plain"));
        replace_file_with(&output, |file| file.write_all(b"new"), None).unwrap();
        fs::write(&plain, b"new").unwrap();
        let mode = |path| fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&output), mode(&plain));
    }
}
