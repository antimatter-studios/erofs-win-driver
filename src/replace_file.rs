//! Writes a dismount output without writing through what is at its path (#68).
//!
//! The path was chosen before the mount. By the dismount it can be a link to
//! the mounted image, and opening it to write would truncate the image.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Make `path` a new file holding what `write` writes.
///
/// It writes to a new file in the same directory, which is then renamed over
/// `path`. A link there is replaced and what it points to is left alone.
/// On an error, whatever was at `path` is still there and whole.
pub(crate) fn replace_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // The path itself, not what a link there points to.
    let permissions = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
        Ok(found) if found.is_symlink() => None,
        Ok(found) if found.is_file() => {
            // A rename needs no permission on the file it replaces. Opening
            // it, without truncating it, keeps a write-protected file safe.
            OpenOptions::new().write(true).open(path)?;
            Some(found.permissions())
        }
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "it is not a regular file",
            ))
        }
    };
    let (temporary, mut file) = create_beside(path)?;
    let written = write(&mut file)
        .and_then(|()| permissions.map_or(Ok(()), |p| file.set_permissions(p)))
        // On the disk before the rename, so that a crash cannot leave the
        // new name on missing bytes.
        .and_then(|()| file.sync_all());
    // Windows does not rename every file that is open.
    drop(file);
    let replaced = written.and_then(|()| fs::rename(&temporary, path));
    if replaced.is_err() {
        // The first error is the one to report.
        let _ = fs::remove_file(&temporary);
    }
    replaced
}

/// A new, empty file in the directory of `path`: a rename does not cross
/// filesystems. `create_new` never opens a file or a link that exists.
fn create_beside(path: &Path) -> io::Result<(PathBuf, File)> {
    let mut attempt = 0u32;
    loop {
        let name = format!(".erofs-output-{}-{attempt}.tmp", std::process::id());
        let temporary = path.with_file_name(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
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

    fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
        replace_with(path, |file| file.write_all(bytes))
    }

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
        replace_with(&output, |file| {
            file.write_all(b"half of the")?;
            Err(io::Error::other("the disk is full"))
        })
        .expect_err("the write failed");
        assert_eq!(fs::read(&output).unwrap(), b"earlier");
        assert_eq!(names(dir.path()), ["output"]);
    }

    #[test]
    fn a_failed_write_creates_no_output() {
        let dir = tempfile::tempdir().unwrap();
        replace_with(&dir.path().join("output"), |file| {
            file.write_all(b"half of the")?;
            Err(io::Error::other("the disk is full"))
        })
        .expect_err("the write failed");
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn a_leftover_temporary_file_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        let (leftover, _) = create_beside(&output).unwrap();
        fs::write(&leftover, b"leftover").unwrap();
        replace_file(&output, b"new").unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert_eq!(fs::read(&leftover).unwrap(), b"leftover");
    }

    #[cfg(unix)]
    #[test]
    fn an_earlier_output_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::write(&output, b"earlier").unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600)).unwrap();
        replace_file(&output, b"new").unwrap();
        let mode = fs::metadata(&output).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
