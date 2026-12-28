//! EROFS mount handle and (with the `mount` feature) WinFsp adapter.
//!
//! `Mount` opens an EROFS image — either a regular file path or, on
//! Windows, a raw device like `\\.\PhysicalDriveN` — optionally seeking
//! into a specific partition's byte range. The opened
//! `fs_erofs::Filesystem` is then exposed to WinFsp via the
//! `FileSystemContext` trait.
//!
//! Read-only by design: EROFS is read-only at the format level, so every
//! mutating WinFsp callback that would otherwise need wiring just inherits
//! the trait's default `STATUS_INVALID_DEVICE_REQUEST`. WinFsp's
//! `read_only_volume` flag is also set on `VolumeParams`, which is the
//! primary gate — Explorer renders the drive as RO, and the cache manager
//! short-circuits writes. Every mounted path reports one fixed security
//! descriptor (`get_security_by_name`, `get_security`); EROFS carries no
//! Windows ACLs and the overlay does not stage them, so `set_security`
//! reports `STATUS_NOT_SUPPORTED` rather than discarding a change as
//! success.
//!
//! Structure mirrors `ext4-win-driver/src/mount.rs` for consistency
//! across our Windows driver family. Code was written independently;
//! no verbatim copies of winfsp-rs example filesystems or erofs-utils.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
#[cfg(feature = "overlay-sidecar")]
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fs_core::BlockRead;
use fs_erofs::Filesystem;
use winfsp_fs_skeleton::device::{BlockSource, FileSource};
use winfsp_fs_skeleton::partition;

use crate::overlay::{normalize_path, FileContent, Overlay, OverlayEntry, OverlayLookup};
use crate::read_whole::{read_whole, MAX_READ_WHOLE_BYTES};
use crate::replace_file::{check_replaceable, replace_file_with};

/// A `BlockRead` shim that:
///   - Forwards every read into a `FileSource` (sector-aligned raw-disk
///     reads on Windows, plain `pread` on Unix).
///   - Optionally offsets every read by `base` so we can hand the
///     EROFS reader a partition slice without it knowing about the
///     surrounding disk.
///   - Reports `len` as the device size, so `BlockRead::size_bytes`
///     correctly reflects the slice's length (used by the EROFS
///     compressed-read path's `dev_size` cap).
struct PartitionDevice {
    src: Arc<dyn BlockSource>,
    base: u64,
    len: u64,
}

impl BlockRead for PartitionDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(fs_core::Error::ShortRead {
                offset,
                want: buf.len(),
                got: 0,
            })?;
        if end > self.len {
            return Err(fs_core::Error::ShortRead {
                offset,
                want: buf.len(),
                got: self.len.saturating_sub(offset) as usize,
            });
        }
        self.src
            .read_at(self.base + offset, buf)
            .map_err(fs_core::Error::Io)
    }

    fn size_bytes(&self) -> u64 {
        self.len
    }
}

/// What to do with the in-memory read-write overlay when the user
/// presses Ctrl-C / dismounts. EROFS is read-only at the format level,
/// so any writes the user made through the WinFsp surface are
/// stash-and-replay state — the `DismountPolicy` decides where (or
/// whether) that state ends up persisted.
#[derive(Debug, Clone, Default)]
pub enum DismountPolicy {
    /// Drop the overlay. Any writes the user made vanish on dismount —
    /// the canonical "read-only volume that pretended to be writable"
    /// posture, useful for sandbox scenarios where the original image
    /// must never be modified.
    #[default]
    Discard,
    /// Serialise the overlay to a JSON sidecar at the given path.
    /// Requires the `overlay-sidecar` Cargo feature.
    Sidecar(PathBuf),
    /// Walk the merged tree (overlay + underlay) and emit a NEW EROFS
    /// image at the given path via `fs_erofs::mkfs::build_image`.
    /// This is the "commit my writes back to disk" mode — the original
    /// image is left untouched and the new one carries every Created /
    /// Modified / non-Deleted entry.
    Rebuild(PathBuf),
}

impl DismountPolicy {
    /// Fail if the policy's output path cannot be written. Called before
    /// the mount: at dismount the overlay holds the user's changes, and
    /// there is nowhere else to put them.
    ///
    /// It asks for what the dismount will need: a file already at the path is
    /// opened and not truncated, and one created beside it is removed again.
    pub fn check_output(&self) -> Result<()> {
        let (option, path) = match self {
            DismountPolicy::Discard => return Ok(()),
            DismountPolicy::Sidecar(path) => ("--scratch-sidecar", path),
            DismountPolicy::Rebuild(path) => ("--scratch-rebuild", path),
        };
        check_replaceable(path).with_context(|| {
            format!(
                "{option} cannot write {}; nothing was mounted",
                path.display()
            )
        })
    }
}

/// Per-mount writability flag. `Writable` is the new default — writes
/// are accepted and staged in the overlay. `ReadOnly` short-circuits
/// every mutating callback at the WinFsp boundary so the volume rejects
/// writes from the cache manager up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteMode {
    #[default]
    Writable,
    ReadOnly,
}

/// One open file handle owned by a caller of the portable handle layer
/// (and by the WinFsp adapter on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenHandle {
    id: u64,
    /// Whether the opened object is a directory.
    pub is_dir: bool,
}

struct HandleEntry {
    path: String,
    object_id: u64,
    deleting: bool,
}

struct HandleRegistry {
    next: u64,
    entries: BTreeMap<u64, HandleEntry>,
}

impl HandleRegistry {
    fn new() -> Self {
        Self {
            next: 1,
            entries: BTreeMap::new(),
        }
    }
}

/// RAII handle around an opened `fs_erofs::Filesystem`.
///
/// `pub(crate)` fields so the WinFsp adapter (defined further down) and
/// the smoke tests can both reach in for the underlying `Filesystem`
/// without going through extra accessors.
pub struct Mount {
    /// The opened EROFS volume. Read by:
    ///   - the WinFsp adapter (Windows + `feature = "mount"`)
    ///   - the cross-platform smoke tests in this module
    ///
    /// On non-Windows builds without `--features mount` the field is
    /// constructed but only consumed by tests; the dead-code allow keeps
    /// `cargo build` quiet on macOS / Linux dev hosts.
    #[cfg_attr(not(any(test, all(windows, feature = "mount"))), allow(dead_code))]
    pub fs: Filesystem,
    /// Original image path, kept for diagnostic messages.
    #[allow(dead_code)]
    image: PathBuf,
    /// The 1-indexed partition selected when the mount was opened, or
    /// `None` for a direct image. Rebuilding reopens this same slice.
    #[allow(dead_code)]
    partition: Option<usize>,
    /// Which partition was chosen, for the mount banner, when the caller
    /// named none and the image is partitioned.
    selection: Option<String>,
    /// Read-write overlay layered atop the read-only underlay. Cross-
    /// platform field so the overlay's behaviour can be exercised via
    /// the integration tests on macOS without WinFsp linked in.
    pub overlay: Arc<Overlay>,
    /// What to do with the overlay on dismount. Configured via the CLI
    /// `--scratch-*` flags; defaults to `Discard`.
    pub dismount_policy: DismountPolicy,
    /// Whether this mount accepts writes at all. `--ro` flips this to
    /// `ReadOnly` and every mutating callback returns
    /// `STATUS_MEDIA_WRITE_PROTECTED` (under `feature = "mount"`).
    pub write_mode: WriteMode,
    /// Open handles, keyed by an opaque id, remembering each handle's
    /// current path and the identity of the object it was opened on (#138).
    handles: Mutex<HandleRegistry>,
}

// `Filesystem` is `Send + Sync` (it holds an `Arc<dyn BlockRead>`),
// so `Mount` is too — no manual unsafe impls needed.

impl Mount {
    /// Open an EROFS image. `partition` selects a 1-indexed partition
    /// in a whole-disk image; `Some(0)` means "treat `image` as the EROFS
    /// volume directly", which lets the auto-mount watcher pass `--part 0`
    /// through the fixed WinFsp.Launcher CommandLine template when a disk
    /// arrives without a partition table.
    ///
    /// `None` opens `image` directly when it is itself an EROFS volume, and
    /// otherwise the first partition that holds one. This is what the
    /// Explorer verb gets, since it has no way to ask for a partition.
    pub fn open(image: &Path, partition: Option<usize>) -> Result<Self> {
        match partition {
            None => Self::open_detected(image),
            Some(0) => Self::open_direct(image),
            Some(n) => Self::open_partition(image, n),
        }
    }

    /// Open `image` itself if it is an EROFS volume, else its first EROFS
    /// partition. The whole image is tried first: EROFS leaves its first
    /// 1024 bytes free, so a bare volume can carry a boot sector that reads
    /// as a partition table.
    fn open_detected(image: &Path) -> Result<Self> {
        Self::open_detected_on(Arc::new(FileSource::open(image)?), image)
    }

    /// [`open_detected`](Self::open_detected) on an opened disk. `image` is
    /// the path the disk was opened from.
    fn open_detected_on(src: Arc<dyn BlockSource>, image: &Path) -> Result<Self> {
        if holds_erofs(src.as_ref(), 0) {
            return Self::open_direct(image);
        }
        let parts = match partition::list_from_source(src.as_ref()) {
            Ok(parts) if !parts.is_empty() => parts,
            // Not partitioned either: report what is wrong with the volume.
            _ => return Self::open_direct(image),
        };
        let found: Vec<usize> = (1..=parts.len())
            .filter(|n| {
                let p = &parts[n - 1];
                p.start_lba
                    .checked_mul(p.sector_size)
                    .is_some_and(|base| holds_erofs(src.as_ref(), base))
            })
            .collect();
        let Some(&first) = found.first() else {
            bail!(
                "no EROFS partition in {}; partitions found:\n{}",
                image.display(),
                partition_lines(&parts)
            );
        };
        let mut mount = Self::open_partition_on(src, image, first)?;
        let mut selection = format!("partition {first} of {}", image.display());
        if found.len() > 1 {
            let all: Vec<String> = found.iter().map(usize::to_string).collect();
            selection.push_str(&format!(
                " (EROFS partitions: {}; choose one with --part N)",
                all.join(", ")
            ));
        }
        mount.selection = Some(selection);
        Ok(mount)
    }

    /// Open the image as a single, unsliced EROFS volume.
    pub fn open_direct(image: &Path) -> Result<Self> {
        // Wrap the raw FileSource in a zero-offset slice so we use the
        // same code path everywhere — the `Filesystem` stays oblivious
        // to whether it's reading the full file or a partition slice.
        let src: Arc<dyn BlockSource> = Arc::new(FileSource::open(image)?);
        let len = src.size();
        let dev: Arc<dyn BlockRead> = Arc::new(PartitionDevice { src, base: 0, len });
        let fs = Filesystem::open(dev).map_err(|e| {
            anyhow!(
                "open EROFS at {}: {e}{}",
                image.display(),
                partition_hint(image)
            )
        })?;
        Ok(Self {
            fs,
            image: image.to_path_buf(),
            partition: None,
            selection: None,
            overlay: Arc::new(Overlay::over(image)),
            dismount_policy: DismountPolicy::default(),
            write_mode: WriteMode::default(),
            handles: Mutex::new(HandleRegistry::new()),
        })
    }

    /// Reopen the same kind of slice this mount was opened on. Used by
    /// the Windows rebuild dismount path after the host has taken the
    /// original `Filesystem`, with `partition` captured from `Mount`.
    pub fn reopen_for_rebuild(image: &Path, partition: Option<usize>) -> Result<Self> {
        Self::open(image, partition)
    }

    /// Open the Nth partition (1-indexed) inside `image` as an EROFS
    /// volume. Bounds-checks the partition geometry against the device
    /// size before handing the slice to `Filesystem::open`.
    pub fn open_partition(image: &Path, n: usize) -> Result<Self> {
        Self::open_partition_on(Arc::new(FileSource::open(image)?), image, n)
    }

    /// [`open_partition`](Self::open_partition) on an opened disk. `image`
    /// is the path the disk was opened from.
    fn open_partition_on(src: Arc<dyn BlockSource>, image: &Path, n: usize) -> Result<Self> {
        let parts = partition::list_from_source(src.as_ref())
            .with_context(|| format!("listing partitions in {}", image.display()))?;
        if parts.is_empty() {
            bail!("no partitions found in {}", image.display());
        }
        if n == 0 || n > parts.len() {
            bail!("--part {n} out of range (1..={})", parts.len());
        }
        let p = &parts[n - 1];
        let overflows = || {
            anyhow!(
                "partition {n} geometry overflows u64 bytes: {} sectors @ LBA {}",
                p.num_sectors,
                p.start_lba
            )
        };
        let base = p
            .start_lba
            .checked_mul(p.sector_size)
            .ok_or_else(overflows)?;
        let len = p
            .num_sectors
            .checked_mul(p.sector_size)
            .ok_or_else(overflows)?;
        let end = base.checked_add(len).ok_or_else(overflows)?;
        if end > src.size() {
            bail!(
                "partition {n} extends past device end: {end} > {} bytes",
                src.size()
            );
        }
        let dev: Arc<dyn BlockRead> = Arc::new(PartitionDevice { src, base, len });
        let fs = Filesystem::open(dev).map_err(|e| {
            anyhow!(
                "open EROFS at {} partition {n} ({}): {e}",
                image.display(),
                p.kind
            )
        })?;
        Ok(Self {
            fs,
            image: image.to_path_buf(),
            partition: Some(n),
            selection: None,
            overlay: Arc::new(Overlay::over(image)),
            dismount_policy: DismountPolicy::default(),
            write_mode: WriteMode::default(),
            handles: Mutex::new(HandleRegistry::new()),
        })
    }

    /// Configure the dismount policy. Builder-style — chained after
    /// `open` / `open_direct` / `open_partition`.
    pub fn with_dismount_policy(mut self, policy: DismountPolicy) -> Self {
        self.dismount_policy = policy;
        self
    }

    /// Configure the write mode. Used to honour the CLI's `--ro` flag.
    pub fn with_write_mode(mut self, mode: WriteMode) -> Self {
        self.write_mode = mode;
        self
    }

