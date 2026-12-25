//! Which file is the mounted image, for a dismount that is about to replace
//! one (#70).
//!
//! Between the mount and the dismount any directory can become a link to
//! another, so a path does not say which file it names. This holds the image
//! open and compares files by identity: volume and file index on Windows,
//! device and inode elsewhere.

use same_file::Handle;
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// The image, as it was found at the mount.
pub(crate) struct ImageFile {
    /// Open, so that the identity is not given to another file. `None` if the
    /// platform would not say.
    identity: Option<Handle>,
    /// The directory entry the image was opened through, without links.
    directory: PathBuf,
    name: OsString,
}

impl ImageFile {
    /// `None` for a device: no file is one, and only files are replaced.
    pub(crate) fn new(image: &Path) -> Option<Self> {
        if is_device(image) {
            return None;
        }
        // The last part is resolved only if it is a link. Resolving a hard
        // link can answer with another of the file's names.
        let entry = match fs::symlink_metadata(image) {
            Ok(found) if found.is_symlink() => fs::canonicalize(image).ok(),
            _ => None,
        }
        .or_else(|| std::path::absolute(image).ok())
        .unwrap_or_else(|| image.to_path_buf());
        let directory = entry.parent().unwrap_or(Path::new("."));
        Some(Self {
            identity: Handle::from_path(image).ok(),
            directory: fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf()),
            name: entry.file_name().unwrap_or_default().to_os_string(),
        })
    }

    /// Refuse if replacing the file at `path` would take the image away.
    ///
    /// A link is replaced and its target kept, so it is allowed, and so is a
    /// hard link while the image is still at the name it was opened by.
    pub(crate) fn refuse_to_replace(&self, path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(found) if !found.is_file() => return Ok(()),
            Ok(_) => {}
        }
        let Some(image) = &self.identity else {
            return Err(io::Error::other(
                "the file there cannot be told apart from the mounted image",
            ));
        };
        if Handle::from_path(path)? != *image || self.is_still_at_another_name(image, path)? {
            return Ok(());
        }
        Err(io::Error::other(
            "that path now names the mounted image, which would be lost",
        ))
    }

    /// Whether the image is still where it was opened, and `path`, which is
    /// the same file, is another directory entry.
    fn is_still_at_another_name(&self, image: &Handle, path: &Path) -> io::Result<bool> {
        let opened = self.directory.join(&self.name);
        match fs::symlink_metadata(&opened) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(found) if !found.is_file() => return Ok(false),
            Ok(_) => {}
        }
        if Handle::from_path(&opened)? != *image {
            return Ok(false);
        }
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(false);
        };
        if Handle::from_path(directory)? != Handle::from_path(&self.directory)? {
            return Ok(true);
        }
        // In one directory, two spellings can be one entry: another case, or
        // a short name. Only the listing tells, so both have to be in it.
        let (mut listed, mut opened_listed) = (false, false);
        for entry in fs::read_dir(directory)? {
            let entry = entry?.file_name();
            listed |= entry == name;
            opened_listed |= entry == self.name;
        }
        Ok(name != self.name && listed && opened_listed)
    }
}

#[cfg(not(windows))]
fn is_device(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|found| !found.is_file())
}

/// `\\.\PhysicalDrive1`, `\\.\X:` or `\\?\Volume{...}`: a device namespace
/// path with nothing after the device. `\\.\C:\disk.img` is a file.
#[cfg(windows)]
fn is_device(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    text.strip_prefix(r"\\.\")
        .or_else(|| text.strip_prefix(r"\\?\"))
        .is_some_and(|device| !device.is_empty() && !device.contains('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> (tempfile::TempDir, PathBuf, ImageFile) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        fs::write(&path, b"the image").unwrap();
        let image = ImageFile::new(&path).expect("a file is not a device");
        (dir, path, image)
    }

    #[test]
    fn the_image_is_refused_and_other_files_are_not() {
        let (dir, path, image) = image();
        let other = dir.path().join("other");
        image.refuse_to_replace(&other).expect("nothing is there");
        fs::write(&other, b"the image").unwrap();
        image.refuse_to_replace(&other).expect("another file");
        image.refuse_to_replace(&path).expect_err("the image");
    }

    #[test]
    fn an_image_that_was_moved_is_refused_at_its_new_name() {
        let (dir, path, image) = image();
        let moved = dir.path().join("moved.img");
        fs::rename(&path, &moved).unwrap();
        image.refuse_to_replace(&moved).expect_err("the image");
        // Another file at the old name does not make the new one spare.
        fs::write(&path, b"another").unwrap();
        image.refuse_to_replace(&moved).expect_err("the image");
        image.refuse_to_replace(&path).expect("another file");
    }

    #[test]
    fn a_hard_link_is_replaced_only_while_the_image_keeps_its_name() {
        let (dir, path, image) = image();
        fs::create_dir(dir.path().join("sub")).unwrap();
        for link in ["link", "sub/disk.img"] {
            let link = dir.path().join(link);
            fs::hard_link(&path, &link).unwrap();
            image.refuse_to_replace(&link).expect("a spare name");
            image.refuse_to_replace(&path).expect_err("its own name");
        }
        fs::remove_file(&path).unwrap();
        image
            .refuse_to_replace(&dir.path().join("link"))
            .expect_err("the image is only at its links now");
    }

    #[test]
    fn a_file_is_refused_when_the_image_has_no_identity() {
        let (dir, path, mut image) = image();
        image.identity = None;
        image.refuse_to_replace(&path).expect_err("unknown");
        let missing = dir.path().join("missing");
        image.refuse_to_replace(&missing).expect("nothing is there");
    }

    #[cfg(windows)]
    #[test]
    fn another_case_of_the_images_name_is_refused() {
        let (dir, _, image) = image();
        image
            .refuse_to_replace(&dir.path().join("DISK.IMG"))
            .expect_err("the image");
    }
}
