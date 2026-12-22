//! Keeps `--scratch-sidecar` and `--scratch-rebuild` away from the image
//! being mounted (#63).
//!
//! Nothing here depends on the filesystem or on the overlay.

use anyhow::{bail, Context, Result};
use std::io::ErrorKind;
use std::path::Path;

/// Refuse an `output` path that is `image`, or that is a device. `option` is
/// the flag that named it, for the message.
///
/// The dismount truncates whatever `output` names, so this is to be called
/// before anything is mounted. Files are compared by identity (volume and
/// file index on Windows, device and inode elsewhere), so the spelling of the
/// paths and the links in them do not matter.
///
/// A device is refused whichever image is mounted: a partition and the disk
/// it is on have different names and identities, and share their bytes.
///
/// Whatever exists and cannot be told apart from the image is refused.
pub fn refuse_the_image(image: &Path, option: &str, output: &Path) -> Result<()> {
    match std::fs::metadata(output) {
        // The dismount will create it, so it is no file that exists now.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        // Windows has no metadata for a raw device, and answers with an error.
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "{option} {} is not a file that can be replaced; nothing was mounted",
                    output.display()
                )
            })
        }
        Ok(found) if !found.is_file() => bail!(
            "{option} {} is not a regular file; nothing was mounted",
            output.display()
        ),
        Ok(_) => {}
    }
    // The output is a regular file, and a device is not one.
    if is_device(image) {
        return Ok(());
    }
    match same_file::is_same_file(image, output) {
        Ok(false) => Ok(()),
        Ok(true) => bail!(
            "{option} {} is the image being mounted, and the dismount would \
             overwrite it; nothing was mounted",
            output.display()
        ),
        // An image that is not there is reported by whoever opens it.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| {
            format!(
                "{option} {} cannot be told apart from the image {}; nothing was mounted",
                output.display(),
                image.display()
            )
        }),
    }
}

#[cfg(not(windows))]
fn is_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|found| !found.is_file())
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