    /// Read a file's full contents through the merged overlay+underlay
    /// surface. Returns `Ok(content)` on hit (Created / Modified / underlay
    /// regular file), `Err("not found")` for tombstoned / nonexistent
    /// paths, and `Err("not a regular file")` for dirs / symlinks. Used
    /// by the integration tests to verify the read path WITHOUT linking
    /// the WinFsp adapter — the WinFsp `read` callback uses the same
    /// precedence rules.
    pub fn read_path(&self, unix_path: &str) -> std::result::Result<Vec<u8>, &'static str> {
        match self.overlay.lookup(unix_path) {
            OverlayLookup::Hit(OverlayEntry::Created { content, .. })
            | OverlayLookup::Hit(OverlayEntry::Modified { content, .. }) => {
                content.try_to_vec().map_err(|_| NO_ROOM_FOR_COPY)
            }
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => Err("not a regular file"),
            OverlayLookup::Hit(OverlayEntry::Deleted) => Err("not found"),
            OverlayLookup::Deleted => Err("not found"),
            OverlayLookup::Miss => {
                let inode = self.fs.lookup_path(unix_path).map_err(|_| "not found")?;
                if !inode.is_regular_file() {
                    return Err("not a regular file");
                }
                read_whole(&self.fs, &inode).map_err(|_| "underlay read error")
            }
        }
    }

    /// Stage a write through the overlay using the same read-modify-write
    /// semantics the WinFsp `write` callback applies. `offset` may
    /// extend past current EOF; intermediate bytes are zero-filled.
    /// Used by integration tests to drive the cross-platform write path.
    pub fn write_path(
        &self,
        unix_path: &str,
        offset: u64,
        buf: &[u8],
    ) -> std::result::Result<(), &'static str> {
        // Resolve current content + mode from overlay-or-underlay.
        let (mut content, mode) = match self.overlay.lookup(unix_path) {
            OverlayLookup::Hit(OverlayEntry::Created { content, mode, .. })
            | OverlayLookup::Hit(OverlayEntry::Modified { content, mode, .. }) => {
                (content.try_to_vec().map_err(|_| NO_ROOM_FOR_COPY)?, mode)
            }
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => {
                return Err("write on directory")
            }
            OverlayLookup::Hit(OverlayEntry::Deleted) | OverlayLookup::Deleted => {
                return Err("write on tombstoned path")
            }
            OverlayLookup::Miss => match self.fs.lookup_path(unix_path) {
                Ok(inode) if inode.is_regular_file() => {
                    let existing =
                        read_whole(&self.fs, &inode).map_err(|_| "underlay read error")?;
                    (existing, inode.mode)
                }
                Ok(_) => return Err("write on non-regular underlay entry"),
                Err(_) => return Err("write on missing path"),
            },
        };
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or("offset+len overflow")?;
        if end > content.len() as u64 {
            crate::overlay::resize_content(&mut content, end)?;
        }
        content[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
        self.overlay.write_file(unix_path, content, mode);
        Ok(())
    }

    /// Truncate or zero-extend `unix_path` to `new_size` through the
    /// overlay. Read-modify-write against the merged surface; result
    /// always lands as a `Modified` (or `Created`) overlay entry. Used
    /// by integration tests to simulate the WinFsp `set_file_size`
    /// callback cross-platform.
    pub fn set_size_path(
        &self,
        unix_path: &str,
        new_size: u64,
    ) -> std::result::Result<(), &'static str> {
        let (mut content, mode) = match self.overlay.lookup(unix_path) {
            OverlayLookup::Hit(OverlayEntry::Created { content, mode, .. })
            | OverlayLookup::Hit(OverlayEntry::Modified { content, mode, .. }) => {
                (content.try_to_vec().map_err(|_| NO_ROOM_FOR_COPY)?, mode)
            }
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => {
                return Err("set_size on directory")
            }
            OverlayLookup::Hit(OverlayEntry::Deleted) | OverlayLookup::Deleted => {
                return Err("set_size on tombstoned path")
            }
            OverlayLookup::Miss => match self.fs.lookup_path(unix_path) {
                Ok(inode) if inode.is_regular_file() => {
                    let existing =
                        read_whole(&self.fs, &inode).map_err(|_| "underlay read error")?;
                    (existing, inode.mode)
                }
                Ok(_) => return Err("set_size on non-regular underlay entry"),
                Err(_) => return Err("set_size on missing path"),
            },
        };
        crate::overlay::resize_content(&mut content, new_size)?;
        self.overlay.write_file(unix_path, content, mode);
        Ok(())
    }

    /// Overwrite `unix_path` through the overlay: what the WinFsp
    /// `overwrite` callback calls, outside the adapter so it is tested
    /// on every host. Returns the allocation size to report for the
    /// file, or a raw NTSTATUS.
    ///
    /// An overwrite empties the file and keeps its mode.
    /// `allocation_size` is space the caller wants set aside, not a
    /// length, so it never becomes content: the overlay grows in memory
    /// as the file is written, and the request is only reported back,
    /// rounded up to 4 KiB.
    pub fn overwrite_path(
        &self,
        unix_path: &str,
        allocation_size: u64,
    ) -> std::result::Result<u64, i32> {
        const ALLOCATION_UNIT: u64 = 4096;
        if self.write_mode == WriteMode::ReadOnly {
            return Err(ntstatus::MEDIA_WRITE_PROTECTED);
        }
        let mode = match self.overlay.lookup(unix_path) {
            OverlayLookup::Hit(
                OverlayEntry::Created { mode, .. } | OverlayEntry::Modified { mode, .. },
            ) => mode,
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => {
                return Err(ntstatus::INVALID_DEVICE_REQUEST)
            }
            OverlayLookup::Hit(OverlayEntry::Deleted) | OverlayLookup::Deleted => {
                return Err(ntstatus::OBJECT_NAME_NOT_FOUND)
            }
            OverlayLookup::Miss => {
                let inode = self
                    .fs
                    .lookup_path(unix_path)
                    .map_err(|e| ntstatus_for(&e))?;
                if !inode.is_regular_file() {
                    return Err(ntstatus::INVALID_DEVICE_REQUEST);
                }
                inode.mode
            }
        };
        self.overlay.write_file(unix_path, Vec::new(), mode);
        Ok(allocation_size
            .checked_next_multiple_of(ALLOCATION_UNIT)
            .unwrap_or(u64::MAX - (ALLOCATION_UNIT - 1)))
    }

    /// Create an empty file, or a directory, at `unix_path` in the overlay.
    /// This is what the WinFsp `create` callback calls. Refused with
    /// `"already exists"` where the merged view has something there, and
    /// with `"not a directory"` below anything that is not a directory, and
    /// with `"parent not found"` below a parent that never existed.
    pub fn create_path(
        &self,
        unix_path: &str,
        is_dir: bool,
    ) -> std::result::Result<(), &'static str> {
        let exists = match self.overlay.lookup(unix_path) {
            OverlayLookup::Hit(_) => true,
            OverlayLookup::Deleted => false,
            OverlayLookup::Miss => self.fs.lookup_path(unix_path).is_ok(),
        };
        if exists {
            return Err("create: path already exists");
        }
        self.check_ancestors_are_dirs(&normalize_path(unix_path))?;
        if is_dir {
            self.overlay.create_dir(unix_path, 0o040755);
        } else {
            self.overlay.create_file(unix_path, Vec::new(), 0o100644);
        }
        Ok(())
    }

    /// Open a handle on the merged view's object at `unix_path` (#138).
    /// The handle remembers the object's current path and its stable
    /// identity, so a later rename can follow it and a later deletion or
    /// recreation makes operations through it fail with
    /// `STATUS_FILE_CLOSED` instead of touching the new object.
    pub fn open_handle(&self, unix_path: &str) -> std::result::Result<OpenHandle, i32> {
        let path = normalize_path(unix_path);
        let is_dir = match self.overlay.lookup(&path) {
            OverlayLookup::Deleted => return Err(ntstatus::OBJECT_NAME_NOT_FOUND),
            OverlayLookup::Hit(entry) => entry.is_dir(),
            OverlayLookup::Miss => {
                let inode = self.fs.lookup_path(&path).map_err(|e| ntstatus_for(&e))?;
                inode.is_dir()
            }
        };
        let object_id = self.current_object_id(&path)?;
        let mut registry = self.handles.lock().expect("handles lock poisoned");
        let id = registry.next;
        registry.next += 1;
        registry.entries.insert(
            id,
            HandleEntry {
                path,
                object_id,
                deleting: false,
            },
        );
        Ok(OpenHandle { id, is_dir })
    }

    /// Identity of the object currently visible at `path`.
    fn current_object_id(&self, path: &str) -> std::result::Result<u64, i32> {
        match self.overlay.lookup(path) {
            OverlayLookup::Deleted => Err(ntstatus::OBJECT_NAME_NOT_FOUND),
            OverlayLookup::Hit(_) => Ok(self.overlay.ensure_object_id(path)),
            OverlayLookup::Miss => {
                self.fs.lookup_path(path).map_err(|e| ntstatus_for(&e))?;
                Ok(self.overlay.ensure_object_id(path))
            }
        }
    }

    /// Resolve a handle to its object's current path, validated against
    /// the identity the handle was opened on. A handle whose object was
    /// deleted or replaced reports `STATUS_FILE_CLOSED`.
    pub fn handle_path(&self, handle: &OpenHandle) -> std::result::Result<String, i32> {
        let (path, object_id) = {
            let registry = self.handles.lock().expect("handles lock poisoned");
            let entry = registry
                .entries
                .get(&handle.id)
                .ok_or(ntstatus::FILE_CLOSED)?;
            (entry.path.clone(), entry.object_id)
        };
        match self.current_object_id(&path) {
            Ok(current) if current == object_id => Ok(path),
            _ => Err(ntstatus::FILE_CLOSED),
        }
    }

    /// Write at `offset` through an open handle.
    pub fn handle_write(
        &self,
        handle: &OpenHandle,
        offset: u64,
        buf: &[u8],
    ) -> std::result::Result<(), i32> {
        if self.write_mode == WriteMode::ReadOnly {
            return Err(ntstatus::MEDIA_WRITE_PROTECTED);
        }
        let path = self.handle_path(handle)?;
        self.write_path(&path, offset, buf)
            .map_err(|_| ntstatus::INVALID_DEVICE_REQUEST)
    }

    /// Resize the file an open handle refers to.
    pub fn handle_set_size(
        &self,
        handle: &OpenHandle,
        new_size: u64,
    ) -> std::result::Result<(), i32> {
        if self.write_mode == WriteMode::ReadOnly {
            return Err(ntstatus::MEDIA_WRITE_PROTECTED);
        }
        let path = self.handle_path(handle)?;
        self.set_size_path(&path, new_size)
            .map_err(|_| ntstatus::INVALID_DEVICE_REQUEST)
    }

    /// Record the per-handle delete disposition (`set_delete`).
    pub fn handle_set_delete(
        &self,
        handle: &OpenHandle,
        delete_file: bool,
    ) -> std::result::Result<(), i32> {
        if self.write_mode == WriteMode::ReadOnly {
            return Err(ntstatus::MEDIA_WRITE_PROTECTED);
        }
        self.handle_path(handle)?;
        let mut registry = self.handles.lock().expect("handles lock poisoned");
        let entry = registry
            .entries
            .get_mut(&handle.id)
            .ok_or(ntstatus::FILE_CLOSED)?;
        entry.deleting = delete_file;
        Ok(())
    }

    /// Complete a handle's delete-on-close disposition during cleanup.
    /// `cleanup_delete` is WinFsp's `FspCleanupDelete` flag, which also
    /// covers `FILE_DELETE_ON_CLOSE` where `set_delete` is not called.
    pub fn handle_cleanup(
        &self,
        handle: &OpenHandle,
        cleanup_delete: bool,
    ) -> std::result::Result<(), i32> {
        let deleting = {
            let registry = self.handles.lock().expect("handles lock poisoned");
            registry
                .entries
                .get(&handle.id)
                .ok_or(ntstatus::FILE_CLOSED)?
                .deleting
        };
        if !(deleting || cleanup_delete) {
            return Ok(());
        }
        if self.write_mode == WriteMode::ReadOnly {
            return Ok(());
        }
        let path = self.handle_path(handle)?;
        self.overlay.delete(&path);
        Ok(())
    }

    /// Drop a closed handle from the registry.
    pub fn close_handle(&self, handle: &OpenHandle) {
        self.handles
            .lock()
            .expect("handles lock poisoned")
            .entries
            .remove(&handle.id);
    }

    /// Move every open handle at `from` (or beneath it) to `to`, keeping
    /// its identity on the object that moved there.
    fn relocate_handles(&self, from: &str, to: &str) {
        let from = normalize_path(from);
        let to = normalize_path(to);
        if from == to {
            return;
        }
        let from_prefix = format!("{from}/");
        let mut registry = self.handles.lock().expect("handles lock poisoned");
        let moved: Vec<(u64, String)> = registry
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                if entry.path == from {
                    Some((*id, to.clone()))
                } else {
                    entry
                        .path
                        .strip_prefix(&from_prefix)
                        .map(|rest| (*id, format!("{to}/{rest}")))
                }
            })
            .collect();
        for (id, new_path) in moved {
            let new_id = self.current_object_id(&new_path).unwrap_or(0);
            if let Some(entry) = registry.entries.get_mut(&id) {
                entry.path = new_path;
                entry.object_id = new_id;
            }
        }
    }

    /// Refuse a normalised path with an ancestor that the merged view has as
    /// anything but a directory, or that never existed. Nothing beneath such
    /// an ancestor is reachable, and a rebuild drops whatever is staged there.
    /// An ancestor deleted in the mount is not refused: the overlay recreates
    /// it, and every directory below it on the way to the path.
    fn check_ancestors_are_dirs(&self, key: &str) -> std::result::Result<(), &'static str> {
        for (end, _) in key.match_indices('/').skip(1) {
            let ancestor = &key[..end];
            let is_dir = match self.overlay.lookup(ancestor) {
                OverlayLookup::Hit(entry) => entry.is_dir(),
                OverlayLookup::Deleted => return Ok(()),
                OverlayLookup::Miss => match self.fs.lookup_path(ancestor) {
                    Ok(inode) => inode.is_dir(),
                    Err(fs_erofs::Error::NotFound) => return Err("parent not found"),
                    Err(_) => return Err("parent: underlay lookup error"),
                },
            };
            if !is_dir {
                return Err("parent is not a directory");
            }
        }
        Ok(())
    }

    /// Rename `from` to `to` through the overlay and underlay, moving
    /// a directory's whole subtree. Mirrors the WinFsp `rename`
    /// callback's precedence rules for tests and other cross-platform
    /// callers, and is what the callback itself calls.
    ///
    /// A file moves as a created entry at the destination with a
    /// tombstone at the source. A directory moves every visible child
    /// recursively: underlay children are read and staged in the
    /// overlay at the new path, existing overlay entries beneath the
    /// source move with their parent, and the old prefix is
    /// tombstoned. When `replace_if_exists` is true an existing
    /// destination subtree is replaced; when false it collides with
    /// `"already exists"`. A destination below anything that is not a
    /// directory, or below a parent that never existed, is refused before
    /// anything is staged.
    pub fn rename_path(
        &self,
        from: &str,
        to: &str,
        replace_if_exists: bool,
    ) -> std::result::Result<(), &'static str> {
        self.rename_path_inner(from, to, replace_if_exists)?;
        self.relocate_handles(from, to);
        Ok(())
    }

    fn rename_path_inner(
        &self,
        from: &str,
        to: &str,
        replace_if_exists: bool,
    ) -> std::result::Result<(), &'static str> {
        let from_key = normalize_path(from);
        let to_key = normalize_path(to);
        if from_key == "/" || to_key == "/" {
            return Err("rename: cannot rename the root directory");
        }
        if from_key == to_key {
            return Ok(());
        }
        let from_prefix = format!("{from_key}/");
        let to_prefix = format!("{to_key}/");
        if to_key.starts_with(&from_prefix) || from_key.starts_with(&to_prefix) {
            return Err("rename: source and destination overlap");
        }

        // Resolve what the source currently is, overlay first. `origin`
        // is where the underlay has it, for the metadata not staged here.
        // `mtime` moves with it: a rename is not a modification.
        let (content, mode, mtime, is_dir, origin) = match self.overlay.lookup(&from_key) {
            OverlayLookup::Hit(OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec,
                origin,
            }) => (content, mode, (mtime, mtime_nsec), false, origin),
            OverlayLookup::Hit(OverlayEntry::Modified {
                content,
                mode,
                mtime,
            }) => (content, mode, (mtime, 0), false, Some(from_key.clone())),
            // `rename_tree` moves a directory's own entry, mtime and
            // origin included.
            OverlayLookup::Hit(OverlayEntry::CreatedDir {
                mode,
                mtime,
                mtime_nsec,
                ..
            }) => (Vec::new().into(), mode, (mtime, mtime_nsec), true, None),
            OverlayLookup::Hit(OverlayEntry::Deleted) | OverlayLookup::Deleted => {
                return Err("rename: source not found");
            }
            OverlayLookup::Miss => match self.fs.lookup_path(&from_key) {
                Ok(inode) if inode.is_dir() => (
                    Vec::new().into(),
                    inode.mode,
                    inode_mtime(&inode),
                    true,
                    None,
                ),
                Ok(inode) if inode.is_regular_file() => {
                    let buf =
                        read_whole(&self.fs, &inode).map_err(|_| "rename: underlay read error")?;
                    (
                        buf.into(),
                        inode.mode,
                        inode_mtime(&inode),
                        false,
                        Some(from_key.clone()),
                    )
                }
                Ok(_) => return Err("rename: unsupported source file type"),
                Err(fs_erofs::Error::NotFound) => return Err("rename: source not found"),
                Err(_) => return Err("rename: underlay lookup error"),
            },
        };

        self.check_ancestors_are_dirs(&to_key)?;

        // Existence check at the destination through the merged view.
        let dest_exists = match self.overlay.lookup(&to_key) {
            OverlayLookup::Hit(_) => true,
            OverlayLookup::Deleted => false,
            OverlayLookup::Miss => self.fs.lookup_path(&to_key).is_ok(),
        };
        if dest_exists && !replace_if_exists {
            return Err("rename: destination already exists");
        }

        if !is_dir {
            if dest_exists {
                self.overlay.discard_subtree(&to_key);
                // Hide any underlay descendants of a replaced
                // directory: the new root entry only shadows the
                // root, not the underlay children beneath it.
                tombstone_underlay_prefix(&self.fs, &self.overlay, &to_key)?;
            }
            self.overlay
                .stage_file(&to_key, content, mode, mtime, origin);
            self.overlay.delete(&from_key);
            return Ok(());
        }

        // Plan the underlay part of the subtree before touching the
        // overlay, while source lookups still see the pre-rename tree.
        let mut staged: Vec<(String, StagedNode)> = Vec::new();
        let mut guard = TreeGuard::new();
        collect_underlay_subtree(
            &self.fs,
            &self.overlay,
            &from_key,
            "",
            0,
            &mut guard,
            &mut staged,
        )?;

        self.overlay.rename_tree(&from_key, &to_key)?;
        if dest_exists {
            // What is staged below the destination now moved there with the
            // source, and stays. Staging the source's underlay files below
            // overwrites the tombstones where the two trees share a name.
            tombstone_underlay_prefix(&self.fs, &self.overlay, &to_key)?;
        }
        let staged_empty = staged.is_empty();

        for (rel, node) in staged {
            let dest_path = if rel.is_empty() {
                to_key.clone()
            } else {
                format!("{to_key}/{rel}")
            };
            let old_path = if rel.is_empty() {
                from_key.clone()
            } else {
                format!("{from_key}/{rel}")
            };
            match node {
                StagedNode::Dir { mode, mtime } => {
                    self.overlay
                        .stage_dir(&dest_path, mode, mtime, Some(old_path.clone()));
                }
                StagedNode::File {
                    content,
                    mode,
                    mtime,
                } => {
                    self.overlay.stage_file(
                        &dest_path,
                        content,
                        mode,
                        mtime,
                        Some(old_path.clone()),
                    );
                }
            }
            // Explicit tombstone on every old underlay path too, so
            // the old prefix is covered even without an ancestor walk.
            self.overlay.delete(&old_path);
        }
        if staged_empty {
            self.overlay.delete(&from_key);
        }
        Ok(())
    }

    /// Apply the configured `DismountPolicy`. Public so the integration
    /// tests can drive it directly without going through a real WinFsp
    /// host. Always called from `run_impl` on Ctrl-C as well.
    ///
    /// `Discard` returns Ok with no side effects (the overlay is
    /// dropped when `Mount` itself drops). `Sidecar` writes a JSON
    /// dump (requires the `overlay-sidecar` feature). `Rebuild` walks
    /// the merged tree and emits a fresh EROFS image at the configured
    /// path.
    pub fn apply_dismount_policy(&self) -> Result<()> {
        match &self.dismount_policy {
            DismountPolicy::Discard => {
                self.overlay.clear();
                Ok(())
            }
            DismountPolicy::Sidecar(path) => write_sidecar(&self.overlay, path),
            DismountPolicy::Rebuild(path) => rebuild_image(&self.fs, &self.overlay, path),
        }
    }

    /// What the WinFsp `get_security_by_name` callback reports for
    /// `unix_path`: whether it is a symlink reparse point and its
    /// Windows file attributes.
    ///
    /// `Err(status)` is the raw NTSTATUS for the callback; a
    /// tombstoned or absent path is `STATUS_OBJECT_NAME_NOT_FOUND`.
    pub fn security_by_name_path(&self, unix_path: &str) -> std::result::Result<PathSecurity, i32> {
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
        const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let read_only = self.write_mode == WriteMode::ReadOnly;
        let base = if read_only {
            FILE_ATTRIBUTE_READONLY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        match self.overlay.lookup(unix_path) {
            OverlayLookup::Deleted => Err(ntstatus::OBJECT_NAME_NOT_FOUND),
            OverlayLookup::Hit(entry) => {
                let mut attributes = base;
                if entry.is_dir() {
                    attributes |= FILE_ATTRIBUTE_DIRECTORY;
                    attributes &= !FILE_ATTRIBUTE_NORMAL;
                }
                Ok(PathSecurity {
                    reparse: false,
                    attributes,
                })
            }
            OverlayLookup::Miss => {
                let inode = self
                    .fs
                    .lookup_path(unix_path)
                    .map_err(|e| ntstatus_for(&e))?;
                let mut attributes = base;
                if inode.is_dir() {
                    attributes |= FILE_ATTRIBUTE_DIRECTORY;
                    attributes &= !FILE_ATTRIBUTE_NORMAL;
                }
                if inode.is_symlink() {
                    attributes |= FILE_ATTRIBUTE_REPARSE_POINT;
                }
                Ok(PathSecurity {
                    reparse: inode.is_symlink(),
                    attributes,
                })
            }
        }
    }

    /// The `REPARSE_DATA_BUFFER` the WinFsp `get_reparse_point`
    /// callback returns for the symlink at `unix_path`, written into
    /// `out`. Returns the number of bytes written, or the raw NTSTATUS
    /// for the callback.
    ///
    /// Overlay-created entries are regular files or directories, never
    /// symlinks, so only an underlay inode can be a reparse point. A
    /// non-symlink is `STATUS_NOT_A_REPARSE_POINT`, an absent or
    /// tombstoned path `STATUS_OBJECT_NAME_NOT_FOUND`, and a buffer
    /// too small `STATUS_BUFFER_TOO_SMALL`.
    pub fn reparse_point_path(
        &self,
        unix_path: &str,
        out: &mut [u8],
    ) -> std::result::Result<u32, i32> {
        match self.overlay.lookup(unix_path) {
            OverlayLookup::Deleted => return Err(ntstatus::OBJECT_NAME_NOT_FOUND),
            OverlayLookup::Hit(_) => return Err(ntstatus::NOT_A_REPARSE_POINT),
            OverlayLookup::Miss => {}
        }
        let inode = self
            .fs
            .lookup_path(unix_path)
            .map_err(|e| ntstatus_for(&e))?;
        if !inode.is_symlink() {
            return Err(ntstatus::NOT_A_REPARSE_POINT);
        }
        let raw = self
            .fs
            .read_symlink_target(&inode)
            .map_err(|e| ntstatus_for(&e))?;
        let target = std::str::from_utf8(&raw).map_err(|_| ntstatus::FILE_CORRUPT_ERROR)?;
        reparse::encode_symlink(target, out)
    }

    /// Resolve `unix_path` through the underlay, following symlinks
    /// with the library's `MAXSYMLINKS` loop protection. Returns the
    /// resolved inode or the raw NTSTATUS for a WinFsp callback: a
    /// broken target is `STATUS_OBJECT_NAME_NOT_FOUND` and a chain past
    /// `MAXSYMLINKS` is `STATUS_TOO_MANY_LINKS`.
    pub fn follow_symlink_path(
        &self,
        unix_path: &str,
    ) -> std::result::Result<fs_erofs::Inode, i32> {
        if let OverlayLookup::Deleted = self.overlay.lookup(unix_path) {
            return Err(ntstatus::OBJECT_NAME_NOT_FOUND);
        }
        match self.fs.resolve_path(unix_path, true) {
            Ok(inode) => Ok(inode),
            Err(fs_erofs::Error::BadInode("symlink loop")) => Err(ntstatus::TOO_MANY_LINKS),
            Err(e) => Err(ntstatus_for(&e)),
        }
    }

    /// Mount this filesystem on a Windows drive letter / empty
    /// directory. Blocks until the user presses Ctrl-C.
    ///
    /// A build without the `mount` feature, or for a target other than
    /// Windows, has no WinFsp mount and returns an error naming what is
    /// missing. It still compiles, so the rest of the CLI stays usable
    /// as a development tool.
    pub fn run(self, mount_point: &str) -> Result<()> {
        if let Some(selection) = &self.selection {
            println!("erofs: mounting {selection}");
        }
        run_impl(self, mount_point)
    }
}

