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
    let existing = replaced_attributes(&path)?;
    let security = existing.as_ref().map(|e| &e.security);
    let (temporary, file) =
        create_beside_with(&path, existing.is_some() || cfg!(windows), security)?;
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

/// What the new file takes over from the file at `path`, if there is one.
/// Besides permissions, on Windows that includes the destination's DACL and
/// whether it is protected from inheritance.
struct ExistingFile {
    permissions: fs::Permissions,
    security: ReplacementSecurity,
}

#[cfg(not(windows))]
struct ReplacementSecurity;

/// The attributes the new file takes over from the file at `path`, if there
/// is one. An error if what is there must not be replaced.
fn replaced_attributes(path: &Path) -> io::Result<Option<ExistingFile>> {
    // The path itself, not what a link there points to.
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(found) if found.is_symlink() => Ok(None),
        Ok(found) if found.is_file() => {
            // A rename needs no permission on the file it replaces. Opening
            // it, without truncating it, keeps a write-protected file safe.
            OpenOptions::new().write(true).open(path)?;
            #[cfg(windows)]
            let security = ReplacementSecurity(
                windows_security::WindowsSecurityDescriptor::capture_dacl(path)?,
            );
            #[cfg(not(windows))]
            let security = ReplacementSecurity;
            Ok(Some(ExistingFile {
                permissions: found.permissions(),
                security,
            }))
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
    let existing = replaced_attributes(path)?;
    let security = existing.as_ref().map(|e| &e.security);
    let (temporary, mut file) =
        create_beside_with(path, existing.is_some() || cfg!(windows), security)?;
    // The attributes come first, so that a private file's or a restricted
    // DACL's new contents are never readable by others (#91).
    let written = existing
        .as_ref()
        .map_or(Ok(()), |e| file.set_permissions(e.permissions.clone()))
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
#[cfg(test)]
fn create_beside(path: &Path, private: bool) -> io::Result<(PathBuf, File)> {
    create_beside_with(path, private, None)
}

#[cfg(not(windows))]
fn create_beside_with(
    path: &Path,
    private: bool,
    _security: Option<&ReplacementSecurity>,
) -> io::Result<(PathBuf, File)> {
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

#[cfg(windows)]
mod windows_security {
    use super::{io, ErrorKind, File, Path, PathBuf};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::ptr;

    use windows::core::{Error as WinError, BOOL, PCWSTR};
    use windows::Win32::Foundation::{
        LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_SUCCESS, GENERIC_WRITE, HANDLE,
        HLOCAL,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorLength, ACL,
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, WRITE_DAC,
    };

    /// A self-relative security descriptor copied into our own aligned
    /// allocation, so its internal offsets stay valid after the API's buffer
    /// is freed.
    pub(super) struct WindowsSecurityDescriptor {
        words: Vec<usize>,
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn win32_code(e: &WinError) -> u32 {
        let code = e.code().0 as u32;
        if code & 0xFFFF_0000 == 0x8007_0000 {
            code & 0xFFFF
        } else {
            code
        }
    }

    fn windows_error(e: WinError) -> io::Error {
        io::Error::from_raw_os_error(win32_code(&e) as i32)
    }

    fn win32_error(err: windows::Win32::Foundation::WIN32_ERROR) -> io::Error {
        io::Error::from_raw_os_error(err.0 as i32)
    }

    impl WindowsSecurityDescriptor {
        fn from_psd(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<Self> {
            if descriptor.0.is_null() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "no security descriptor returned",
                ));
            }
            let len = unsafe { GetSecurityDescriptorLength(descriptor) } as usize;
            if len == 0 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "empty security descriptor",
                ));
            }
            let mut words = vec![0usize; len.div_ceil(std::mem::size_of::<usize>())];
            unsafe {
                ptr::copy_nonoverlapping(
                    descriptor.0.cast::<u8>(),
                    words.as_mut_ptr().cast::<u8>(),
                    len,
                );
            }
            let copied = Self { words };
            copied.dacl()?;
            Ok(copied)
        }

        fn as_psd(&self) -> PSECURITY_DESCRIPTOR {
            PSECURITY_DESCRIPTOR(self.words.as_ptr().cast_mut().cast::<c_void>())
        }

        /// The DACL pointer inside this descriptor and whether it is
        /// protected from inheriting from its parent directory.
        fn dacl(&self) -> io::Result<(*const ACL, bool)> {
            let descriptor = self.as_psd();
            let mut present = BOOL(0);
            let mut acl: *mut ACL = ptr::null_mut();
            let mut defaulted = BOOL(0);
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
            }
            .map_err(windows_error)?;
            if !present.as_bool() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "security descriptor has no DACL",
                ));
            }
            let mut control = 0u16;
            let mut revision = 0u32;
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
                .map_err(windows_error)?;
            let protected = control & SE_DACL_PROTECTED.0 != 0;
            Ok((acl as *const ACL, protected))
        }

        /// Capture the DACL of the existing destination file, including
        /// whether inherited ACEs were disabled.
        pub(super) fn capture_dacl(path: &Path) -> io::Result<Self> {
            let wide = wide(path);
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let err = unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(wide.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                    &mut descriptor,
                )
            };
            if err != ERROR_SUCCESS {
                return Err(win32_error(err));
            }
            let copied = Self::from_psd(descriptor);
            unsafe {
                let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            }
            copied
        }

        /// A protected DACL granting full control only to the owner, for a
        /// new output that has no earlier DACL to preserve.
        pub(super) fn owner_only() -> io::Result<Self> {
            let sddl: Vec<u16> = "D:P(A;;FA;;;OW)"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )
            }
            .map_err(windows_error)?;
            let copied = Self::from_psd(descriptor);
            unsafe {
                let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            }
            copied
        }

        /// Apply this descriptor's DACL and protected state to the created
        /// temporary file, before any new bytes are written to it.
        fn apply_to_file(&self, file: &File) -> io::Result<()> {
            let (acl, protected) = self.dacl()?;
            let information = DACL_SECURITY_INFORMATION
                | if protected {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                };
            let handle = HANDLE(file.as_raw_handle() as *mut c_void);
            let err = unsafe {
                SetSecurityInfo(
                    handle,
                    SE_FILE_OBJECT,
                    information,
                    None,
                    None,
                    Some(acl),
                    None,
                )
            };
            if err != ERROR_SUCCESS {
                return Err(win32_error(err));
            }
            Ok(())
        }
    }

    pub(super) fn create_beside_with(
        path: &Path,
        private: bool,
        security: Option<&WindowsSecurityDescriptor>,
    ) -> io::Result<(PathBuf, File)> {
        let default_descriptor = if security.is_none() && private {
            Some(WindowsSecurityDescriptor::owner_only()?)
        } else {
            None
        };
        let descriptor = security.or(default_descriptor.as_ref());
        let attributes =
            descriptor.map(|descriptor| windows::Win32::Security::SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<windows::Win32::Security::SECURITY_ATTRIBUTES>()
                    as u32,
                lpSecurityDescriptor: descriptor.as_psd().0,
                bInheritHandle: BOOL(0),
            });
        let mut attempt = 0u32;
        loop {
            let name = format!(".erofs-output-{}-{attempt}.tmp", std::process::id());
            let temporary = path.with_file_name(name);
            let wide_path = wide(&temporary);
            let created = unsafe {
                CreateFileW(
                    PCWSTR(wide_path.as_ptr()),
                    GENERIC_WRITE.0 | WRITE_DAC.0,
                    FILE_SHARE_NONE,
                    attributes.as_ref().map(|a| a as *const _),
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            match created {
                Ok(handle) => {
                    let file = unsafe { File::from_raw_handle(handle.0) };
                    if let Some(descriptor) = descriptor {
                        if let Err(e) = descriptor.apply_to_file(&file) {
                            drop(file);
                            let _ = std::fs::remove_file(&temporary);
                            return Err(e);
                        }
                    }
                    return Ok((temporary, file));
                }
                Err(e) => {
                    let code = win32_code(&e);
                    if (code == ERROR_FILE_EXISTS.0 || code == ERROR_ALREADY_EXISTS.0)
                        && attempt < 1000
                    {
                        attempt += 1;
                        continue;
                    }
                    return Err(windows_error(e));
                }
            }
        }
    }
}

#[cfg(windows)]
struct ReplacementSecurity(windows_security::WindowsSecurityDescriptor);

#[cfg(windows)]
fn create_beside_with(
    path: &Path,
    private: bool,
    security: Option<&ReplacementSecurity>,
) -> io::Result<(PathBuf, File)> {
    windows_security::create_beside_with(path, private, security.map(|s| &s.0))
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
        let before = dacl_sddl(&output);

        replace_with(&output, |file| file.write_all(b"new"), || Ok(())).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        let after = dacl_sddl(&output);
        assert_eq!(
            after, before,
            "the destination's protected DACL was not preserved"
        );

        // A new output in the same permissive directory is owner-only too.
        let fresh = dir.path().join("fresh");
        replace_with(&fresh, |file| file.write_all(b"private"), || Ok(())).unwrap();
        let fresh_sddl = dacl_sddl(&fresh);
        assert!(
            fresh_sddl.contains("D:P")
                && fresh_sddl.contains("(A;;FA;;;OW)")
                && !fresh_sddl.contains(";;;WD)"),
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
