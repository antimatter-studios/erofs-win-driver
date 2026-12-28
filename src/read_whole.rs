//! Reading a whole file whose size the image states.
//!
//! The size is the image's claim, and an extended inode has 64 bits to make
//! it in. Allocating it up front lets a corrupt image panic the driver, or
//! take the machine's memory, before a byte is read (#107). It cannot be
//! checked against the image's length either: holes and compression both
//! make a file larger than the image that holds it. So the buffer grows only
//! as bytes arrive, and a size the image does not back ends in a read error.

use fs_erofs::{Error, Filesystem, Inode, Result};

/// The first read, and the least the buffer grows by.
const FIRST_READ: usize = 1 << 20;

/// The most bytes one whole-file read (or one staged tree) may hold. A
/// sparse or malicious image can declare more than a SYSTEM mount helper
/// should allocate; the read path is bounded so it fails cleanly instead.
pub(crate) const MAX_READ_WHOLE_BYTES: u64 = 64 << 20;

/// Read all of `inode`'s content.
///
/// The buffer at most doubles with each read that succeeds, so it never
/// exceeds twice what the image has already yielded, or [`FIRST_READ`].
///
/// # Errors
///
/// Whatever [`Filesystem::read_file`] returns; `BadInode` for a size no
/// buffer can hold or one over [`MAX_READ_WHOLE_BYTES`]; and an
/// out-of-memory I/O error when the allocator refuses.
pub fn read_whole(fs: &Filesystem, inode: &Inode) -> Result<Vec<u8>> {
    if inode.size > MAX_READ_WHOLE_BYTES {
        return Err(Error::BadInode("file is larger than the read limit"));
    }
    let size = usize::try_from(inode.size)
        .ok()
        .filter(|&size| isize::try_from(size).is_ok())
        .ok_or(Error::BadInode("file size is larger than memory can hold"))?;
    let mut content = Vec::new();
    while content.len() < size {
        let start = content.len();
        let end = size.min(start.saturating_mul(2).max(FIRST_READ));
        content
            .try_reserve_exact(end - start)
            .map_err(|_| fs_core::Error::Io(std::io::ErrorKind::OutOfMemory.into()))?;
        content.resize(end, 0);
        fs.read_file(inode, start as u64, &mut content[start..])?;
    }
    Ok(content)
}