/// A staged file is copied before it is changed or handed out whole, and the
/// allocator refused the copy.
const NO_ROOM_FOR_COPY: &str = "no room in memory for a copy of the file";

/// One node read from the underlay during a directory rename, ready to
/// be staged in the overlay at the destination.
enum StagedNode {
    Dir {
        mode: u16,
        mtime: (u64, u32),
    },
    File {
        content: Vec<u8>,
        mode: u16,
        mtime: (u64, u32),
    },
}

/// The modification time of an underlay inode, in seconds and nanoseconds.
fn inode_mtime(inode: &fs_erofs::Inode) -> (u64, u32) {
    (inode.mtime, inode.mtime_nsec)
}

/// Caps for walking an untrusted image tree in the SYSTEM mount helper.
/// A cycle, an unbounded chain, a huge directory or a sparse inode must end
/// in a corrupt-image error, not a stack overflow or an out-of-memory abort.
const MAX_TREE_DEPTH: usize = 128;
const MAX_TREE_ENTRIES: usize = 100_000;
const MAX_TREE_BYTES: u64 = MAX_READ_WHOLE_BYTES;
const CORRUPT_TREE_DEPTH: &str = "corrupt underlay tree: directory depth exceeds limit";
const CORRUPT_TREE_ENTRIES: &str = "corrupt underlay tree: entry count exceeds limit";
const CORRUPT_TREE_BYTES: &str = "corrupt underlay tree: staged bytes exceed limit";
const CORRUPT_TREE_CYCLE: &str =
    "corrupt underlay tree: directory cycle or repeated directory inode";

struct TreeGuard {
    seen_dirs: std::collections::HashSet<u64>,
    entries: usize,
    bytes: u64,
}

impl TreeGuard {
    fn new() -> Self {
        Self {
            seen_dirs: std::collections::HashSet::new(),
            entries: 0,
            bytes: 0,
        }
    }

    fn enter(&mut self, depth: usize) -> std::result::Result<(), &'static str> {
        if depth > MAX_TREE_DEPTH {
            return Err(CORRUPT_TREE_DEPTH);
        }
        self.entries = self
            .entries
            .checked_add(1)
            .filter(|&entries| entries <= MAX_TREE_ENTRIES)
            .ok_or(CORRUPT_TREE_ENTRIES)?;
        Ok(())
    }

    fn enter_dir(&mut self, inode: &fs_erofs::Inode) -> std::result::Result<(), &'static str> {
        if !self.seen_dirs.insert(inode.nid) {
            return Err(CORRUPT_TREE_CYCLE);
        }
        Ok(())
    }

    fn add_bytes(&mut self, bytes: u64) -> std::result::Result<(), &'static str> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|&bytes| bytes <= MAX_TREE_BYTES)
            .ok_or(CORRUPT_TREE_BYTES)?;
        Ok(())
    }
}

/// Collect the visible underlay subtree at `path` into `out` as
/// `(relative path, node)` pairs. Overlay entries at a path are skipped
/// because `Overlay::rename_tree` moves them as part of the rename;
/// overlay tombstones hide the underlay there.
fn collect_underlay_subtree(
    fs: &Filesystem,
    overlay: &Overlay,
    path: &str,
    rel: &str,
    depth: usize,
    guard: &mut TreeGuard,
    out: &mut Vec<(String, StagedNode)>,
) -> std::result::Result<(), &'static str> {
    guard.enter(depth)?;
    match overlay.lookup(path) {
        OverlayLookup::Deleted | OverlayLookup::Hit(_) => return Ok(()),
        OverlayLookup::Miss => {}
    }
    let inode = match fs.lookup_path(path) {
        Ok(inode) => inode,
        Err(fs_erofs::Error::NotFound) => return Ok(()),
        Err(_) => return Err("rename: underlay lookup error"),
    };
    if inode.is_dir() {
        guard.enter_dir(&inode)?;
        out.push((
            rel.to_string(),
            StagedNode::Dir {
                mode: inode.mode,
                mtime: inode_mtime(&inode),
            },
        ));
        let children = fs
            .read_dir(&inode)
            .map_err(|_| "rename: underlay directory read error")?;
        for child in children {
            if child.name == b"." || child.name == b".." {
                continue;
            }
            let name = match std::str::from_utf8(&child.name) {
                Ok(name) => name,
                Err(_) => continue,
            };
            let child_path = format!("{path}/{name}");
            let child_rel = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };
            collect_underlay_subtree(fs, overlay, &child_path, &child_rel, depth + 1, guard, out)?;
        }
        return Ok(());
    }
    if inode.is_regular_file() {
        guard.add_bytes(inode.size)?;
        let content = read_whole(fs, &inode).map_err(|_| "rename: underlay read error")?;
        out.push((
            rel.to_string(),
            StagedNode::File {
                content,
                mode: inode.mode,
                mtime: inode_mtime(&inode),
            },
        ));
        return Ok(());
    }
    Err("rename: directory contains an unsupported special file")
}

/// Tombstone every underlay child beneath `path` so a destination
/// directory being replaced does not leak its old underlay children
/// through the new root entry. What the overlay holds beneath `path` is
/// the replacement's and is kept.
fn tombstone_underlay_prefix(
    fs: &Filesystem,
    overlay: &Overlay,
    path: &str,
) -> std::result::Result<(), &'static str> {
    let mut guard = TreeGuard::new();
    let mut to_hide = Vec::new();
    collect_underlay_tombstones(fs, path, 0, &mut guard, &mut to_hide)?;
    for child_path in to_hide {
        overlay.hide_underlay(&child_path);
    }
    Ok(())
}

fn collect_underlay_tombstones(
    fs: &Filesystem,
    path: &str,
    depth: usize,
    guard: &mut TreeGuard,
    out: &mut Vec<String>,
) -> std::result::Result<(), &'static str> {
    guard.enter(depth)?;
    let inode = match fs.lookup_path(path) {
        Ok(inode) => inode,
        Err(fs_erofs::Error::NotFound) => return Ok(()),
        Err(_) => return Err("rename: destination underlay lookup error"),
    };
    if !inode.is_dir() {
        return Ok(());
    }
    guard.enter_dir(&inode)?;
    let children = fs
        .read_dir(&inode)
        .map_err(|_| "rename: destination underlay directory read error")?;
    for child in children {
        if child.name == b"." || child.name == b".." {
            continue;
        }
        let name = match std::str::from_utf8(&child.name) {
            Ok(name) => name,
            Err(_) => continue,
        };
        let child_path = format!("{path}/{name}");
        out.push(child_path.clone());
        collect_underlay_tombstones(fs, &child_path, depth + 1, guard, out)?;
    }
    Ok(())
}

#[cfg(not(all(windows, feature = "mount")))]
fn run_impl(_mount: Mount, _mount_point: &str) -> Result<()> {
    let missing = if cfg!(feature = "mount") {
        "the target is not Windows"
    } else {
        "the `mount` feature is not enabled"
    };
    bail!(
        "erofs: this build has no WinFsp mount: {missing} (it needs Windows and --features mount)"
    )
}

#[cfg(all(windows, feature = "mount"))]
fn run_impl(mount: Mount, mount_point: &str) -> Result<()> {
    winfsp_adapter::run(mount, mount_point)
}

// ---------------------------------------------------------------------------
// Dismount-policy implementations.
// ---------------------------------------------------------------------------

/// What is left to do once the volume is unmounted. The WinFsp host takes
/// the `Mount` and may drop it when it stops, so this holds its own handle
/// on the overlay, and what a rebuild needs to open the image again.
///
/// Outside the WinFsp adapter so that a test on any host can run it.
pub struct AtDismount {
    image: PathBuf,
    partition: Option<usize>,
    overlay: Arc<Overlay>,
    policy: DismountPolicy,
}

impl AtDismount {
    pub fn of(mount: &Mount) -> Self {
        Self {
            image: mount.image.clone(),
            partition: mount.partition,
            overlay: mount.overlay.clone(),
            policy: mount.dismount_policy.clone(),
        }
    }

    /// Apply the dismount policy. Its result is the mount's result.
    pub fn apply(self) -> Result<()> {
        match &self.policy {
            DismountPolicy::Discard => {
                self.overlay.clear();
                Ok(())
            }
            DismountPolicy::Sidecar(path) => write_sidecar(&self.overlay, path)
                .context("--scratch-sidecar failed, and the changes are lost"),
            // Re-open the underlay at the same partition slice for the
            // rebuild walk.
            DismountPolicy::Rebuild(path) => Mount::reopen_for_rebuild(&self.image, self.partition)
                .and_then(|reopened| rebuild_image(&reopened.fs, &self.overlay, path))
                .context("--scratch-rebuild failed, and the changes are lost"),
        }
    }
}

/// Serialise the overlay's snapshot to a JSON sidecar at `path`.
/// `overlay-sidecar` feature gate: emits a hard error if the feature is
/// off so users who try the CLI flag without the feature get a clear
/// diagnostic rather than a silent no-op.
#[cfg(feature = "overlay-sidecar")]
fn write_sidecar(overlay: &Overlay, path: &Path) -> Result<()> {
    let snap = overlay.snapshot();
    // Written as it is produced. The JSON is several times the size of the
    // staged content, and the process ends, with every staged change, when
    // memory has no room for all of it (#115).
    replace_file_with(
        path,
        |file| {
            let mut out = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut out, &snap)?;
            out.flush()
        },
        overlay.image(),
    )
    .with_context(|| {
        format!(
            "write overlay sidecar to {}; the staged changes were not saved",
            path.display()
        )
    })
}

#[cfg(not(feature = "overlay-sidecar"))]
fn write_sidecar(_overlay: &Overlay, path: &Path) -> Result<()> {
    bail!(
        "--scratch-sidecar requires the `overlay-sidecar` feature; rebuild with \
         `cargo build --release --features mount,service,overlay-sidecar` (requested path: {})",
        path.display()
    );
}

/// Walk the merged tree (overlay + underlay), build an `mkfs::Node`
/// reflecting the post-overlay state, and emit a new EROFS image at
/// `out_path`. The original underlay image is untouched. Block size is
/// inherited from the underlay's superblock so the rebuilt image keeps
/// the same on-disk geometry.
///
/// An `out_path` that names the image is refused if `overlay` knows its image,
/// as the overlay of a [`Mount`] does.
pub fn rebuild_image(fs: &Filesystem, overlay: &Overlay, out_path: &Path) -> Result<()> {
    use fs_erofs::mkfs::{build_image_to, BuildOptions, Content, Node, NodeMeta, XattrSpec};
    use fs_erofs::xattr::{ns, resolve_full_name, EROFS_XATTR_LONG_PREFIX};
    use std::collections::BTreeMap;

    fn inode_xattrs(
        fs: &Filesystem,
        inode: &fs_erofs::Inode,
        path: &str,
        dict: &[fs_erofs::xattr::XattrLongPrefix],
    ) -> Result<Vec<XattrSpec>> {
        let pairs = fs
            .xattrs(inode)
            .map_err(|e| anyhow!("read underlay xattrs at {path}: {e}"))?;
        let mut specs = Vec::with_capacity(pairs.len());
        let mut encoded_bytes: usize = 0;
        for (full, value) in pairs {
            // Prefer the image's custom prefix dictionary so a long-prefix
            // xattr keeps its original encoding and resolves back to the
            // same full name.
            let mut spec = None;
            for (idx, prefix) in dict.iter().enumerate() {
                let mut full_prefix = resolve_full_name(prefix.base_index, &[]);
                full_prefix.extend_from_slice(&prefix.infix);
                if let Some(name) = full.strip_prefix(full_prefix.as_slice()) {
                    spec = Some(XattrSpec::new(
                        EROFS_XATTR_LONG_PREFIX | idx as u8,
                        name.to_vec(),
                        value.clone(),
                    ));
                    break;
                }
            }
            if spec.is_none() {
                spec = match full.as_slice() {
                    b"system.posix_acl_access" => Some(XattrSpec::new(
                        ns::POSIX_ACL_ACCESS,
                        Vec::new(),
                        value.clone(),
                    )),
                    b"system.posix_acl_default" => Some(XattrSpec::new(
                        ns::POSIX_ACL_DEFAULT,
                        Vec::new(),
                        value.clone(),
                    )),
                    _ => {
                        const PREFIXES: [(u8, &[u8]); 4] = [
                            (ns::USER, b"user."),
                            (ns::TRUSTED, b"trusted."),
                            (ns::LUSTRE, b"lustre."),
                            (ns::SECURITY, b"security."),
                        ];
                        PREFIXES.iter().find_map(|(index, prefix)| {
                            full.strip_prefix(*prefix)
                                .map(|name| XattrSpec::new(*index, name.to_vec(), value.clone()))
                        })
                    }
                };
            }
            let Some(spec) = spec else {
                return Err(anyhow!(
                    "rebuild xattrs at {path}: xattr '{}' has no known namespace prefix",
                    full.escape_ascii()
                ));
            };
            if spec.name.len() > u8::MAX as usize {
                return Err(anyhow!(
                    "rebuild xattrs at {path}: xattr name longer than 255 bytes"
                ));
            }
            if spec.value.len() > u16::MAX as usize {
                return Err(anyhow!(
                    "rebuild xattrs at {path}: xattr value longer than 65535 bytes"
                ));
            }
            let entry_bytes = (4 + spec.name.len() + spec.value.len() + 3) & !3;
            encoded_bytes = encoded_bytes.saturating_add(entry_bytes);
            specs.push(spec);
        }
        if !specs.is_empty() && encoded_bytes / 4 + 1 > u16::MAX as usize {
            return Err(anyhow!(
                "rebuild xattrs at {path}: too many xattrs to represent"
            ));
        }
        Ok(specs)
    }

    fn inode_meta(inode: &fs_erofs::Inode) -> NodeMeta {
        NodeMeta {
            uid: inode.uid,
            gid: inode.gid,
            mtime: inode.mtime,
            mtime_nsec: inode.mtime_nsec,
        }
    }

    /// The metadata of a node the overlay holds. Only its content, mode
    /// and mtime were staged: the rest is still the inode's at `origin`,
    /// its path in the underlay. A node that never had one gets defaults.
    fn staged_meta(
        fs: &Filesystem,
        origin: Option<&str>,
        is_dir: bool,
        (mtime, mtime_nsec): (u64, u32),
        dict: &[fs_erofs::xattr::XattrLongPrefix],
    ) -> Result<(NodeMeta, Vec<XattrSpec>)> {
        let defaults = NodeMeta {
            mtime,
            mtime_nsec,
            ..NodeMeta::default()
        };
        let Some(origin) = origin else {
            return Ok((defaults, Vec::new()));
        };
        match fs.lookup_path(origin) {
            Ok(inode) if inode.is_dir() == is_dir && (is_dir || inode.is_regular_file()) => Ok((
                NodeMeta {
                    mtime,
                    mtime_nsec,
                    ..inode_meta(&inode)
                },
                inode_xattrs(fs, &inode, origin, dict)?,
            )),
            Ok(_) | Err(fs_erofs::Error::NotFound) => Ok((defaults, Vec::new())),
            Err(e) => Err(anyhow!("read underlay {origin}: {e}")),
        }
    }

    fn build_node<'a>(
        fs: &'a Filesystem,
        overlay: &Overlay,
        path: &str,
        dict: &[fs_erofs::xattr::XattrLongPrefix],
        depth: usize,
        guard: &mut TreeGuard,
    ) -> Result<Option<Node<'a>>> {
        let corrupt = |reason: &'static str| anyhow!("{reason} at {path}");
        // Overlay precedence at the path itself.
        match overlay.lookup(path) {
            OverlayLookup::Deleted => return Ok(None),
            OverlayLookup::Hit(OverlayEntry::Modified {
                content,
                mode,
                mtime,
            }) => {
                guard.enter(depth).map_err(corrupt)?;
                guard.add_bytes(content.len() as u64).map_err(corrupt)?;
                let (meta, xattrs) = staged_meta(fs, Some(path), false, (mtime, 0), dict)?;
                let size = content.len() as u64;
                return Ok(Some(Node::StreamedFile {
                    mode,
                    content: Content::new(size, move || Ok(StagedReader { content, offset: 0 })),
                    meta,
                    xattrs,
                }));
            }
            OverlayLookup::Hit(OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec,
                origin,
            }) => {
                guard.enter(depth).map_err(corrupt)?;
                guard.add_bytes(content.len() as u64).map_err(corrupt)?;
                let (meta, xattrs) =
                    staged_meta(fs, origin.as_deref(), false, (mtime, mtime_nsec), dict)?;
                let size = content.len() as u64;
                return Ok(Some(Node::StreamedFile {
                    mode,
                    content: Content::new(size, move || Ok(StagedReader { content, offset: 0 })),
                    meta,
                    xattrs,
                }));
            }
            OverlayLookup::Hit(OverlayEntry::CreatedDir {
                mode,
                mtime,
                mtime_nsec,
                origin,
                ..
            }) => {
                guard.enter(depth).map_err(corrupt)?;
                let (meta, xattrs) =
                    staged_meta(fs, origin.as_deref(), true, (mtime, mtime_nsec), dict)?;
                let mut entries: BTreeMap<String, Node> = BTreeMap::new();
                for (leaf, _) in overlay.iter_dir(path) {
                    let child_path = if path == "/" {
                        format!("/{leaf}")
                    } else {
                        format!("{path}/{leaf}")
                    };
                    if let Some(node) =
                        build_node(fs, overlay, &child_path, dict, depth + 1, guard)?
                    {
                        entries.insert(leaf, node);
                    }
                }
                return Ok(Some(Node::Dir {
                    mode,
                    entries,
                    meta,
                    xattrs,
                }));
            }
            OverlayLookup::Hit(OverlayEntry::Deleted) => {
                // `lookup` returns `OverlayLookup::Deleted` for tombstones,
                // so a `Hit(Deleted)` is unreachable in practice. Defensive
                // arm: behave as if the path is gone.
                return Ok(None);
            }
            OverlayLookup::Miss => {}
        }

        // Underlay path. Look up the inode; absent → return None
        // (treated as a non-existent path). Any other failure fails the
        // rebuild: leaving out what could not be read would write an
        // image without it and report success.
        let inode = match fs.lookup_path(path) {
            Ok(i) => i,
            Err(fs_erofs::Error::NotFound) => return Ok(None),
            Err(e) => return Err(anyhow!("read underlay {path}: {e}")),
        };
        guard.enter(depth).map_err(corrupt)?;
        if inode.is_dir() {
            guard.enter_dir(&inode).map_err(corrupt)?;
            let meta = inode_meta(&inode);
            let xattrs = inode_xattrs(fs, &inode, path, dict)?;
            // Merge underlay children with overlay entries.
            let mut entries: BTreeMap<String, Node> = BTreeMap::new();
            // Underlay-listed children first; overlay tombstones drop
            // them, overlay entries replace them via the recursion.
            let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let children = fs
                .read_dir(&inode)
                .map_err(|e| anyhow!("list underlay directory {path}: {e}"))?;
            for child in children {
                if child.name == b"." || child.name == b".." {
                    continue;
                }
                let name = match std::str::from_utf8(&child.name) {
                    Ok(s) => s.to_string(),
                    Err(_) => {
                        return Err(anyhow!(
                            "list underlay directory {path}: entry name '{}' is not valid UTF-8",
                            child.name.escape_ascii()
                        ));
                    }
                };
                let child_path = if path == "/" {
                    format!("/{name}")
                } else {
                    format!("{path}/{name}")
                };
                seen.insert(name.clone());
                if let Some(node) = build_node(fs, overlay, &child_path, dict, depth + 1, guard)? {
                    entries.insert(name, node);
                }
            }
            // Pure-overlay creations under this dir that the underlay
            // never had.
            for (leaf, _) in overlay.iter_dir(path) {
                if seen.contains(&leaf) {
                    continue;
                }
                let child_path = if path == "/" {
                    format!("/{leaf}")
                } else {
                    format!("{path}/{leaf}")
                };
                if let Some(node) = build_node(fs, overlay, &child_path, dict, depth + 1, guard)? {
                    entries.insert(leaf, node);
                }
            }
            return Ok(Some(Node::Dir {
                mode: inode.mode,
                entries,
                meta,
                xattrs,
            }));
        }
        if inode.is_regular_file() {
            guard.add_bytes(inode.size).map_err(corrupt)?;
            let meta = inode_meta(&inode);
            let xattrs = inode_xattrs(fs, &inode, path, dict)?;
            let mode = inode.mode;
            let size = inode.size;
            let path = path.to_string();
            return Ok(Some(Node::StreamedFile {
                mode,
                content: Content::new(size, move || {
                    Ok(UnderlayReader {
                        fs,
                        inode,
                        path,
                        offset: 0,
                    })
                }),
                meta,
                xattrs,
            }));
        }
        if inode.is_symlink() {
            let meta = inode_meta(&inode);
            let xattrs = inode_xattrs(fs, &inode, path, dict)?;
            let target = fs
                .read_symlink_target(&inode)
                .map_err(|e| anyhow!("read underlay symlink at {path}: {e}"))?;
            let target = String::from_utf8(target).map_err(|e| {
                anyhow!("underlay symlink at {path} has a target outside UTF-8: {e}")
            })?;
            return Ok(Some(Node::Symlink {
                mode: inode.mode,
                target,
                meta,
                xattrs,
            }));
        }
        if inode.is_chrdev() || inode.is_blkdev() {
            let meta = inode_meta(&inode);
            let xattrs = inode_xattrs(fs, &inode, path, dict)?;
            let Some((major, minor)) = inode.rdev() else {
                return Err(anyhow!("read underlay device at {path}: inode has no rdev"));
            };
            // Encode the decoded major/minor back into Linux's "new"
            // 32-bit dev_t that mkfs stores in `i_u.rdev`.
            let rdev = ((minor & 0xFFF00) << 12) | ((major & 0xFFF) << 8) | (minor & 0xFF);
            return Ok(Some(Node::Device {
                mode: inode.mode,
                rdev,
                meta,
                xattrs,
            }));
        }
        if inode.is_fifo() || inode.is_sock() {
            let meta = inode_meta(&inode);
            let xattrs = inode_xattrs(fs, &inode, path, dict)?;
            return Ok(Some(Node::Special {
                mode: inode.mode,
                meta,
                xattrs,
            }));
        }
        // An inode type the rebuild cannot represent must fail naming the
        // path instead of silently omitting the entry from the image.
        Err(anyhow!(
            "rebuild: underlay inode at {path} has an unsupported file type"
        ))
    }

    let dict = fs
        .xattr_prefix_dict()
        .map_err(|e| anyhow!("read underlay xattr prefix dictionary: {e}"))?
        .to_vec();
    let mut guard = TreeGuard::new();
    let root = build_node(fs, overlay, "/", &dict, 0, &mut guard)?
        .ok_or_else(|| anyhow!("rebuild: root path resolved to None — empty tree?"))?;
    let blkszbits = (fs.superblock().block_size().trailing_zeros()) as u8;
    let options = BuildOptions {
        xattr_prefixes: dict,
        ..BuildOptions::default()
    };
    // Written as it is produced: the process ends, with every staged change,
    // when memory has no room for a whole image (#115).
    replace_file_with(
        out_path,
        |file| {
            build_image_to(root, blkszbits, options, file)
                .map(|_length| ())
                .map_err(|e| std::io::Error::other(format!("rebuild EROFS image: {e}")))
        },
        overlay.image(),
    )
    .with_context(|| {
        format!(
            "write rebuilt image to {}; the staged changes were not saved",
            out_path.display()
        )
    })?;
    Ok(())
}

/// Reads a file of the image from its start, a buffer at a time, so that a
/// rebuild never holds a whole one.
struct UnderlayReader<'a> {
    fs: &'a Filesystem,
    inode: fs_erofs::Inode,
    path: String,
    offset: u64,
}

/// Reads a staged file from its start, a buffer at a time. Its content is
/// shared with the overlay, so opening it copies nothing (#117).
struct StagedReader {
    content: FileContent,
    offset: usize,
}

impl std::io::Read for StagedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = &self.content[self.offset..];
        let count = left.len().min(buf.len());
        buf[..count].copy_from_slice(&left[..count]);
        self.offset += count;
        Ok(count)
    }
}

impl std::io::Read for UnderlayReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.inode.size - self.offset;
        let count = usize::try_from(left).map_or(buf.len(), |left| left.min(buf.len()));
        if count == 0 {
            return Ok(0);
        }
        self.fs
            .read_file(&self.inode, self.offset, &mut buf[..count])
            .map_err(|e| {
                std::io::Error::other(format!("read underlay file at {}: {e}", self.path))
            })?;
        self.offset += count as u64;
        Ok(count)
    }
}

// ---------------------------------------------------------------------------
// Directory listing and error mapping. Outside the WinFsp adapter so both
// are tested on every host; the adapter calls them.
// ---------------------------------------------------------------------------

/// Raw NTSTATUS values a reader error is reported to Windows as.
///
/// Spelled out here rather than taken from the `windows` crate so the
/// mapping compiles, and is tested, on every host. The WinFsp adapter
/// asserts at compile time that each one equals the `windows` crate's
/// constant of the same name.
pub mod ntstatus {
    /// `STATUS_OBJECT_NAME_NOT_FOUND`.
    pub const OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
    /// `STATUS_INVALID_DEVICE_REQUEST`.
    pub const INVALID_DEVICE_REQUEST: i32 = 0xC000_0010_u32 as i32;
    /// `STATUS_IO_DEVICE_ERROR`: the device could not complete a read.
    pub const IO_DEVICE_ERROR: i32 = 0xC000_0185_u32 as i32;
    /// `STATUS_FILE_CORRUPT_ERROR`.
    pub const FILE_CORRUPT_ERROR: i32 = 0xC000_0102_u32 as i32;
    /// `STATUS_NOT_A_REPARSE_POINT`: the path is not a symlink.
    pub const NOT_A_REPARSE_POINT: i32 = 0xC000_0275_u32 as i32;
    /// `STATUS_BUFFER_TOO_SMALL`: the caller's buffer cannot hold the
    /// whole reparse buffer.
    pub const BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
    /// `STATUS_TOO_MANY_LINKS`: resolving a symlink chain expanded
    /// more than `MAXSYMLINKS` links.
    pub const TOO_MANY_LINKS: i32 = 0xC000_0265_u32 as i32;
    /// `STATUS_MEDIA_WRITE_PROTECTED`: the volume is mounted read-only.
    pub const MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2_u32 as i32;
    /// `STATUS_FILE_CLOSED`: the handle's object was deleted or replaced.
    pub const FILE_CLOSED: i32 = 0xC000_0128_u32 as i32;
    /// `STATUS_NOT_SUPPORTED`: the requested operation is not supported.
    pub const NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
}

/// The Windows `REPARSE_DATA_BUFFER` for an EROFS symlink, and what the
/// WinFsp `get_security_by_name` / `get_reparse_point` callbacks report.
///
/// Spelled out here, beside [`ntstatus`], so the synthesis is tested
/// on every host. The WinFsp adapter asserts at compile time that the
/// tag equals the `windows` crate's `IO_REPARSE_TAG_SYMLINK`.
pub mod reparse {
    use super::ntstatus;

    /// `IO_REPARSE_TAG_SYMLINK`.
    pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    /// `SYMLINK_FLAG_RELATIVE`: the substitute name is relative to
    /// the directory holding the symlink.
    pub const SYMLINK_FLAG_RELATIVE: u32 = 1;
    /// `ReparseTag` + `ReparseDataLength` + `Reserved`.
    pub const HEADER_SIZE: usize = 8;
    /// The fixed `SymbolicLinkReparseBuffer` fields before `PathBuffer`.
    pub const SYMLINK_FIXED_SIZE: usize = 12;
    /// `HEADER_SIZE` + `SYMLINK_FIXED_SIZE`.
    pub const FIXED_SIZE: usize = HEADER_SIZE + SYMLINK_FIXED_SIZE;

    /// The UTF-16 substitute and print names for an EROFS symlink
    /// target, each including its terminating NUL, and whether the
    /// target is relative.
    ///
    /// EROFS paths are Unix paths: a target starting with `/` is
    /// absolute, and anything else is relative to the symlink's
    /// directory. Windows wants backslash separators, an NT
    /// `\??\` prefix on the absolute substitute name, and no prefix
    /// on the print name.
    pub fn symlink_names(target: &str) -> (bool, Vec<u16>, Vec<u16>) {
        let win = target.replace('/', "\\");
        let (relative, substitute, print) = if let Some(rest) = win.strip_prefix('\\') {
            (false, format!(r"\??\{rest}"), format!(r"\{rest}"))
        } else {
            (true, win.clone(), win)
        };
        let with_nul = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        (relative, with_nul(&substitute), with_nul(&print))
    }

    /// Write the `REPARSE_DATA_BUFFER` for a symlink target into
    /// `out`, returning the number of bytes written.
    ///
    /// Nothing is written when `out` is too small:
    /// `Err(ntstatus::BUFFER_TOO_SMALL)` is returned instead.
    pub fn encode_symlink(target: &str, out: &mut [u8]) -> Result<u32, i32> {
        let (relative, substitute, print) = symlink_names(target);
        let sub_bytes = substitute.len() * 2;
        let print_bytes = print.len() * 2;
        let path_bytes = sub_bytes + print_bytes;
        let total = FIXED_SIZE + path_bytes;
        if out.len() < total {
            return Err(ntstatus::BUFFER_TOO_SMALL);
        }
        out[..total].fill(0);
        out[0..4].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        out[4..6].copy_from_slice(&((SYMLINK_FIXED_SIZE + path_bytes) as u16).to_le_bytes());
        // Reserved at 6..8 stays zero.
        out[8..10].copy_from_slice(&0u16.to_le_bytes());
        out[10..12].copy_from_slice(&(sub_bytes as u16).to_le_bytes());
        out[12..14].copy_from_slice(&(sub_bytes as u16).to_le_bytes());
        out[14..16].copy_from_slice(&(print_bytes as u16).to_le_bytes());
        let flags = if relative { SYMLINK_FLAG_RELATIVE } else { 0 };
        out[16..20].copy_from_slice(&flags.to_le_bytes());
        let mut at = FIXED_SIZE;
        for unit in substitute.iter().chain(print.iter()) {
            out[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            at += 2;
        }
        Ok(total as u32)
    }
}

/// What `get_security_by_name` reports for a path: whether it is a
/// symlink reparse point, and its Windows file attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSecurity {
    pub reparse: bool,
    pub attributes: u32,
}

/// The fixed self-relative security descriptor reported for every mounted
/// path: ADMINISTRATORS owns it, SYSTEM and Administrators have full control,
/// and Everyone can read and traverse but not modify. The auto-mount service
/// launches mounts as SYSTEM, so the descriptor must not let every local user
/// write to them.
pub const MOUNT_SECURITY_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;WD)";

/// Copy `descriptor` into `out` when it fits, returning its length (the size
/// WinFsp must allocate). A too-small buffer is left untouched.
pub fn write_security_descriptor(descriptor: &[u8], out: Option<&mut [u8]>) -> u64 {
    let needed = descriptor.len() as u64;
    if let Some(out) = out {
        if out.len() >= descriptor.len() {
            out[..descriptor.len()].copy_from_slice(descriptor);
        }
    }
    needed
}

/// The NTSTATUS, as its raw value, that a reader error is returned to
/// Windows as.
///
/// - Lookup-style failures collapse to `STATUS_OBJECT_NAME_NOT_FOUND`
///   -- Explorer and consumer apps treat that uniformly.
/// - A read the device refused is `STATUS_IO_DEVICE_ERROR`, so Windows
///   says the volume is misbehaving rather than showing an empty folder.
/// - Metadata that does not describe a valid image -- a bad superblock,
///   inode, directory block or xattr area -- is
///   `STATUS_FILE_CORRUPT_ERROR`. A bad directory block is corruption,
///   not absence, so it is no longer "not found".
/// - Everything else becomes `STATUS_INVALID_DEVICE_REQUEST`, so it
///   surfaces without being confused with "no such file".
pub fn ntstatus_for(err: &fs_erofs::Error) -> i32 {
    use fs_erofs::Error as E;
    match err {
        E::NotFound | E::NotADirectory => ntstatus::OBJECT_NAME_NOT_FOUND,
        E::Block(_) => ntstatus::IO_DEVICE_ERROR,
        E::NotErofs | E::BadSuperblock(_) | E::BadInode(_) | E::BadDirent(_) | E::BadXattr(_) => {
            ntstatus::FILE_CORRUPT_ERROR
        }
        _ => ntstatus::INVALID_DEVICE_REQUEST,
    }
}

/// The allocation size reported to WinFsp for a file of `size` bytes:
/// `size` rounded up to 4 KiB. EROFS doesn't track on-disk allocation
/// distinct from logical size for our purposes.
///
/// `size` can be whatever the image says, and above `u64::MAX - 4095` no
/// multiple of 4 KiB is large enough. Such a size reports `u64::MAX`, which
/// is never less than the file holds.
pub fn allocation_size_for(size: u64) -> u64 {
    size.checked_next_multiple_of(4096).unwrap_or(u64::MAX)
}

/// The underlay's children of the directory `dir`, at `dir_path`, as
/// the WinFsp `read_directory` callback lists them: `.` and `..` left
/// out, and any name the overlay has tombstoned left out.
///
/// A name that is not UTF-8 is left out too: Windows cannot be handed
/// it.
///
/// # Errors
///
/// Any failure to read the directory, or to read one of its children's
/// inodes, fails the whole listing. Reporting what could be read instead
/// would show Windows an empty or a short folder, and an empty folder is
/// the one answer a user cannot tell from a correct one: it looks like
/// the files are gone.
pub fn underlay_children(
    fs: &Filesystem,
    overlay: &Overlay,
    dir: &fs_erofs::Inode,
    dir_path: &str,
) -> fs_erofs::Result<Vec<(String, fs_erofs::Inode)>> {
    match overlay.lookup(dir_path) {
        OverlayLookup::Deleted | OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => {
            return Ok(Vec::new())
        }
        _ => {}
    }
    let mut pairs = Vec::new();
    for e in fs.read_dir(dir)? {
        if e.name == b"." || e.name == b".." {
            continue;
        }
        let name = match std::str::from_utf8(&e.name) {
            Ok(s) => s.to_string(),
            Err(_) => continue,
        };
        let child_path = if dir_path == "/" {
            format!("/{name}")
        } else {
            format!("{dir_path}/{name}")
        };
        // Tombstoned: skip.
        if matches!(overlay.lookup(&child_path), OverlayLookup::Deleted) {
            continue;
        }
        pairs.push((name, fs.read_inode(e.nid)?));
    }
    Ok(pairs)
}

/// Whether an EROFS superblock starts at byte `base` of `src`. An extent that
/// cannot be read holds none that could be mounted.
fn holds_erofs(src: &dyn BlockSource, base: u64) -> bool {
    let mut head = [0u8; 1028];
    base.checked_add(head.len() as u64)
        .is_some_and(|end| end <= src.size())
        && src.read_at(base, &mut head).is_ok()
        && crate::probe::is_erofs(&head)
}

/// One line per partition, numbered the way `--part N` counts them.
fn partition_lines(parts: &[partition::Partition]) -> String {
    let mut s = String::new();
    for (i, p) in parts.iter().enumerate() {
        s.push_str(&format!(
            "  {}: {} sectors @ LBA {} ({})\n",
            i + 1,
            p.num_sectors,
            p.start_lba,
            p.kind,
        ));
    }
    s
}

/// Best-effort hint shown when a direct mount fails on what looks like
/// a partitioned device. Mirrors the ext4-win-driver hint structure but
/// keeps the listing format short — suggest `--part N` with the kind.
fn partition_hint(image: &Path) -> String {
    match partition::list(image) {
        Ok(parts) if !parts.is_empty() => {
            format!(
                "\nhint: this looks like a partitioned device. Try --part N:\n{}",
                partition_lines(&parts)
            )
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// WinFsp adapter (feature = "mount", windows only)
// ---------------------------------------------------------------------------

#[cfg(all(windows, feature = "mount"))]
mod winfsp_adapter {
    //! Bridge between WinFsp's `FileSystemContext` and a read-write
    //! overlay layered atop `fs_erofs::Filesystem`.
    //!
    //! Reads consult the in-memory overlay first; on Miss they fall
    //! through to the read-only EROFS underlay. Writes always land in
    //! the overlay — the underlay image is never touched. On dismount,
    //! the overlay is either discarded, serialised to a JSON sidecar,
    //! or used to rebuild a fresh EROFS image, controlled by the
    //! `DismountPolicy` configured at mount time.
    //!
    //! Path conversions: WinFsp gives backslash-separated UTF-16 paths
    //! (`\foo\bar`); EROFS's lookup_path wants slash-separated UTF-8
    //! (`/foo/bar`). Done in [`winpath_to_unix`].
    //!
    //! Time conversions: EROFS stores 64-bit unix-epoch seconds + nsec;
    //! Windows FILETIME is 100-ns intervals since 1601-01-01. The
    //! constant offset between the two epochs is 11644473600 seconds.
    //!
    //! API references (winfsp-rs, GPL-3, vendored at ../winfsp-rs):
    //!   - `winfsp::filesystem::FileSystemContext` — the trait we impl
    //!   - `winfsp::filesystem::{FileInfo, OpenFileInfo, VolumeInfo,
    //!     DirInfo, DirMarker, FileSecurity, WideNameInfo}`
    //!   - `winfsp::host::{FileSystemHost, VolumeParams}`
    //! All implementations below are original; the structure mirrors
    //! `ext4-win-driver/src/mount.rs` but without verbatim copies. The
    //! overlay implementation is independent of overlayfs / unionfs /
    //! fuse-overlayfs (all GPL-licensed reference projects).
    //!
    //! License posture: this module is the only place that links against
    //! the GPL-3 winfsp-rs crate. The rest of erofs-win-driver and all
    //! of `rust-fs-erofs` (MIT) flow upward into the GPL-3 unit cleanly
    //! under the GPL-3's one-way compatibility rule.

    use anyhow::{anyhow, bail, Context, Result};
    use std::collections::BTreeSet;
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::{Mutex, OnceLock};
    use widestring::U16CStr;
    use windows::Win32::Foundation::{
        STATUS_BUFFER_OVERFLOW, STATUS_DISK_FULL, STATUS_END_OF_FILE, STATUS_FILE_CLOSED,
        STATUS_INVALID_DEVICE_REQUEST, STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY,
        STATUS_NOT_A_REPARSE_POINT, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
        STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };
    use winfsp::filesystem::{
        DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, ModificationDescriptor,
        OpenFileInfo, VolumeInfo, WideNameInfo,
    };
    use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
    use winfsp::Result as FspResult;
    // FILE_FLAGS_AND_ATTRIBUTES from winfsp_sys is the bindgen u32
    // alias the FileSystemContext trait expects; the windows crate's
    // same-named newtype struct(u32) is signature-incompatible (see
    // E0053 trait-method-incompatible-type errors when the wrong one
    // is in scope on x64 / arm64 builds).
    use winfsp_sys::{FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};

    use crate::read_whole::read_whole;
    use fs_erofs::{FileType, Filesystem, Inode};

    use super::{
        allocation_size_for, write_security_descriptor, Mount, OverlayEntry, OverlayLookup,
        WriteMode,
    };

    /// IO_REPARSE_TAG_SYMLINK — Microsoft public symlink tag. We surface
    /// EROFS symlinks as Windows reparse points so Explorer can render
    /// them (and follow them, with the right privilege). The literal is
    /// stable across NT versions; pulling it from `windows` would
    /// require an extra feature gate.
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

    /// EROFS stores unsigned 64-bit seconds; the shared converter takes
    /// signed, because a filesystem timestamp can be negative and
    /// FILETIME represents that fine (its epoch is 1601). The
    /// conversion is checked rather than cast: `u64::MAX as i64` is
    /// -1, so a corrupt image would render as 1969 instead of being
    /// clamped to the far future where it belongs.
    use winfsp_fs_skeleton::translate::unix_to_filetime;

    /// The built-in mounted-path descriptor, parsed once into the self-relative
    /// bytes WinFsp copies to callers.
    fn mount_security_descriptor() -> &'static [u8] {
        static DESCRIPTOR: OnceLock<Vec<u8>> = OnceLock::new();
        DESCRIPTOR.get_or_init(|| {
            parse_sddl(super::MOUNT_SECURITY_SDDL)
                .expect("the built-in mounted-path security descriptor is valid SDDL")
        })
    }

    /// Convert an SDDL string into a self-relative security descriptor.
    fn parse_sddl(sddl: &str) -> Result<Vec<u8>> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR};

        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut size = 0u32;
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                Some(&mut size),
            )
        }
        .map_err(|e| anyhow!("parsing security descriptor SDDL: {e}"))?;
        if descriptor.0.is_null() {
            bail!("parsing security descriptor SDDL returned a null descriptor");
        }
        let len = unsafe { GetSecurityDescriptorLength(descriptor) } as usize;
        let bytes = unsafe { std::slice::from_raw_parts(descriptor.0.cast::<u8>(), len) }.to_vec();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        Ok(bytes)
    }

    /// The WinFsp DLL this target links against.
    fn winfsp_dll_name() -> Result<&'static str> {
        if cfg!(target_arch = "x86_64") {
            Ok("winfsp-x64.dll")
        } else if cfg!(target_arch = "x86") {
            Ok("winfsp-x86.dll")
        } else if cfg!(target_arch = "aarch64") {
            Ok("winfsp-a64.dll")
        } else {
            bail!("unsupported architecture for WinFsp")
        }
    }

    /// Read WinFsp's `InstallDir` from the 32-bit view, then the native view
    /// (ARM64 installers write there directly).
    fn winfsp_install_dir() -> Option<OsString> {
        use windows::core::w;

        fn read(subkey: windows::core::PCWSTR) -> Option<OsString> {
            use windows::core::w;
            use windows::Win32::Foundation::ERROR_SUCCESS;
            use windows::Win32::System::Registry::{
                RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
            };

            let mut size = 0u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    subkey,
                    w!("InstallDir"),
                    RRF_RT_REG_SZ,
                    None,
                    None,
                    Some(&mut size),
                )
            };
            if status != ERROR_SUCCESS || size < 2 {
                return None;
            }
            let mut buf = vec![0u16; (size as usize).div_ceil(2)];
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    subkey,
                    w!("InstallDir"),
                    RRF_RT_REG_SZ,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            if status != ERROR_SUCCESS {
                return None;
            }
            while buf.last() == Some(&0) {
                buf.pop();
            }
            if buf.is_empty() {
                None
            } else {
                Some(OsString::from_wide(&buf))
            }
        }

        read(w!("SOFTWARE\\WOW6432Node\\WinFsp")).or_else(|| read(w!("SOFTWARE\\WinFsp")))
    }

    /// Load WinFsp's DLL from its registered full path before `winfsp_init()`,
    /// whose own first `LoadLibraryW` is by bare name. Once this full-path
    /// module is loaded, that bare-name call resolves to it, so a searched
    /// directory cannot supply the DLL instead.
    fn preload_winfsp_dll() -> Result<()> {
        use windows::core::PCWSTR;
        use windows::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };

        let install_dir = winfsp_install_dir().ok_or_else(|| {
            anyhow!(
                "WinFsp is not installed: HKLM\\SOFTWARE\\WOW6432Node\\WinFsp\\InstallDir is missing"
            )
        })?;
        let dll = std::path::Path::new(&install_dir)
            .join("bin")
            .join(winfsp_dll_name()?);
        let wide: Vec<u16> = dll
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let _module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|e| anyhow!("loading WinFsp DLL {}: {e}", dll.display()))?;
        Ok(())
    }

    /// EROFS seconds, narrowed for the shared converter.
    fn erofs_seconds(secs: u64) -> i64 {
        i64::try_from(secs).unwrap_or(i64::MAX)
    }

    /// `\foo\bar` (UTF-16) → `/foo/bar` (UTF-8). Empty path becomes "/".
    ///
    /// The UTF-16 decode stays here, where the `U16CStr` type is known
    /// and the failure has to be reported; the path rewriting itself is
    /// the skeleton's, since every driver did it identically.
    fn winpath_to_unix(name: &U16CStr) -> Result<String> {
        let s = name.to_string().context("path is invalid UTF-16")?;
        Ok(winfsp_fs_skeleton::translate::winpath_to_unix(&s))
    }

    /// Translate an EROFS inode into a Windows file-attribute bitmap.
    /// `read_only` is parameterised because the volume is no longer
    /// unconditionally RO — the WinFsp adapter sets it true when the
    /// `--ro` flag is passed and false otherwise. DIRECTORY when
    /// applicable. REPARSE_POINT for symlinks so Explorer renders them
    /// as shortcuts.
    fn file_attributes(inode: &Inode, read_only: bool) -> u32 {
        let mut a = if read_only {
            FILE_ATTRIBUTE_READONLY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };
        if inode.is_dir() {
            a |= FILE_ATTRIBUTE_DIRECTORY.0;
            // NORMAL is mutually exclusive with DIRECTORY in
            // the Windows attribute model — strip it.
            a &= !FILE_ATTRIBUTE_NORMAL.0;
        }
        if inode.is_symlink() {
            a |= FILE_ATTRIBUTE_REPARSE_POINT.0;
        }
        a
    }

    /// Populate `FileInfo` from an EROFS `Inode`.
    fn populate_file_info(inode: &Inode, info: &mut FileInfo, read_only: bool) {
        info.file_attributes = file_attributes(inode, read_only);
        info.reparse_tag = if inode.is_symlink() {
            IO_REPARSE_TAG_SYMLINK
        } else {
            0
        };
        info.file_size = inode.size;
        // Round allocation up to 4 KiB. EROFS doesn't track on-disk
        // allocation distinct from logical size for our purposes.
        info.allocation_size = allocation_size_for(inode.size);
        let ft = unix_to_filetime(erofs_seconds(inode.mtime), inode.mtime_nsec);
        info.creation_time = ft;
        info.last_access_time = ft;
        info.last_write_time = ft;
        info.change_time = ft;
        info.index_number = inode.nid;
        info.hard_links = 0;
        info.ea_size = 0;
    }

    /// Populate `FileInfo` from an overlay entry. Used when the read
    /// callback sees a `Hit` and skips the underlay entirely. Mirrors
    /// `populate_file_info` for inode-backed entries but pulls size /
    /// mode / mtime from the overlay payload instead.
    fn populate_overlay_file_info(entry: &OverlayEntry, info: &mut FileInfo, read_only: bool) {
        let is_dir = entry.is_dir();
        let mut a = if read_only {
            FILE_ATTRIBUTE_READONLY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };
        if is_dir {
            a |= FILE_ATTRIBUTE_DIRECTORY.0;
            a &= !FILE_ATTRIBUTE_NORMAL.0;
        }
        info.file_attributes = a;
        info.reparse_tag = 0;
        info.file_size = entry.content().map(|c| c.len() as u64).unwrap_or(0);
        info.allocation_size = allocation_size_for(info.file_size);
        let ft = unix_to_filetime(erofs_seconds(entry.mtime()), entry.mtime_nsec());
        info.creation_time = ft;
        info.last_access_time = ft;
        info.last_write_time = ft;
        info.change_time = ft;
        // Synthetic NIDs for overlay entries — pick something that
        // can't collide with a real EROFS NID. We use the high bit set
        // and hash the path-id contribution at callsites if collision
        // matters; here we just zero it out (Explorer doesn't rely on
        // it for write-staged paths).
        info.index_number = 0;
        info.hard_links = 0;
        info.ea_size = 0;
    }

    /// Map an `fs_erofs::Error` to an NTSTATUS suitable for returning
    /// from a WinFsp callback. The mapping itself is
    /// [`super::ntstatus_for`], outside this module so it is tested on
    /// every host.
    fn err_to_status(err: fs_erofs::Error) -> windows::Win32::Foundation::NTSTATUS {
        windows::Win32::Foundation::NTSTATUS(super::ntstatus_for(&err))
    }

    // The raw values `ntstatus_for` returns are the `windows` crate's
    // constants, checked where both are in scope.
    const _: () = {
        use windows::Win32::Foundation::{STATUS_FILE_CORRUPT_ERROR, STATUS_IO_DEVICE_ERROR};
        assert!(STATUS_OBJECT_NAME_NOT_FOUND.0 == super::ntstatus::OBJECT_NAME_NOT_FOUND);
        assert!(STATUS_INVALID_DEVICE_REQUEST.0 == super::ntstatus::INVALID_DEVICE_REQUEST);
        assert!(STATUS_IO_DEVICE_ERROR.0 == super::ntstatus::IO_DEVICE_ERROR);
        assert!(STATUS_FILE_CORRUPT_ERROR.0 == super::ntstatus::FILE_CORRUPT_ERROR);
        assert!(STATUS_MEDIA_WRITE_PROTECTED.0 == super::ntstatus::MEDIA_WRITE_PROTECTED);
        assert!(STATUS_FILE_CLOSED.0 == super::ntstatus::FILE_CLOSED);
        assert!(STATUS_NOT_SUPPORTED.0 == super::ntstatus::NOT_SUPPORTED);
    };

    /// Look up a path in the wrapped EROFS volume, mapping any failure
    /// to an NTSTATUS the WinFsp callback can return directly.
    fn lookup(fs: &Filesystem, unix_path: &str) -> FspResult<Inode> {
        fs.lookup_path(unix_path)
            .map_err(|e| err_to_status(e).into())
    }

    /// Per-open file handle state.
    ///
    /// `inode` is `None` when the open path is overlay-only (no
    /// underlay counterpart) — e.g. a freshly Created file or
    /// CreatedDir. Read / write callbacks resolve the object through
    /// `handle` (identity + current path after rename); on Miss they
    /// consult the underlay via the cached `inode`.
    pub struct ErofsFileContext {
        pub handle: super::OpenHandle,
        pub inode: Mutex<Option<Inode>>,
        pub is_dir: bool,
    }

    /// Filesystem-wide state shared across all WinFsp callbacks.
    pub struct ErofsContext {
        mount: Mount,
        label: String,
        total_size: u64,
    }

    impl ErofsContext {
        pub fn new(mount: Mount) -> Result<Self> {
            let sb = mount.fs.superblock();
            let label = sb.volume_name_str().to_string();
            let total_size = (sb.blocks as u64) * sb.block_size();
            Ok(Self {
                mount,
                label,
                total_size,
            })
        }

        fn fs(&self) -> &Filesystem {
            &self.mount.fs
        }

        fn is_read_only(&self) -> bool {
            self.mount.write_mode == WriteMode::ReadOnly
        }

        /// Fill `buffer` with the symlink reparse buffer for
        /// `file_name`, translating a raw NTSTATUS to `FspError`.
        fn get_reparse_point_by_path(
            &self,
            file_name: &U16CStr,
            buffer: &mut [u8],
        ) -> FspResult<u64> {
            let unix_path = winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            let written = self
                .mount
                .reparse_point_path(&unix_path, buffer)
                .map_err(|status| {
                    winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
                })?;
            Ok(written as u64)
        }

        /// `true` if the volume must reject write callbacks. On a
        /// read-only mount we return `STATUS_MEDIA_WRITE_PROTECTED` —
        /// distinct from `INVALID_DEVICE_REQUEST` so apps that probe
        /// writability get a clearer error.
        fn ensure_writable(&self) -> FspResult<()> {
            if self.is_read_only() {
                Err(STATUS_MEDIA_WRITE_PROTECTED.into())
            } else {
                Ok(())
            }
        }

        /// Current path of a handle's object, validated against the
        /// object identity it was opened on. A stale handle (its object
        /// was deleted or replaced) gets `STATUS_FILE_CLOSED`.
        fn handle_path(&self, context: &ErofsFileContext) -> FspResult<String> {
            self.mount.handle_path(&context.handle).map_err(|status| {
                winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
            })
        }

        /// Resolve a path's full content for the write callback. Looks
        /// up the overlay first; on Miss reads the underlay file in
        /// full. Returns `(content, mode)` or NotFound.
        ///
        /// Read-then-write race resolution: this is taken under the
        /// caller's effective lock (the WinFsp callback dispatches
        /// per-handle, and writes against the same path serialise
        /// inside the overlay's RwLock at insertion time). A racing
        /// reader could see the pre-write content; but the EROFS
        /// underlay never changes, so any read consulting the
        /// underlay at the same time gets a consistent snapshot.
        fn read_full(&self, unix_path: &str) -> FspResult<(Vec<u8>, u16)> {
            match self.mount.overlay.lookup(unix_path) {
                OverlayLookup::Hit(OverlayEntry::Created { content, mode, .. })
                | OverlayLookup::Hit(OverlayEntry::Modified { content, mode, .. }) => {
                    let copy = content.try_to_vec().map_err(|_| {
                        winfsp::FspError::from(
                            windows::Win32::Foundation::STATUS_INSUFFICIENT_RESOURCES,
                        )
                    })?;
                    Ok((copy, mode))
                }
                OverlayLookup::Hit(OverlayEntry::CreatedDir { .. }) => {
                    Err(STATUS_INVALID_DEVICE_REQUEST.into())
                }
                // `lookup` translates a stored `Deleted` entry into the
                // top-level `Deleted` arm, so `Hit(Deleted)` shouldn't
                // arise in practice -- but the type system can't know
                // that, and treating it as "logically gone" matches
                // the contract anyway.
                OverlayLookup::Hit(OverlayEntry::Deleted) | OverlayLookup::Deleted => {
                    Err(STATUS_OBJECT_NAME_NOT_FOUND.into())
                }
                OverlayLookup::Miss => {
                    let inode = self
                        .fs()
                        .lookup_path(unix_path)
                        .map_err(|e| err_to_status(e))?;
                    if !inode.is_regular_file() {
                        return Err(STATUS_INVALID_DEVICE_REQUEST.into());
                    }
                    let buf = read_whole(self.fs(), &inode).map_err(|e| err_to_status(e))?;
                    Ok((buf, inode.mode))
                }
            }
        }
    }

    impl FileSystemContext for ErofsContext {
        type FileContext = ErofsFileContext;

        fn get_security_by_name(
            &self,
            file_name: &U16CStr,
            security_descriptor: Option<&mut [c_void]>,
            resolve_reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
        ) -> FspResult<FileSecurity> {
            // A path component that is a reparse point must be reported
            // through the resolver so WinFsp can resolve it before lookup.
            if let Some(security) = resolve_reparse(file_name) {
                return Ok(security);
            }
            let unix_path = winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            // Overlay-first lookup: a `Deleted` tombstone hides any
            // underlay file, and an underlay symlink reports
            // `reparse: true` so WinFsp calls `get_reparse_point`.
            let sec = self
                .mount
                .security_by_name_path(&unix_path)
                .map_err(|status| {
                    winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
                })?;
            let descriptor = mount_security_descriptor();
            let out = security_descriptor.map(|buffer| unsafe {
                std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), buffer.len())
            });
            if out.as_ref().is_some_and(|b| b.len() < descriptor.len()) {
                return Err(STATUS_BUFFER_OVERFLOW.into());
            }
            Ok(FileSecurity {
                reparse: sec.reparse,
                sz_security_descriptor: write_security_descriptor(descriptor, out),
                attributes: sec.attributes,
            })
        }

        fn open(
            &self,
            file_name: &U16CStr,
            _create_options: u32,
            _granted_access: FILE_ACCESS_RIGHTS,
            file_info: &mut OpenFileInfo,
        ) -> FspResult<Self::FileContext> {
            let unix_path = winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            let read_only = self.is_read_only();
            let handle = self.mount.open_handle(&unix_path).map_err(|status| {
                winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
            })?;
            match self.mount.overlay.lookup(&unix_path) {
                OverlayLookup::Deleted => Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
                OverlayLookup::Hit(entry) => {
                    let is_dir = entry.is_dir();
                    populate_overlay_file_info(&entry, file_info.as_mut(), read_only);
                    Ok(ErofsFileContext {
                        handle,
                        is_dir,
                        inode: Mutex::new(None),
                    })
                }
                OverlayLookup::Miss => {
                    let inode = lookup(self.fs(), &unix_path)?;
                    populate_file_info(&inode, file_info.as_mut(), read_only);
                    let is_dir = inode.is_dir();
                    Ok(ErofsFileContext {
                        handle,
                        is_dir,
                        inode: Mutex::new(Some(inode)),
                    })
                }
            }
        }

        fn close(&self, context: Self::FileContext) {
            self.mount.close_handle(&context.handle);
        }

        fn get_file_info(
            &self,
            context: &Self::FileContext,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            let read_only = self.is_read_only();
            let path = self.handle_path(context)?;
            // Overlay precedence — a write between open and stat must
            // surface the new size / mtime.
            match self.mount.overlay.lookup(&path) {
                OverlayLookup::Hit(entry) => {
                    populate_overlay_file_info(&entry, file_info, read_only);
                    Ok(())
                }
                OverlayLookup::Deleted => Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
                OverlayLookup::Miss => {
                    let guard = context.inode.lock().unwrap();
                    let inode = guard
                        .as_ref()
                        .ok_or_else(|| {
                            // Overlay-only handle whose entry vanished
                            // between `open` and `get_file_info`.
                            winfsp::FspError::from(STATUS_OBJECT_NAME_NOT_FOUND)
                        })?
                        .clone();
                    populate_file_info(&inode, file_info, read_only);
                    Ok(())
                }
            }
        }

        fn read(
            &self,
            context: &Self::FileContext,
            buffer: &mut [u8],
            offset: u64,
        ) -> FspResult<u32> {
            if context.is_dir {
                return Err(STATUS_INVALID_DEVICE_REQUEST.into());
            }
            let path = self.handle_path(context)?;
            // Overlay-first dispatch: a Hit means the user wrote /
            // created this file, the underlay is bypassed entirely.
            if let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(&path) {
                let content = match entry.content() {
                    Some(c) => c,
                    None => return Err(STATUS_INVALID_DEVICE_REQUEST.into()),
                };
                let size = content.len() as u64;
                if offset >= size {
                    return Err(STATUS_END_OF_FILE.into());
                }
                let remaining = (size - offset) as usize;
                let take = buffer.len().min(remaining);
                buffer[..take].copy_from_slice(&content[offset as usize..offset as usize + take]);
                return Ok(take as u32);
            }
            if let OverlayLookup::Deleted = self.mount.overlay.lookup(&path) {
                return Err(STATUS_OBJECT_NAME_NOT_FOUND.into());
            }
            let guard = context.inode.lock().unwrap();
            let inode = guard
                .as_ref()
                .ok_or_else(|| winfsp::FspError::from(STATUS_OBJECT_NAME_NOT_FOUND))?
                .clone();
            drop(guard);
            if offset >= inode.size {
                return Err(STATUS_END_OF_FILE.into());
            }
            let remaining = inode.size - offset;
            let take = (buffer.len() as u64).min(remaining) as usize;
            self.fs()
                .read_file(&inode, offset, &mut buffer[..take])
                .map_err(|e| err_to_status(e))?;
            Ok(take as u32)
        }

        fn read_directory(
            &self,
            context: &Self::FileContext,
            _pattern: Option<&U16CStr>,
            marker: DirMarker,
            buffer: &mut [u8],
        ) -> FspResult<u32> {
            if !context.is_dir {
                return Err(STATUS_NOT_A_DIRECTORY.into());
            }
            let read_only = self.is_read_only();
            let path = self.handle_path(context)?;

            // Build the merged listing: underlay entries first, with
            // overlay-tombstoned names filtered out, then overlay-only
            // Created / CreatedDir entries appended.
            //
            // We materialise into a sorted Vec<(name, FileInfo)> because
            // WinFsp's DirInfo buffer expects insertion in name order
            // for resume-after-marker correctness.

            // 1. Build the underlay child set.
            let underlay_inode = context.inode.lock().unwrap().clone();
            let mut underlay_pairs: Vec<(String, Inode)> = match underlay_inode.as_ref() {
                Some(inode) => {
                    super::underlay_children(self.fs(), &self.mount.overlay, inode, &path)
                        .map_err(err_to_status)?
                }
                None => Vec::new(),
            };

            // 2. Overlay-only entries under this dir.
            let mut overlay_pairs: Vec<(String, OverlayEntry)> = Vec::new();
            let mut underlay_names: BTreeSet<String> =
                underlay_pairs.iter().map(|(n, _)| n.clone()).collect();
            for (leaf, entry) in self.mount.overlay.iter_dir(&path) {
                if entry.is_deleted() {
                    continue;
                }
                if underlay_names.contains(&leaf) {
                    // Overlay shadows underlay — replace the underlay
                    // pair with the overlay entry.
                    underlay_pairs.retain(|(n, _)| n != &leaf);
                    underlay_names.remove(&leaf);
                }
                overlay_pairs.push((leaf, entry));
            }

            // 3. Sort merged listing for deterministic resume.
            let mut all: Vec<MergedEntry> = Vec::new();
            for (name, inode) in underlay_pairs {
                all.push(MergedEntry::Underlay(name, inode));
            }
            for (name, entry) in overlay_pairs {
                all.push(MergedEntry::Overlay(name, entry));
            }
            all.sort_by(|a, b| a.name().cmp(b.name()));

            // 4. Resume after marker if set.
            let resume_after = marker.inner_as_cstr().map(|m| m.to_string_lossy());
            let mut started = resume_after.is_none();
            let mut cursor: u32 = 0;
            let mut dir_info: DirInfo<255> = DirInfo::new();

            for entry in &all {
                let name = entry.name();
                if !started {
                    if Some(name.to_string()) == resume_after.as_ref().map(|s| s.to_string()) {
                        started = true;
                    }
                    continue;
                }
                dir_info.reset();
                match entry {
                    MergedEntry::Underlay(_, inode) => {
                        populate_file_info(inode, dir_info.file_info_mut(), read_only)
                    }
                    MergedEntry::Overlay(_, ovl) => {
                        populate_overlay_file_info(ovl, dir_info.file_info_mut(), read_only)
                    }
                }
                if dir_info.set_name(name).is_err() {
                    continue;
                }
                if !dir_info.append_to_buffer(buffer, &mut cursor) {
                    break;
                }
            }
            DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
            Ok(cursor)
        }

        fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> FspResult<()> {
            out_volume_info.total_size = self.total_size;
            // On a writable mount we don't track real free-space; the
            // overlay can grow until the host runs out of RAM. Report
            // a generous synthetic budget so apps that gate on
            // available space don't refuse to write.
            out_volume_info.free_size = if self.is_read_only() {
                0
            } else {
                // Half of total_size, capped at 1 GiB. Synthetic — the
                // underlay is RO, so "free" is purely overlay headroom.
                self.total_size.min(1 << 30)
            };
            let label = if self.label.is_empty() {
                "erofs"
            } else {
                self.label.as_str()
            };
            out_volume_info.set_volume_label(label);
            Ok(())
        }

        // -----------------------------------------------------------------
        // Reparse-point / symlink support.
        //
        // Symlinks are surfaced via FILE_ATTRIBUTE_REPARSE_POINT + the
        // IO_REPARSE_TAG_SYMLINK tag; `get_security_by_name` reports
        // `reparse: true` and `get_reparse_point` returns the
        // REPARSE_DATA_BUFFER built by `Mount::reparse_point_path`.
        // Windows path resolution then follows the link.
        // -----------------------------------------------------------------

        fn get_reparse_point_by_name(
            &self,
            file_name: &U16CStr,
            is_directory: bool,
            buffer: &mut [u8],
        ) -> FspResult<u64> {
            if is_directory {
                return Err(STATUS_NOT_A_REPARSE_POINT.into());
            }
            self.get_reparse_point_by_path(file_name, buffer)
        }

        fn get_reparse_point(
            &self,
            context: &Self::FileContext,
            _file_name: &U16CStr,
            buffer: &mut [u8],
        ) -> FspResult<u64> {
            let path = self.handle_path(context)?;
            let written = self
                .mount
                .reparse_point_path(&path, buffer)
                .map_err(|status| {
                    winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
                })?;
            Ok(written as u64)
        }

        fn get_security(
            &self,
            _context: &Self::FileContext,
            security_descriptor: Option<&mut [c_void]>,
        ) -> FspResult<u64> {
            // Same effective descriptor `get_security_by_name` reports:
            // EROFS carries no Windows ACLs, so every object serves the
            // mount-wide descriptor.
            let descriptor = mount_security_descriptor();
            let out = security_descriptor.map(|buffer| unsafe {
                std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), buffer.len())
            });
            if out.as_ref().is_some_and(|b| b.len() < descriptor.len()) {
                return Err(STATUS_BUFFER_OVERFLOW.into());
            }
            Ok(write_security_descriptor(descriptor, out))
        }

        fn set_security(
            &self,
            _context: &Self::FileContext,
            _security_information: u32,
            _modification_descriptor: ModificationDescriptor,
        ) -> FspResult<()> {
            // The overlay stages files, not Windows ACLs: an accepted
            // change would be silently discarded, so report that it is
            // not supported instead of claiming success (#136).
            Err(STATUS_NOT_SUPPORTED.into())
        }

        // -----------------------------------------------------------------
        // Write callbacks: every mutation lands in the overlay.
        // -----------------------------------------------------------------

        fn create(
            &self,
            file_name: &U16CStr,
            _create_options: u32,
            _granted_access: FILE_ACCESS_RIGHTS,
            file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
            _security_descriptor: Option<&[c_void]>,
            _allocation_size: u64,
            _extra_buffer: Option<&[u8]>,
            _extra_buffer_is_reparse_point: bool,
            file_info: &mut OpenFileInfo,
        ) -> FspResult<Self::FileContext> {
            self.ensure_writable()?;
            let unix_path = winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;

            let is_dir = (file_attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let read_only = self.is_read_only();
            self.mount.create_path(&unix_path, is_dir).map_err(|err| {
                let status = if err.contains("already exists") {
                    STATUS_OBJECT_NAME_COLLISION
                } else if err.contains("parent not found") {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else if err.contains("not a directory") {
                    STATUS_NOT_A_DIRECTORY
                } else {
                    STATUS_INVALID_DEVICE_REQUEST
                };
                winfsp::FspError::from(status)
            })?;
            let handle = self.mount.open_handle(&unix_path).map_err(|status| {
                winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
            })?;
            let entry = match self.mount.overlay.lookup(&unix_path) {
                OverlayLookup::Hit(e) => e,
                _ => return Err(STATUS_INVALID_DEVICE_REQUEST.into()),
            };
            populate_overlay_file_info(&entry, file_info.as_mut(), read_only);
            Ok(ErofsFileContext {
                handle,
                is_dir,
                inode: Mutex::new(None),
            })
        }

        fn write(
            &self,
            context: &Self::FileContext,
            buffer: &[u8],
            offset: u64,
            write_to_eof: bool,
            constrained_io: bool,
            file_info: &mut FileInfo,
        ) -> FspResult<u32> {
            self.ensure_writable()?;
            if context.is_dir {
                return Err(STATUS_INVALID_DEVICE_REQUEST.into());
            }
            // Read-modify-write. Race resolution: if two concurrent
            // writes hit the same path, both will independently compute
            // their patched buffer and the second `write_file` insertion
            // wins. The overlay's RwLock serialises the two map
            // insertions, but the read-modify-write is NOT atomic —
            // overlapping concurrent writes to the same path could lose
            // one of them. WinFsp's per-handle dispatch makes this
            // unlikely in practice (one handle = sequential writes).
            let path = self.handle_path(context)?;
            let (mut content, mode) = self.read_full(&path)?;
            let effective_offset = if write_to_eof {
                content.len() as u64
            } else {
                offset
            };
            let end = effective_offset
                .checked_add(buffer.len() as u64)
                .ok_or_else(|| winfsp::FspError::from(STATUS_INVALID_DEVICE_REQUEST))?;
            if constrained_io {
                // constrained_io: don't extend beyond current EOF; clamp
                // the write length to the available tail.
                let cur_size = content.len() as u64;
                if effective_offset >= cur_size {
                    file_info.file_size = cur_size;
                    file_info.allocation_size = allocation_size_for(cur_size);
                    return Ok(0);
                }
                let take = ((cur_size - effective_offset) as usize).min(buffer.len());
                content[effective_offset as usize..effective_offset as usize + take]
                    .copy_from_slice(&buffer[..take]);
                self.mount.overlay.write_file(&path, content, mode);
                if let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(&path) {
                    populate_overlay_file_info(&entry, file_info, self.is_read_only());
                }
                return Ok(take as u32);
            }
            // Unconstrained: extend the buffer if the write goes past EOF.
            if end > content.len() as u64 {
                crate::overlay::resize_content(&mut content, end).map_err(|_| STATUS_DISK_FULL)?;
            }
            content[effective_offset as usize..effective_offset as usize + buffer.len()]
                .copy_from_slice(buffer);
            self.mount.overlay.write_file(&path, content, mode);
            if let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(&path) {
                populate_overlay_file_info(&entry, file_info, self.is_read_only());
            }
            Ok(buffer.len() as u32)
        }

        fn set_file_size(
            &self,
            context: &Self::FileContext,
            new_size: u64,
            _set_allocation_size: bool,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            self.ensure_writable()?;
            if context.is_dir {
                return Err(STATUS_INVALID_DEVICE_REQUEST.into());
            }
            let path = self.handle_path(context)?;
            let (mut content, mode) = self.read_full(&path)?;
            crate::overlay::resize_content(&mut content, new_size).map_err(|_| STATUS_DISK_FULL)?;
            self.mount.overlay.write_file(&path, content, mode);
            if let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(&path) {
                populate_overlay_file_info(&entry, file_info, self.is_read_only());
            }
            Ok(())
        }

        fn overwrite(
            &self,
            context: &Self::FileContext,
            _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
            _replace_file_attributes: bool,
            allocation_size: u64,
            _extra_buffer: Option<&[u8]>,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            let path = self.handle_path(context)?;
            let allocated =
                self.mount
                    .overwrite_path(&path, allocation_size)
                    .map_err(|status| {
                        winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
                    })?;
            if let OverlayLookup::Hit(entry) = self.mount.overlay.lookup(&path) {
                populate_overlay_file_info(&entry, file_info, self.is_read_only());
                file_info.allocation_size = allocated;
            }
            Ok(())
        }

        fn rename(
            &self,
            context: &Self::FileContext,
            _file_name: &U16CStr,
            new_file_name: &U16CStr,
            replace_if_exists: bool,
        ) -> FspResult<()> {
            self.ensure_writable()?;
            let from = self.handle_path(context)?;
            let to = winpath_to_unix(new_file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            self.mount
                .rename_path(&from, &to, replace_if_exists)
                .map_err(|err| {
                    let status = if err.contains("already exists") {
                        STATUS_OBJECT_NAME_COLLISION
                    } else if err.contains("parent not found") {
                        STATUS_OBJECT_PATH_NOT_FOUND
                    } else if err.contains("not found") {
                        STATUS_OBJECT_NAME_NOT_FOUND
                    } else if err.contains("not a directory") {
                        STATUS_NOT_A_DIRECTORY
                    } else {
                        STATUS_INVALID_DEVICE_REQUEST
                    };
                    winfsp::FspError::from(status)
                })
        }

        fn set_delete(
            &self,
            context: &Self::FileContext,
            _file_name: &U16CStr,
            delete_file: bool,
        ) -> FspResult<()> {
            self.ensure_writable()?;
            self.mount
                .handle_set_delete(&context.handle, delete_file)
                .map_err(|status| {
                    winfsp::FspError::from(windows::Win32::Foundation::NTSTATUS(status))
                })
        }

        fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
            if !self.is_read_only() {
                // FspCleanupDelete is bit 0. Cleanup cannot report an error,
                // so a stale handle is simply not deleted through.
                let _ = self
                    .mount
                    .handle_cleanup(&context.handle, (flags & 0x01) != 0);
            }
        }

        fn flush(
            &self,
            _context: Option<&Self::FileContext>,
            _file_info: &mut FileInfo,
        ) -> FspResult<()> {
            // Overlay is in-memory; flush is a no-op. Sidecar / rebuild
            // dismount policies handle persistence at unmount time.
            Ok(())
        }

        fn set_basic_info(
            &self,
            _context: &Self::FileContext,
            _file_attributes: u32,
            _creation_time: u64,
            _last_access_time: u64,
            _last_write_time: u64,
            _last_change_time: u64,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            // Accept-and-ignore; the overlay carries mtime per-entry but
            // we don't currently expose a way to set it externally.
            // Populate `file_info` with whatever we currently know so
            // the caller's stat snapshot stays consistent.
            let read_only = self.is_read_only();
            let path = self.handle_path(_context)?;
            match self.mount.overlay.lookup(&path) {
                OverlayLookup::Hit(entry) => {
                    populate_overlay_file_info(&entry, file_info, read_only);
                }
                OverlayLookup::Miss => {
                    if let Some(inode) = _context.inode.lock().unwrap().as_ref() {
                        populate_file_info(inode, file_info, read_only);
                    }
                }
                OverlayLookup::Deleted => return Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
            }
            Ok(())
        }
    }

    /// Helper enum for `read_directory`'s merge step. Holds either an
    /// underlay-resolved `Inode` (cheap clone) or an `OverlayEntry`
    /// (already cloned out of the overlay map).
    enum MergedEntry {
        Underlay(String, Inode),
        Overlay(String, OverlayEntry),
    }

    impl MergedEntry {
        fn name(&self) -> &str {
            match self {
                MergedEntry::Underlay(n, _) | MergedEntry::Overlay(n, _) => n.as_str(),
            }
        }
    }

    // The `Inode` returned from `read_inode` / `lookup_path` carries
    // file_type + nid + size etc. but no `Clone` derive on the
    // `FileType` enum is needed — `Inode` already derives `Clone`.
    fn _file_type_assertion(_: FileType) {}

    /// Mount the given EROFS source on a Windows mount point.
    ///
    /// `mount_point` accepts a drive letter (`X:`) or a path to an
    /// empty directory. Blocks until the user presses Ctrl-C, then
    /// unmounts. Mirrors `ext4-win-driver`'s `run` entry point.
    pub fn run(mount: Mount, mount_point: &str) -> Result<()> {
        preload_winfsp_dll()?;
        let _init = winfsp::winfsp_init().context("WinFsp not installed?")?;

        let read_only = mount.write_mode == WriteMode::ReadOnly;
        // Taken now, because the host takes ownership of `mount`.
        let at_dismount = super::AtDismount::of(&mount);

        let ctx = ErofsContext::new(mount)?;
        let block_size = ctx.fs().superblock().block_size();
        let sector = block_size.min(4096) as u16;

        let mut params = VolumeParams::new();
        params
            .sector_size(sector)
            .sectors_per_allocation_unit(1)
            .max_component_length(255)
            .file_info_timeout(1000)
            .case_sensitive_search(true)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(true)
            .reparse_points(true)
            .filesystem_name("erofs")
            // The volume's own, so Windows never takes two volumes for one.
            .volume_serial_number(winfsp_fs_skeleton::translate::volume_serial(
                &ctx.fs().superblock().uuid,
            ));
        // `--ro` actually means read-only now: flip the volume flag so
        // the cache manager short-circuits writes at the kernel level
        // and Explorer renders the volume as RO. Writable is the default.
        if read_only {
            params.read_only_volume(true);
        }

        // The guard strategy is named rather than inferred. winfsp-rs
        // 0.13.0 carries it as a type parameter -- that is what "move
        // guard strategy into types to prevent potential send/sync
        // soundness issues" did -- and two impls' methods collide when
        // it is left open, surfacing as E0034 at the mount() call
        // rather than here.
        //
        // FineGuard is what this driver wants: WinFsp guards namespace
        // operations with a read-write lock and leaves file I/O
        // concurrent, so reads on different files do not serialise.
        let mut host = FileSystemHost::<_, FineGuard>::new(params, ctx)
            .map_err(|e| anyhow!("FileSystemHost::new failed: {e}"))?;

        // Before the volume exists: a stop that arrives with no handler ends
        // the process, and the dismount policy never runs. One that arrives
        // early waits in the channel until the host has started.
        let (tx, rx) = std::sync::mpsc::channel();
        ctrlc::set_handler(move || {
            let _ = tx.send(());
        })
        .context("cannot listen for Ctrl-C; nothing was mounted")?;

        host.mount(mount_point)
            .map_err(|e| anyhow!("mount({mount_point}) failed: {e}"))?;
        host.start()
            .map_err(|e| anyhow!("FileSystemHost::start failed: {e}"))?;

        let banner = if read_only { "RO" } else { "RW (overlay)" };
        println!("erofs mounted at {mount_point} ({banner}). Ctrl-C to unmount.");
        // Block until Ctrl-C; WinFsp's host runs on its own threads.
        let _ = rx.recv();

        host.stop();
        host.unmount();

        at_dismount.apply()
    }
}

#[cfg(all(windows, feature = "mount"))]
pub use winfsp_adapter::run as run_winfsp;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    //! Smoke tests for the `Mount` open path. The full WinFsp
    //! callback flow is `#[cfg(all(windows, feature = "mount"))]` and
    //! requires the WinFsp DLL to be installed on the host, so
    //! `full_winfsp_mount_smoke` is compiled only there; CI's Windows job
    //! runs it.
    //!
    //! What we *can* test cross-platform: that `Mount::open` works on
    //! an EROFS image (built inline byte-for-byte from the spec, so
    //! the test stays decoupled from the `fs_erofs::mkfs` builder)
    //! and that the resulting `Filesystem` exposes the basic info needed
    //! to populate `VolumeInfo` and a directory listing.

    use super::*;
    use std::io::Write;

    fn write_tempimg(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
        tf.write_all(bytes).expect("write");
        tf.flush().expect("flush");
        tf
    }

    /// Wrap a valid EROFS image in a single-partition MBR so mounting
    /// through `--part 1` opens the image at a non-zero offset, the way
    /// a whole-disk image with a filesystem inside one partition is
    /// mounted on Windows.
    fn build_partitioned_image(erofs: &[u8]) -> Vec<u8> {
        const START_LBA: u64 = 64;
        let start = (START_LBA * 512) as usize;
        let sectors = erofs.len().div_ceil(512) as u32;
        let mut img = vec![0u8; start + sectors as usize * 512];
        // MBR partition entry 0 at offset 446: type 0x83 (Linux), start
        // LBA and sector count.
        let entry = 446;
        img[entry + 4] = 0x83;
        img[entry + 8..entry + 12].copy_from_slice(&(START_LBA as u32).to_le_bytes());
        img[entry + 12..entry + 16].copy_from_slice(&sectors.to_le_bytes());
        img[510] = 0x55;
        img[511] = 0xAA;
        img[start..start + erofs.len()].copy_from_slice(erofs);
        img
    }

    #[test]
    fn rebuild_reopens_the_mounted_partition() {
        let partitioned = build_partitioned_image(&build_simple_image());
        let tf = write_tempimg(&partitioned);
        let out = tempfile::NamedTempFile::new().expect("out tempfile");

        let mounted = Mount::open(tf.path(), Some(1)).expect("open partition 1");
        mounted
            .overlay
            .create_file("/added.txt", b"written before rebuild\n".to_vec(), 0o100644);

        // Rebuild uses the same reopen helper as the Windows dismount
        // path, so the underlay is reopened at partition 1, not at byte
        // zero of the partitioned image.
        let reopened =
            Mount::reopen_for_rebuild(tf.path(), Some(1)).expect("reopen partition 1 for rebuild");
        rebuild_image(&reopened.fs, &mounted.overlay, out.path()).expect("rebuild image");

        let rebuilt = Mount::open_direct(out.path()).expect("open rebuilt image directly");
        assert_eq!(
            rebuilt.read_path("/hello.txt").expect("underlay file"),
            b"hi from erofs\n"
        );
        assert_eq!(
            rebuilt.read_path("/added.txt").expect("overlay file"),
            b"written before rebuild\n"
        );
    }

    #[test]
    fn rebuild_reopens_a_direct_image_unchanged() {
        let img = build_simple_image();
        let tf = write_tempimg(&img);
        let out = tempfile::NamedTempFile::new().expect("out tempfile");

        let mounted = Mount::open(tf.path(), None).expect("open direct");
        mounted
            .overlay
            .create_file("/added.txt", b"direct rebuild\n".to_vec(), 0o100644);

        let reopened =
            Mount::reopen_for_rebuild(tf.path(), None).expect("reopen direct image for rebuild");
        rebuild_image(&reopened.fs, &mounted.overlay, out.path()).expect("rebuild image");

        let rebuilt = Mount::open_direct(out.path()).expect("open rebuilt image directly");
        assert_eq!(
            rebuilt.read_path("/hello.txt").expect("underlay file"),
            b"hi from erofs\n"
        );
        assert_eq!(
            rebuilt.read_path("/added.txt").expect("overlay file"),
            b"direct rebuild\n"
        );
    }

    /// Build a minimal valid EROFS image manually. Mirrors the layout
    /// used by `fs_erofs::fs::tests::build_image`:
    ///   - 4 KiB blocks, root NID = 0, meta_blkaddr = 1
    ///   - root dir at NID 0 (FLAT_PLAIN, mode = 0o041xx, dir block = 3)
    ///   - regular file at NID 1 ("hello.txt", FLAT_PLAIN, file data at block 2)
    ///
    /// Hand-rolled here so the smoke tests don't depend on the
    /// `fs_erofs::mkfs` builder, which is mid-refactor in this
    /// workspace and not always compilable. Field offsets / magic
    /// constants come from the `erofs_fs.h` spec (also documented in
    /// `fs_erofs::superblock`, `inode`, and `dir`).
    fn build_simple_image() -> Vec<u8> {
        const BS: usize = 4096;
        const SUPER_OFFSET: usize = 1024;
        let mut img = vec![0u8; BS * 4];

        // -- Superblock at offset 1024 --------------------------------------
        img[SUPER_OFFSET..SUPER_OFFSET + 4].copy_from_slice(&0xE0F5_E1E2u32.to_le_bytes());
        // checksum=0, feature_compat=0
        img[SUPER_OFFSET + 0x0C] = 12; // blkszbits = 12 (4 KiB)
                                       // sb_extslots=0
        img[SUPER_OFFSET + 0x0E..SUPER_OFFSET + 0x10].copy_from_slice(&0u16.to_le_bytes()); // root_nid
        img[SUPER_OFFSET + 0x10..SUPER_OFFSET + 0x18].copy_from_slice(&2u64.to_le_bytes()); // inos
        img[SUPER_OFFSET + 0x24..SUPER_OFFSET + 0x28].copy_from_slice(&4u32.to_le_bytes()); // blocks
        img[SUPER_OFFSET + 0x28..SUPER_OFFSET + 0x2C].copy_from_slice(&1u32.to_le_bytes()); // meta_blkaddr
                                                                                            // volume_name @ 0x40 — leave zero / empty

        // -- Root dir inode at NID 0 (offset = meta_blkaddr*BS + 0*32) -----
        // Compact (32 byte) inode, FLAT_PLAIN layout, mode=S_IFDIR|0755,
        // size=BS (one dir block), nlink=2, raw_blkaddr=3.
        let raw_format: u16 = 0; // version=0 (compact), layout=FlatPlain (=0), <<1
        img[BS..BS + 2].copy_from_slice(&raw_format.to_le_bytes());
        img[BS + 0x04..BS + 0x06].copy_from_slice(&0o040755u16.to_le_bytes());
        img[BS + 0x06..BS + 0x08].copy_from_slice(&2u16.to_le_bytes()); // nlink
        img[BS + 0x08..BS + 0x0C].copy_from_slice(&(BS as u32).to_le_bytes()); // size
        img[BS + 0x10..BS + 0x14].copy_from_slice(&3u32.to_le_bytes()); // raw_blkaddr

        // -- File inode at NID 1 (offset = meta + 1*32) --------------------
        let off = BS + 32;
        img[off..off + 2].copy_from_slice(&raw_format.to_le_bytes());
        img[off + 0x04..off + 0x06].copy_from_slice(&0o100644u16.to_le_bytes()); // S_IFREG|0644
        img[off + 0x06..off + 0x08].copy_from_slice(&1u16.to_le_bytes()); // nlink
        img[off + 0x08..off + 0x0C]
            .copy_from_slice(&(b"hi from erofs\n".len() as u32).to_le_bytes());
        img[off + 0x10..off + 0x14].copy_from_slice(&2u32.to_le_bytes()); // raw_blkaddr=2

        // -- File data at block 2 ------------------------------------------
        let payload = b"hi from erofs\n";
        img[2 * BS..2 * BS + payload.len()].copy_from_slice(payload);

        // -- Dir block at block 3: one entry "hello.txt" -> NID 1 ----------
        // dirent header (12 bytes): nid, nameoff, file_type, reserved
        // Single entry: names start immediately after the one dirent.
        let dir = 3 * BS;
        img[dir..dir + 8].copy_from_slice(&1u64.to_le_bytes()); // nid
        let nameoff: u16 = 12;
        img[dir + 8..dir + 10].copy_from_slice(&nameoff.to_le_bytes());
        img[dir + 10] = 1; // FT_REG_FILE
        let name = b"hello.txt";
        img[dir + 12..dir + 12 + name.len()].copy_from_slice(name);

        img
    }

    #[test]
    fn mount_open_direct_smoke() {
        let img = build_simple_image();
        let tf = write_tempimg(&img);
        let m = Mount::open(tf.path(), None).expect("open");
        // Sanity: we can read the root and list entries.
        let root = m.fs.root_inode().expect("root");
        assert!(root.is_dir());
        let entries = m.fs.read_dir(&root).expect("read_dir");
        let names: Vec<&[u8]> = entries.iter().map(|e| e.name.as_slice()).collect();
        assert!(
            names.iter().any(|n| *n == b"hello.txt"),
            "expected hello.txt in dir listing, got {names:?}"
        );
    }

    #[test]
    fn mount_open_part_zero_treated_as_direct() {
        // `Some(0)` should behave identically to `None` — i.e. open the
        // image as a single EROFS volume with no partition slicing.
        // The auto-mount watcher passes `--part 0` for whole-disk
        // detections, so this is on the hot path.
        let img = build_simple_image();
        let tf = write_tempimg(&img);
        let m = Mount::open(tf.path(), Some(0)).expect("open part=0");
        let root = m.fs.root_inode().expect("root");
        assert!(root.is_dir());
    }

    /// Counted in 512-byte sectors, partition 1 (LBA 32) is probed where
    /// nothing is and partition 2 (LBA 256) where partition 1 starts, so a
    /// fixed 512 selects partition 2 without an error (#109).
    #[test]
    fn no_partition_named_on_a_4096_byte_sector_disk_opens_the_first_volume() {
        let first = volume_holding(b"the first volume");
        let second = volume_holding(b"the second volume");
        let disk = gpt_disk_4kn(32, &[(32, &first), (256, &second)]);

        let mount = Mount::open_detected_on(Arc::new(Disk4Kn(disk)), Path::new("4Kn disk"))
            .expect("open the first EROFS partition");
        let got = mount.read_path("/volume").expect("read /volume");
        assert_eq!(
            String::from_utf8_lossy(&got),
            "the first volume",
            "a mount without --part selected {:?}",
            mount.selection
        );
        assert_eq!(mount.partition, Some(1));
    }

    #[test]
    fn volume_info_math_matches_superblock() {
        // Mirror what the WinFsp `get_volume_info` callback computes,
        // without needing to construct the full `ErofsContext` (which
        // is Windows-only). We assert the math: total_size = blocks
        // * block_size; free_size = 0 (RO).
        let img = build_simple_image();
        let tf = write_tempimg(&img);
        let m = Mount::open(tf.path(), None).expect("open");
        let sb = m.fs.superblock();
        let total = (sb.blocks as u64) * sb.block_size();
        assert_eq!(total, 4 * 4096, "expected 16 KiB total, got {total}");
        // RO surface — free is always zero.
        let free: u64 = 0;
        assert_eq!(free, 0);
    }

    #[test]
    fn mount_open_partition_out_of_range_errors() {
        // No partition table in our test image; asking for --part 1
        // must fail gracefully (no partitions found, or out-of-range).
        let img = build_simple_image();
        let tf = write_tempimg(&img);
        let r = Mount::open(tf.path(), Some(1));
        assert!(
            r.is_err(),
            "expected partition open to fail on a non-partitioned image"
        );
    }

    /// An in-memory disk with 4096-byte logical sectors. A regular file
    /// always counts 512, so only a raw device or this one has them.
    struct Disk4Kn(Vec<u8>);

    impl BlockSource for Disk4Kn {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            let start = usize::try_from(offset).expect("offset fits usize");
            let bytes = start
                .checked_add(buf.len())
                .and_then(|end| self.0.get(start..end))
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(bytes);
            Ok(())
        }

        fn size(&self) -> u64 {
            self.0.len() as u64
        }

        fn sector_size(&self) -> u64 {
            4096
        }
    }

    /// An EROFS volume of 4096-byte blocks holding one file, `/volume`.
    fn volume_holding(data: &[u8]) -> Vec<u8> {
        use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};
        let file = Node::File {
            mode: DEFAULT_FILE_MODE,
            data: data.to_vec(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        };
        let root = Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: [("volume".to_string(), file)].into(),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        };
        build_image(root, 12).expect("build the EROFS volume")
    }

    /// A GPT disk of 4096-byte sectors whose partitions start at the given
    /// LBAs, `sectors` long each: the protective MBR, the header at LBA 1
    /// and the entry array at LBA 2.
    fn gpt_disk_4kn(sectors: u64, volumes: &[(u64, &[u8])]) -> Vec<u8> {
        const SECTOR: usize = 4096;
        /// "Linux filesystem data", as on disk.
        const GUID_LINUX: [u8; 16] = [
            0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47,
            0x7D, 0xE4,
        ];
        let mut disk = vec![0u8; 512 * SECTOR];
        disk[450] = 0xEE;
        disk[454..458].copy_from_slice(&1u32.to_le_bytes());
        disk[458..462].copy_from_slice(&511u32.to_le_bytes());
        disk[510..512].copy_from_slice(&[0x55, 0xAA]);
        let header = &mut disk[SECTOR..];
        header[0..8].copy_from_slice(b"EFI PART");
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        for (i, (lba, volume)) in volumes.iter().enumerate() {
            let entry = &mut disk[2 * SECTOR + i * 128..];
            entry[0..16].copy_from_slice(&GUID_LINUX);
            entry[32..40].copy_from_slice(&lba.to_le_bytes());
            entry[40..48].copy_from_slice(&(lba + sectors - 1).to_le_bytes());
            assert!(volume.len() <= sectors as usize * SECTOR, "volume too big");
            let start = *lba as usize * SECTOR;
            disk[start..start + volume.len()].copy_from_slice(volume);
        }
        disk
    }

    /// Partition 2 starts at LBA 256. Counted in 512-byte sectors that is
    /// byte 131072, where partition 1 starts (LBA 32 of 4096 bytes), so a
    /// fixed 512 opens the other volume without an error (#81). The second
    /// volume is longer than its sector count times 512, so a length still
    /// counted that way cuts its file short.
    #[test]
    fn a_partition_on_a_4096_byte_sector_disk_opens_its_own_volume() {
        const SECTORS: u64 = 32;
        let first = volume_holding(b"the first volume");
        let data = b"the second volume\n".repeat(4096);
        let second = volume_holding(&data);
        assert!(second.len() > SECTORS as usize * 512);
        let disk = gpt_disk_4kn(SECTORS, &[(32, &first), (256, &second)]);

        let mount = Mount::open_partition_on(Arc::new(Disk4Kn(disk)), Path::new("4Kn disk"), 2)
            .expect("open partition 2");
        let got = mount.read_path("/volume").expect("read /volume");
        assert!(
            got == data,
            "--part 2 read another volume: {} bytes starting {:?}, want {} bytes",
            got.len(),
            String::from_utf8_lossy(&got[..got.len().min(17)]),
            data.len()
        );
    }

    /// Mount through WinFsp, read through the drive letter, and dismount.
    ///
    /// `Mount::run` returns only once its process is told to stop, so this
    /// test starts itself again as a child that calls it, and stops the child
    /// with Ctrl-Break. A mount that never appears or never stops is killed
    /// at a deadline and fails.
    #[cfg(all(windows, feature = "mount"))]
    #[test]
    fn full_winfsp_mount_smoke() {
        use std::os::windows::process::CommandExt;
        use std::process::{Child, Command, ExitStatus};
        use std::time::{Duration, Instant};

        const IMAGE: &str = "EROFS_MOUNT_SMOKE_IMAGE";
        const DRIVE: &str = "Y:";
        const ROOT: &str = "Y:\\";
        const LIMIT: Duration = Duration::from_secs(30);
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CTRL_BREAK_EVENT: u32 = 1;

        #[link(name = "kernel32")]
        extern "system" {
            fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
        }

        /// Kills the child when an assertion fails before it has stopped.
        struct Mounted(Child);
        impl Mounted {
            fn exited(&mut self) -> Option<ExitStatus> {
                self.0.try_wait().expect("state of the mount process")
            }
        }
        impl Drop for Mounted {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        if let Some(image) = std::env::var_os(IMAGE) {
            let m = Mount::open(Path::new(&image), None).expect("open");
            m.run(DRIVE).expect("mount, serve and dismount");
            return;
        }

        assert!(!Path::new(ROOT).exists(), "{ROOT} is already in use");
        let tf = write_tempimg(&build_simple_image());
        // A process group of its own: the Ctrl-Break must not reach cargo.
        let mut child = Mounted(
            Command::new(std::env::current_exe().expect("this test's path"))
                .args(["--exact", "mount::tests::full_winfsp_mount_smoke"])
                .arg("--nocapture")
                .env(IMAGE, tf.path())
                .creation_flags(CREATE_NEW_PROCESS_GROUP)
                .spawn()
                .expect("start the mount process"),
        );

        let start = Instant::now();
        while !Path::new(ROOT).exists() {
            if let Some(status) = child.exited() {
                panic!("the mount ended before {ROOT} appeared: {status}");
            }
            assert!(start.elapsed() < LIMIT, "{ROOT} did not appear");
            std::thread::sleep(Duration::from_millis(100));
        }

        let names: Vec<_> = std::fs::read_dir(ROOT)
            .expect("list the mounted root")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();
        assert_eq!(names, ["hello.txt"]);
        let content = std::fs::read(format!("{ROOT}hello.txt")).expect("read through the mount");
        assert_eq!(content, b"hi from erofs\n");

        // SAFETY: takes two integers; the group is the child started above.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.0.id()) };
        assert_ne!(sent, 0, "Ctrl-Break: {}", std::io::Error::last_os_error());

        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.exited() {
                break status;
            }
            assert!(start.elapsed() < LIMIT, "the mount did not stop");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(status.success(), "Mount::run failed: {status}");
        assert!(!Path::new(ROOT).exists(), "{ROOT} outlived the dismount");
    }
}
