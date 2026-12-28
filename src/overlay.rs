//! In-memory read-write overlay for the read-only EROFS mount.
//!
//! EROFS is fundamentally read-only at the format level — the on-disk
//! image carries no journal, no allocation bitmap, no free-space
//! bookkeeping. To present a writable Windows volume on top of an EROFS
//! image, the WinFsp adapter consults this `Overlay` BEFORE every read
//! and stages every mutation INTO it. The underlay (`fs_erofs::Filesystem`)
//! is never touched.
//!
//! Lookup precedence:
//! 1. Overlay `Hit(entry)` → entry's contents are returned (or, for
//!    `Deleted`, NotFound is propagated).
//! 2. Overlay `Miss` → fall through to the EROFS underlay.
//!
//! Path normalisation: every public method takes a `&str` and stores
//! a canonicalised key — a leading `/`, no trailing `/` (except for the
//! root itself), and `.` / `..` segments resolved before insertion.
//! This keeps overlay state consistent across WinFsp's mixed
//! `\foo\bar` / `\foo\bar\` / `\foo\.\bar` callback conventions.
//!
//! Concurrency: the overlay is wrapped in an `RwLock<BTreeMap<...>>`.
//! Reads (lookup, iter_dir) take a shared lock; writes take an exclusive
//! one. WinFsp dispatches per-file callbacks from worker threads, so
//! multiple readers hitting the same overlay-clean path proceed in
//! parallel and only writers serialise.
//!
//! License posture: GPL-3-or-later (matches the surrounding crate). All
//! code below is independently written from the design doc; no
//! adaptation of overlayfs / unionfs / fuse-overlayfs source.

use std::collections::{BTreeMap, BTreeSet, TryReserveError};
use std::ops::Deref;
use std::path::Path;
use std::sync::{Arc, RwLock};

/// A staged file's content, shared by every clone.
///
/// Cloning it copies no bytes, so a look at a staged file costs the same
/// whatever its size (#113). It reads as a `[u8]`; a caller that needs bytes
/// of its own asks for them with [`FileContent::try_to_vec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContent(Arc<Vec<u8>>);

impl FileContent {
    /// A copy of the content, for a caller that changes or keeps it.
    ///
    /// # Errors
    ///
    /// When the allocator refuses the copy. `to_vec` would end the process,
    /// and the staged changes with it.
    pub fn try_to_vec(&self) -> Result<Vec<u8>, TryReserveError> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(self.len())?;
        copy.extend_from_slice(self);
        Ok(copy)
    }
}

impl Deref for FileContent {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for FileContent {
    fn from(content: Vec<u8>) -> Self {
        Self(Arc::new(content))
    }
}

impl PartialEq<Vec<u8>> for FileContent {
    fn eq(&self, other: &Vec<u8>) -> bool {
        *self.0 == *other
    }
}

/// Written as the plain bytes, as the sidecar always has.
#[cfg(feature = "overlay-sidecar")]
impl serde::Serialize for FileContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
    }
}

#[cfg(feature = "overlay-sidecar")]
impl<'de> serde::Deserialize<'de> for FileContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::from)
    }
}

use crate::image_file::ImageFile;

/// Per-path overlay state. Each variant carries the full bytes / metadata
/// the read-side callbacks need so a `Hit` is self-contained — neither
/// `read` nor `get_file_info` needs to touch the underlay once a path is
/// covered by the overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "overlay-sidecar",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum OverlayEntry {
    /// File the overlay holds in its own right: created there, or moved
    /// there. An underlay file at the same path is a different file.
    Created {
        content: FileContent,
        mode: u16,
        mtime: u64,
        /// The nanoseconds of `mtime`: those of a moved entry that was not
        /// modified, and 0 for a time taken in the mount.
        #[cfg_attr(
            feature = "overlay-sidecar",
            serde(default, skip_serializing_if = "is_zero")
        )]
        mtime_nsec: u32,
        /// The underlay path of a moved file, which a rebuild takes the
        /// ownership and xattrs from. `None` for a new file.
        #[cfg_attr(
            feature = "overlay-sidecar",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        origin: Option<String>,
    },
    /// File from the underlay, modified in the overlay. We always store
    /// the FULL post-modification content so subsequent reads / writes
    /// don't have to consult the underlay again. The original underlay
    /// inode is unaffected, and a rebuild takes the ownership and xattrs
    /// from it, so this is only ever used at that inode's own path.
    Modified {
        content: FileContent,
        mode: u16,
        mtime: u64,
    },
    /// Path explicitly deleted. Reads must return
    /// `STATUS_OBJECT_NAME_NOT_FOUND` even if the underlay still has an
    /// entry at this path.
    Deleted,
    /// Directory the overlay holds in its own right: created there, or
    /// moved there.
    CreatedDir {
        mode: u16,
        mtime: u64,
        /// As for `Created`.
        #[cfg_attr(
            feature = "overlay-sidecar",
            serde(default, skip_serializing_if = "is_zero")
        )]
        mtime_nsec: u32,
        /// As for `Created`.
        #[cfg_attr(
            feature = "overlay-sidecar",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        origin: Option<String>,
        /// Whatever the underlay has beneath this path is gone: the
        /// directory took a deleted one's place. [`Overlay::snapshot`] sets
        /// it, for a reader that has only the entries; the overlay's own
        /// record is `opaque_dirs`, and a lookup leaves this false.
        #[cfg_attr(
            feature = "overlay-sidecar",
            serde(default, skip_serializing_if = "std::ops::Not::not")
        )]
        opaque: bool,
    },
}

impl OverlayEntry {
    /// True if the entry represents a directory (vs a regular file or
    /// tombstone). Used by `iter_dir` to decide whether to recurse.
    pub fn is_dir(&self) -> bool {
        matches!(self, OverlayEntry::CreatedDir { .. })
    }

    /// True for tombstones; reads on these paths must surface NotFound
    /// instead of falling through to the underlay.
    pub fn is_deleted(&self) -> bool {
        matches!(self, OverlayEntry::Deleted)
    }

    /// File-content accessor. Returns `None` for tombstones and
    /// directories (which carry no payload).
    pub fn content(&self) -> Option<&[u8]> {
        match self {
            OverlayEntry::Created { content, .. } | OverlayEntry::Modified { content, .. } => {
                Some(content)
            }
            OverlayEntry::Deleted | OverlayEntry::CreatedDir { .. } => None,
        }
    }

    /// `mode` accessor (Linux-style mode bits — the high nibble is the
    /// file type). Tombstones report 0.
    pub fn mode(&self) -> u16 {
        match self {
            OverlayEntry::Created { mode, .. }
            | OverlayEntry::Modified { mode, .. }
            | OverlayEntry::CreatedDir { mode, .. } => *mode,
            OverlayEntry::Deleted => 0,
        }
    }

    /// Last-write timestamp (unix-epoch seconds). Tombstones report 0.
    pub fn mtime(&self) -> u64 {
        match self {
            OverlayEntry::Created { mtime, .. }
            | OverlayEntry::Modified { mtime, .. }
            | OverlayEntry::CreatedDir { mtime, .. } => *mtime,
            OverlayEntry::Deleted => 0,
        }
    }

    /// The nanoseconds that go with [`OverlayEntry::mtime`].
    pub fn mtime_nsec(&self) -> u32 {
        match self {
            OverlayEntry::Created { mtime_nsec, .. }
            | OverlayEntry::CreatedDir { mtime_nsec, .. } => *mtime_nsec,
            OverlayEntry::Modified { .. } | OverlayEntry::Deleted => 0,
        }
    }
}

/// Leaves a zero `mtime_nsec` out of the sidecar.
#[cfg(feature = "overlay-sidecar")]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Tri-state lookup result. The WinFsp adapter dispatches on this:
/// `Hit` → answer from overlay; `Deleted` → return NotFound; `Miss` →
/// consult underlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayLookup {
    /// The overlay has a positive entry at this path.
    Hit(OverlayEntry),
    /// The overlay has a tombstone at this path. Callers must NOT fall
    /// through to the underlay — the path is logically gone.
    Deleted,
    /// No overlay entry. Caller should consult the underlay.
    Miss,
}

/// Stable per-path object identifiers for open handles (#138).
///
/// A path's identity survives content modifications but changes when the
/// object at that path is replaced or recreated. An open handle remembers
/// the identity it opened and can tell a stale path from its own object.
struct PathIds {
    next: u64,
    by_path: BTreeMap<String, u64>,
}

impl PathIds {
    fn new() -> Self {
        Self {
            next: 1,
            by_path: BTreeMap::new(),
        }
    }

    fn ensure(&mut self, key: &str) -> u64 {
        if let Some(&id) = self.by_path.get(key) {
            return id;
        }
        let id = self.next;
        self.next += 1;
        self.by_path.insert(key.to_string(), id);
        id
    }

    fn remove(&mut self, key: &str) {
        self.by_path.remove(key);
    }

    fn remove_prefix(&mut self, key: &str) {
        let prefix = child_prefix(key);
        self.by_path
            .retain(|k, _| k != key && !k.starts_with(&prefix));
    }

    fn replace(&mut self, key: &str) -> u64 {
        self.remove(key);
        self.ensure(key)
    }
}

/// Read-write overlay layered atop the read-only EROFS underlay.
pub struct Overlay {
    /// Path → overlay state. Paths are stored normalised
    /// (leading `/`, no trailing `/`, `.`/`..` resolved).
    entries: RwLock<BTreeMap<String, OverlayEntry>>,
    /// Directories recreated after a deletion (or created below one), and
    /// directories renamed over a deleted path.
    /// Their old underlay subtree stays hidden, while overlay-created
    /// children beneath them remain visible.
    opaque_dirs: RwLock<BTreeSet<String>>,
    /// Path → stable object identity for open handles. Kept beside the
    /// entries so overlay serialisation is unchanged.
    path_ids: RwLock<PathIds>,
    /// The file the overlay lies over, which a dismount's output must not
    /// replace. `None` for a device, or if there is no underlay.
    image: Option<ImageFile>,
}

impl Default for Overlay {
    fn default() -> Self {
        Self::new()
    }
}

impl Overlay {
    /// Construct an empty overlay. All paths Miss until the first
    /// `create_file` / `write_file` / `create_dir` / `delete` call.
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(BTreeMap::new()),
            opaque_dirs: RwLock::new(BTreeSet::new()),
            path_ids: RwLock::new(PathIds::new()),
            image: None,
        }
    }

    /// An empty overlay over the image at `image`, a file or a device.
    pub fn over(image: &Path) -> Self {
        Self {
            image: ImageFile::new(image),
            ..Self::new()
        }
    }

    pub(crate) fn image(&self) -> Option<&ImageFile> {
        self.image.as_ref()
    }

    /// Number of paths covered by the overlay (positive entries +
    /// tombstones combined). Used by the dismount-policy code as a
    /// "is this dirty?" signal — a fresh mount that did no writes
    /// reports zero.
    pub fn changes_count(&self) -> usize {
        self.entries.read().expect("overlay lock poisoned").len()
    }

    /// The stable identity of the object at `path`, minting one if the
    /// path has not been observed yet.
    pub fn ensure_object_id(&self, path: &str) -> u64 {
        let key = normalize_path(path);
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        ids.ensure(&key)
    }

    /// The identity already assigned to `path`, if it has one.
    pub fn object_id(&self, path: &str) -> Option<u64> {
        let key = normalize_path(path);
        let ids = self.path_ids.read().expect("overlay lock poisoned");
        ids.by_path.get(&key).copied()
    }

    /// Look up `path` in the overlay. The WinFsp adapter calls this
    /// before consulting the underlay on every read-side callback.
    ///
    /// A tombstone on any ancestor hides every descendant too: deleting
    /// `/dir` removes `/dir/child` from the underlay view even though
    /// the underlay still carries the child.
    /// A file on any ancestor does the same, because a file has nothing
    /// beneath it, whatever directory the underlay has at its path.
    ///
    /// The entry shares the staged content and does not copy it.
    pub fn lookup(&self, path: &str) -> OverlayLookup {
        let key = normalize_path(path);
        let map = self.entries.read().expect("overlay lock poisoned");
        if matches!(map.get(&key), Some(OverlayEntry::Deleted)) {
            return OverlayLookup::Deleted;
        }
        if has_non_dir_ancestor(&map, &key) {
            return OverlayLookup::Deleted;
        }
        if let Some(entry) = map.get(&key) {
            return OverlayLookup::Hit(entry.clone());
        }
        let opaque = self.opaque_dirs.read().expect("overlay lock poisoned");
        if has_opaque_ancestor(&opaque, &key) {
            return OverlayLookup::Deleted;
        }
        OverlayLookup::Miss
    }

    /// Stage `path` as MODIFIED with the supplied content. Used by the
    /// `write` / `set_file_size` / `overwrite` callbacks once they've
    /// resolved the new full-file bytes. If the path was previously
    /// marked Created we keep it as Created (a brand-new file's
    /// subsequent writes are still creations from the underlay's POV).
    /// A path that was deleted, or that is below a deleted directory, is
    /// Created too: the underlay file there is gone.
    pub fn write_file(&self, path: &str, content: impl Into<FileContent>, mode: u16) {
        let content = content.into();
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        lift_recreated_ancestors(&mut map, &mut opaque, &mut ids, &key);
        opaque.remove(&key);
        let mtime = now_seconds();
        // `lift_recreated_ancestors` made every deleted ancestor opaque.
        let underlay_hidden = has_opaque_ancestor(&opaque, &key);
        let entry = match map.get(&key) {
            Some(OverlayEntry::Modified { .. }) => OverlayEntry::Modified {
                content,
                mode,
                mtime,
            },
            None if !underlay_hidden => OverlayEntry::Modified {
                content,
                mode,
                mtime,
            },
            // A write to a moved file does not change where it came from.
            Some(OverlayEntry::Created { origin, .. }) => OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec: 0,
                origin: origin.clone(),
            },
            // Brand-new file: the rebuild path emits it as a fresh inode
            // rather than carrying over an underlay one.
            _ => OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec: 0,
                origin: None,
            },
        };
        map.insert(key.clone(), entry);
        ids.ensure(&key);
    }

    /// Stage `path` as a brand-new file (no underlay counterpart).
    /// Used by the `create` callback. Replaces any existing overlay
    /// entry — a path that was previously Deleted then created again
    /// becomes Created (the tombstone is lifted).
    pub fn create_file(&self, path: &str, content: impl Into<FileContent>, mode: u16) {
        self.stage_file(path, content, mode, (now_seconds(), 0), None);
    }

    /// Stage `path` as a file moved there. `origin` is the underlay path
    /// it had, or `None` for one the underlay never held. `mtime` is the
    /// seconds and nanoseconds it had: a move does not modify it.
    pub(crate) fn stage_file(
        &self,
        path: &str,
        content: impl Into<FileContent>,
        mode: u16,
        (mtime, mtime_nsec): (u64, u32),
        origin: Option<String>,
    ) {
        let content = content.into();
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        lift_recreated_ancestors(&mut map, &mut opaque, &mut ids, &key);
        opaque.remove(&key);
        map.insert(
            key.clone(),
            OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec,
                origin,
            },
        );
        ids.replace(&key);
    }

    /// Stage `path` as a brand-new directory. Where the underlay is hidden
    /// it starts empty: entries left beneath it are dropped.
    pub fn create_dir(&self, path: &str, mode: u16) {
        self.insert_dir(path, mode, (now_seconds(), 0), None, false);
    }

    /// Stage `path` as a directory moved there; `mtime` and `origin` are as
    /// for [`Overlay::stage_file`]. The entries beneath it stay: they moved
    /// there with it, and [`Overlay::rename_tree`] dropped any others.
    pub(crate) fn stage_dir(
        &self,
        path: &str,
        mode: u16,
        mtime: (u64, u32),
        origin: Option<String>,
    ) {
        self.insert_dir(path, mode, mtime, origin, true);
    }

    fn insert_dir(
        &self,
        path: &str,
        mode: u16,
        (mtime, mtime_nsec): (u64, u32),
        origin: Option<String>,
        keep_children: bool,
    ) {
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        let was_deleted = matches!(map.get(&key), Some(OverlayEntry::Deleted));
        lift_recreated_ancestors(&mut map, &mut opaque, &mut ids, &key);
        let under_opaque = has_opaque_ancestor(&opaque, &key);
        let was_opaque = opaque.contains(&key);
        if (was_deleted || under_opaque) && !keep_children {
            let prefix = child_prefix(&key);
            map.retain(|k, _| !k.starts_with(&prefix));
            opaque.retain(|o| !o.starts_with(&prefix));
            ids.remove_prefix(&key);
            ids.ensure(&key);
        }
        map.insert(
            key.clone(),
            OverlayEntry::CreatedDir {
                mode,
                mtime,
                mtime_nsec,
                origin,
                opaque: false,
            },
        );
        if keep_children {
            ids.replace(&key);
        }
        if was_deleted || under_opaque || was_opaque {
            opaque.insert(key);
        } else {
            opaque.remove(&key);
        }
    }

    /// Stage `path` as a tombstone. Future reads return NotFound even
    /// if the underlay has an entry at this path. If the entry was a
    /// purely-overlay creation, the tombstone is functionally equivalent
    /// to dropping it — but we keep the explicit `Deleted` form so the
    /// dismount-rebuild path can distinguish "user deleted underlay file"
    /// from "user never created this."
    pub fn delete(&self, path: &str) {
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        let prefix = child_prefix(&key);
        map.retain(|k, _| k == &key || !k.starts_with(&prefix));
        opaque.retain(|o| o != &key && !o.starts_with(&prefix));
        ids.remove_prefix(&key);
        map.insert(key, OverlayEntry::Deleted);
    }

    /// Tombstone the underlay's entry at `path`, unless the overlay has an
    /// entry there or beneath it: [`Overlay::delete`] would drop those. A
    /// directory kept for what is beneath it still shows its other underlay
    /// children, so the caller hides each of them too.
    pub(crate) fn hide_underlay(&self, path: &str) {
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let prefix = child_prefix(&key);
        let holds_entries = map.contains_key(&key)
            || map
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(k, _)| k.starts_with(&prefix));
        if !holds_entries {
            let mut ids = self.path_ids.write().expect("overlay lock poisoned");
            ids.remove_prefix(&key);
            map.insert(key, OverlayEntry::Deleted);
        }
    }

    /// Move overlay state from `from` to `to`, including every overlay
    /// entry beneath a directory. The caller is expected to have already
    /// resolved the source content (whether from overlay or underlay)
    /// — `rename` here only touches overlay state. Returns Err if
    /// `from` is currently a tombstone (renaming a deleted thing).
    ///
    /// Spec resolution: we treat rename atomically WITHIN the overlay
    /// (one write-lock acquisition for both removals + insertions).
    /// The old path and every old child become Deleted (tombstones) so
    /// a subsequent lookup at the old path doesn't accidentally fall
    /// through to the underlay's still-present source. `to` adopts the
    /// source's entries under their new paths, and any existing overlay
    /// subtree at `to` is replaced.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), &'static str> {
        let from_key = normalize_path(from);
        let to_key = normalize_path(to);
        if from_key == to_key {
            return Ok(());
        }
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        match map.get(&from_key) {
            Some(OverlayEntry::Deleted) => return Err("rename: source is a tombstone"),
            Some(_) => {}
            None => {
                return Err("rename: source has no overlay entry; caller must stage source first")
            }
        }
        rename_subtree_locked(&mut map, &mut opaque, &mut ids, &from_key, &to_key)?;
        Ok(())
    }

    /// Move every overlay entry at `from` or beneath it to `to`, and
    /// tombstone the old prefix. Unlike [`Overlay::rename`] the source
    /// need not have an exact overlay entry: the caller (the mount's
    /// rename path) may have resolved the source from the underlay and
    /// staged its underlay children itself. Any existing overlay
    /// subtree at `to` is replaced.
    pub fn rename_tree(&self, from: &str, to: &str) -> Result<(), &'static str> {
        let from_key = normalize_path(from);
        let to_key = normalize_path(to);
        if from_key == to_key {
            return Ok(());
        }
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let mut ids = self.path_ids.write().expect("overlay lock poisoned");
        if matches!(map.get(&from_key), Some(OverlayEntry::Deleted)) {
            return Err("rename: source is a tombstone");
        }
        rename_subtree_locked(&mut map, &mut opaque, &mut ids, &from_key, &to_key)?;
        Ok(())
    }

    /// Remove every overlay entry at `path` or beneath it. Used when a
    /// file rename replaces an existing directory at the destination:
    /// the destination's old overlay descendants must not survive the
    /// replacement.
    pub fn discard_subtree(&self, path: &str) {
        let key = normalize_path(path);
        let mut map = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        let prefix = child_prefix(&key);
        map.retain(|k, _| k != &key && !k.starts_with(&prefix));
        opaque.retain(|o| o != &key && !o.starts_with(&prefix));
        self.path_ids
            .write()
            .expect("overlay lock poisoned")
            .remove_prefix(&key);
    }

    /// Return every overlay entry whose parent directory is `dir`.
    /// Used by `read_directory` to merge overlay-only Creates into the
    /// underlay listing AND to identify Deleted children to filter out.
    /// Returns the entries with their LEAF names (not full paths) so the
    /// caller can drop them straight into the WinFsp `DirInfo` buffer.
    pub fn iter_dir(&self, dir: &str) -> Vec<(String, OverlayEntry)> {
        let dir_key = normalize_path(dir);
        let map = self.entries.read().expect("overlay lock poisoned");
        let opaque = self.opaque_dirs.read().expect("overlay lock poisoned");
        if matches!(map.get(&dir_key), Some(OverlayEntry::Deleted))
            || has_non_dir_ancestor(&map, &dir_key)
        {
            return Vec::new();
        }
        let dir_visible = matches!(map.get(&dir_key), Some(entry) if !entry.is_deleted());
        if !dir_visible && has_opaque_ancestor(&opaque, &dir_key) {
            return Vec::new();
        }
        let prefix = child_prefix(&dir_key);
        let mut out = Vec::new();
        for (k, v) in map.iter() {
            if !k.starts_with(&prefix) {
                continue;
            }
            let leaf = &k[prefix.len()..];
            if leaf.is_empty() || leaf.contains('/') {
                // Either the dir itself, or a deeper grandchild — skip.
                continue;
            }
            // A tombstoned or file ancestor (including `dir` itself)
            // hides the entry; a tombstone directly on `k` is
            // returned so the caller can drop an underlay name.
            if has_non_dir_ancestor(&map, k) {
                continue;
            }
            out.push((leaf.to_string(), v.clone()));
        }
        out
    }

    /// Drop every overlay entry. Used by the `Discard` dismount policy
    /// and by tests that re-use a single Overlay across scenarios.
    pub fn clear(&self) {
        let mut entries = self.entries.write().expect("overlay lock poisoned");
        let mut opaque = self.opaque_dirs.write().expect("overlay lock poisoned");
        entries.clear();
        opaque.clear();
        self.path_ids
            .write()
            .expect("overlay lock poisoned")
            .by_path
            .clear();
    }

    /// Take a snapshot of every overlay entry as `(path, entry)` pairs,
    /// sorted by path. Used by the dismount-sidecar policy to serialise
    /// overlay state and by the rebuild path to walk the merged tree.
    /// A directory that hides the underlay's files is marked `opaque`.
    pub fn snapshot(&self) -> Vec<(String, OverlayEntry)> {
        let map = self.entries.read().expect("overlay lock poisoned");
        let hidden = self.opaque_dirs.read().expect("overlay lock poisoned");
        map.iter()
            .map(|(path, entry)| {
                let mut entry = entry.clone();
                if let OverlayEntry::CreatedDir { opaque, .. } = &mut entry {
                    *opaque = hidden.contains(path);
                }
                (path.clone(), entry)
            })
            .collect()
    }
}

/// The prefix under which `key`'s direct children live.
fn child_prefix(key: &str) -> String {
    if key == "/" {
        String::from("/")
    } else {
        format!("{key}/")
    }
}

/// True if any proper ancestor of `key` is staged as something that has
/// nothing beneath it: a `Deleted` tombstone or a file.
fn has_non_dir_ancestor(map: &BTreeMap<String, OverlayEntry>, key: &str) -> bool {
    let mut start = 1;
    while let Some(pos) = key[start..].find('/') {
        let end = start + pos;
        if matches!(map.get(&key[..end]), Some(entry) if !entry.is_dir()) {
            return true;
        }
        start = end + 1;
    }
    false
}

/// True if any proper ancestor of `key` is an opaque recreated directory.
fn has_opaque_ancestor(opaque: &BTreeSet<String>, key: &str) -> bool {
    let mut start = 1;
    while let Some(pos) = key[start..].find('/') {
        let end = start + pos;
        if opaque.contains(&key[..end]) {
            return true;
        }
        start = end + 1;
    }
    false
}

/// Proper ancestors of `key`, outermost first.
fn proper_ancestors(key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 1;
    while let Some(pos) = key[start..].find('/') {
        let end = start + pos;
        out.push(key[..end].to_string());
        start = end + 1;
    }
    out
}

/// When `key` is created or moved below a deleted or opaque ancestor, recreate
/// the hidden ancestors as opaque overlay directories so the new path is
/// reachable while the old underlay subtree stays hidden.
fn lift_recreated_ancestors(
    map: &mut BTreeMap<String, OverlayEntry>,
    opaque: &mut BTreeSet<String>,
    ids: &mut PathIds,
    key: &str,
) {
    let ancestors = proper_ancestors(key);
    let from = ancestors.iter().position(|ancestor| {
        matches!(map.get(ancestor), Some(OverlayEntry::Deleted)) || opaque.contains(ancestor)
    });
    let Some(from) = from else {
        return;
    };
    for ancestor in &ancestors[from..] {
        let prefix = child_prefix(ancestor);
        if matches!(map.get(ancestor), Some(OverlayEntry::Deleted)) {
            map.retain(|k, _| k != ancestor && !k.starts_with(&prefix));
            opaque.retain(|o| o != ancestor && !o.starts_with(&prefix));
            map.insert(
                ancestor.clone(),
                OverlayEntry::CreatedDir {
                    mode: 0o040755,
                    mtime: now_seconds(),
                    mtime_nsec: 0,
                    origin: None,
                    opaque: false,
                },
            );
            ids.remove_prefix(ancestor);
            ids.ensure(ancestor);
        } else if map.get(ancestor).is_none() {
            map.insert(
                ancestor.clone(),
                OverlayEntry::CreatedDir {
                    mode: 0o040755,
                    mtime: now_seconds(),
                    mtime_nsec: 0,
                    origin: None,
                    opaque: false,
                },
            );
            ids.remove_prefix(ancestor);
            ids.ensure(ancestor);
        }
        opaque.insert(ancestor.clone());
    }
}

/// Move every overlay entry at `from` or beneath it to `to` and leave
/// tombstones on the old paths. Caller holds the write lock.
fn rename_subtree_locked(
    map: &mut BTreeMap<String, OverlayEntry>,
    opaque: &mut BTreeSet<String>,
    ids: &mut PathIds,
    from: &str,
    to: &str,
) -> Result<(), &'static str> {
    if from == "/" || to == "/" {
        return Err("rename: cannot rename the root directory");
    }
    let from_prefix = child_prefix(from);
    let to_prefix = child_prefix(to);
    if to.starts_with(&from_prefix) || from.starts_with(&to_prefix) {
        return Err("rename: source and destination overlap");
    }

    // A deleted parent of the destination is recreated, as it is for a
    // creation there: its tombstone would hide everything moved below it.
    lift_recreated_ancestors(map, opaque, ids, to);

    // Both prefixes change identity here: the destination's old objects are
    // replaced, and the moved objects are re-identified at their new paths.
    ids.remove_prefix(to);
    ids.remove_prefix(from);

    // Replace anything already staged at the destination.
    let was_deleted = matches!(map.get(to), Some(OverlayEntry::Deleted));
    map.retain(|k, _| k != to && !k.starts_with(&to_prefix));
    opaque.retain(|o| o != to && !o.starts_with(&to_prefix));
    if was_deleted {
        // The marker dropped here also hid what the underlay has beneath it.
        opaque.insert(to.to_string());
    }

    let moved_opaque: Vec<String> = opaque
        .iter()
        .filter(|o| *o == from || o.starts_with(&from_prefix))
        .cloned()
        .collect();
    for old_key in moved_opaque {
        opaque.remove(&old_key);
        let new_key = if old_key == from {
            to.to_string()
        } else {
            format!("{to}/{}", &old_key[from_prefix.len()..])
        };
        opaque.insert(new_key);
    }

    let moved: Vec<(String, OverlayEntry)> = map
        .iter()
        .filter(|(k, _)| *k == from || k.starts_with(&from_prefix))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (old_key, entry) in moved {
        let new_key = if old_key == from {
            to.to_string()
        } else {
            format!("{to}/{}", &old_key[from_prefix.len()..])
        };
        // The underlay file at the new path, if there is one, is not the
        // file this entry modified. That one is at the old path.
        let entry = match entry {
            OverlayEntry::Modified {
                content,
                mode,
                mtime,
            } => OverlayEntry::Created {
                content,
                mode,
                mtime,
                mtime_nsec: 0,
                origin: Some(old_key.clone()),
            },
            other => other,
        };
        map.insert(new_key, entry);
        map.insert(old_key, OverlayEntry::Deleted);
    }
    // Even an underlay-only directory gets a root tombstone so the old
    // path stops falling through to the underlay.
    map.insert(from.to_string(), OverlayEntry::Deleted);
    Ok(())
}

/// Normalise a path key: ensure leading `/`, no trailing `/`, all `.`
/// segments dropped, all `..` segments resolved against the preceding
/// segment. Backslashes are translated to forward slashes so WinFsp's
/// `\foo\bar` paths land on the same key as the unix-style `/foo/bar`.
///
/// `..` that would escape the root (e.g. `/a/../../b`) is clamped — the
/// extra `..` is silently dropped, mirroring Windows' typical
/// "reach above the volume root" behaviour. We never want a key with a
/// leading `..` slipping into the overlay map.
pub fn normalize_path(input: &str) -> String {
    let unified = input.replace('\\', "/");
    let mut stack: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            stack.pop();
            continue;
        }
        stack.push(segment);
    }
    if stack.is_empty() {
        return String::from("/");
    }
    let mut out = String::with_capacity(unified.len());
    for s in stack {
        out.push('/');
        out.push_str(s);
    }
    out
}

/// Truncate or zero-extend a file's `content` to `size`, which the caller
/// of the volume chose.
///
/// `Vec::resize` panics or aborts on a size it cannot provide, and the
/// staged changes go with the process (#111). Here that is an error, and
/// `content` is as it was.
///
/// # Errors
///
/// When no buffer can be `size` bytes, or the allocator refuses one.
pub fn resize_content(content: &mut Vec<u8>, size: u64) -> Result<(), &'static str> {
    const NO_ROOM: &str = "no room in memory for a file of this size";
    let size = usize::try_from(size).map_err(|_| NO_ROOM)?;
    content
        .try_reserve_exact(size.saturating_sub(content.len()))
        .map_err(|_| NO_ROOM)?;
    content.resize(size, 0);
    Ok(())
}

/// Current wall-clock time as unix-epoch seconds. Falls back to 0 if
/// the system clock is set before 1970 — exotic but possible on a
/// freshly-flashed embedded device.
fn now_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    //! Unit tests for the overlay's path-keyed state machine. The
    //! underlay is faked via direct `OverlayLookup` assertions — these
    //! tests don't touch `fs_erofs::Filesystem` at all. End-to-end
    //! merging with a real EROFS underlay lives in
    //! `tests/overlay_integration.rs`.
    use super::*;

    #[test]
    fn created_file_lookup_returns_content() {
        let ov = Overlay::new();
        ov.create_file("/hello.txt", b"hi\n".to_vec(), 0o100644);
        match ov.lookup("/hello.txt") {
            OverlayLookup::Hit(OverlayEntry::Created { content, mode, .. }) => {
                assert_eq!(content, b"hi\n".to_vec());
                assert_eq!(mode, 0o100644);
            }
            other => panic!("expected Hit(Created), got {other:?}"),
        }
    }

    #[test]
    fn modified_file_overrides_underlay() {
        // We model the underlay as an external decision — for this test
        // we just need to confirm: once an overlay Modified entry is in
        // place, lookup returns it and a hypothetical underlay-fallback
        // would never run.
        let ov = Overlay::new();
        // Simulate "underlay had /a; user wrote new content".
        ov.write_file("/a", b"new".to_vec(), 0o100644);
        match ov.lookup("/a") {
            OverlayLookup::Hit(OverlayEntry::Modified { content, .. }) => {
                assert_eq!(content, b"new".to_vec());
            }
            other => panic!("expected Hit(Modified), got {other:?}"),
        }
    }

    #[test]
    fn deleted_path_hides_underlay() {
        let ov = Overlay::new();
        ov.delete("/gone");
        assert!(matches!(ov.lookup("/gone"), OverlayLookup::Deleted));
    }

    #[test]
    fn iter_dir_merges_overlay_and_underlay() {
        // The merging itself happens in mount.rs; here we assert the
        // overlay reports the right set of children for a given dir.
        let ov = Overlay::new();
        ov.create_file("/dir/new.txt", b"x".to_vec(), 0o100644);
        ov.create_dir("/dir/sub", 0o040755);
        ov.create_file("/dir/sub/inner.txt", b"y".to_vec(), 0o100644);
        let mut entries = ov.iter_dir("/dir");
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        // Should see direct children only — no recursion into sub.
        assert_eq!(names, vec!["new.txt", "sub"]);
    }

    #[test]
    fn iter_dir_hides_deleted() {
        let ov = Overlay::new();
        ov.delete("/dir/old.txt");
        let entries = ov.iter_dir("/dir");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].1.is_deleted());
        // The mount.rs caller is responsible for filtering tombstoned
        // names from underlay listings — here we just confirm the
        // overlay surfaces them so the caller has the data it needs.
    }

    #[test]
    fn rename_moves_overlay_state() {
        let ov = Overlay::new();
        ov.create_file("/from.txt", b"hello".to_vec(), 0o100644);
        ov.rename("/from.txt", "/to.txt").expect("rename");
        // Old path: tombstoned.
        assert!(matches!(ov.lookup("/from.txt"), OverlayLookup::Deleted));
        // New path: content carried over.
        match ov.lookup("/to.txt") {
            OverlayLookup::Hit(OverlayEntry::Created { content, .. }) => {
                assert_eq!(content, b"hello".to_vec());
            }
            other => panic!("expected Hit(Created) at /to.txt, got {other:?}"),
        }
    }

    #[test]
    fn rename_of_missing_source_errors() {
        let ov = Overlay::new();
        let err = ov.rename("/nope", "/other");
        assert!(err.is_err(), "rename on overlay-absent source must error");
    }

    #[test]
    fn rename_same_path_is_noop() {
        let ov = Overlay::new();
        ov.create_file("/a", b"x".to_vec(), 0o100644);
        ov.rename("/a", "/a").expect("self-rename");
        match ov.lookup("/a") {
            OverlayLookup::Hit(OverlayEntry::Created { .. }) => {}
            other => panic!("expected /a to still be Created, got {other:?}"),
        }
    }

    #[test]
    fn path_normalization_dot_dotdot_handled() {
        // Various WinFsp-callback-shape inputs that should all canonicalise
        // to `/foo/bar`.
        assert_eq!(normalize_path("/foo/bar"), "/foo/bar");
        assert_eq!(normalize_path("/foo//bar"), "/foo/bar");
        assert_eq!(normalize_path("/foo/./bar"), "/foo/bar");
        assert_eq!(normalize_path("/foo/baz/../bar"), "/foo/bar");
        assert_eq!(normalize_path("\\foo\\bar"), "/foo/bar");
        assert_eq!(normalize_path("foo/bar"), "/foo/bar");
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("/.."), "/");
        // Reaching above root is clamped, not propagated.
        assert_eq!(normalize_path("/../../etc"), "/etc");
    }

    #[test]
    fn nested_dir_create_then_lookup_subfile() {
        let ov = Overlay::new();
        ov.create_dir("/proj", 0o040755);
        ov.create_dir("/proj/src", 0o040755);
        ov.create_file("/proj/src/main.rs", b"fn main(){}".to_vec(), 0o100644);
        match ov.lookup("/proj/src/main.rs") {
            OverlayLookup::Hit(OverlayEntry::Created { content, .. }) => {
                assert_eq!(content, b"fn main(){}".to_vec());
            }
            other => panic!("unexpected lookup: {other:?}"),
        }
        // Both intermediate dirs report as overlay-Created dirs.
        assert!(matches!(
            ov.lookup("/proj"),
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. })
        ));
        assert!(matches!(
            ov.lookup("/proj/src"),
            OverlayLookup::Hit(OverlayEntry::CreatedDir { .. })
        ));
        // /proj/src.iter_dir lists the file we just created.
        let listed = ov.iter_dir("/proj/src");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "main.rs");
    }

    #[test]
    fn changes_count_tracks_writes_and_deletes() {
        let ov = Overlay::new();
        assert_eq!(ov.changes_count(), 0);
        ov.create_file("/a", b"x".to_vec(), 0o100644);
        assert_eq!(ov.changes_count(), 1);
        ov.delete("/a");
        // delete overwrites the same key — count stays at 1 (Deleted
        // tombstone replaced the Created entry).
        assert_eq!(ov.changes_count(), 1);
        ov.delete("/b");
        assert_eq!(ov.changes_count(), 2);
    }

    #[test]
    fn clear_resets_all_state() {
        let ov = Overlay::new();
        ov.create_file("/a", b"x".to_vec(), 0o100644);
        ov.delete("/b");
        ov.create_dir("/c", 0o040755);
        assert_eq!(ov.changes_count(), 3);
        ov.clear();
        assert_eq!(ov.changes_count(), 0);
        assert!(matches!(ov.lookup("/a"), OverlayLookup::Miss));
    }

    #[test]
    fn snapshot_returns_sorted_entries() {
        let ov = Overlay::new();
        ov.create_file("/b", b"2".to_vec(), 0o100644);
        ov.create_file("/a", b"1".to_vec(), 0o100644);
        ov.create_file("/c", b"3".to_vec(), 0o100644);
        let snap = ov.snapshot();
        let keys: Vec<&str> = snap.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["/a", "/b", "/c"]);
    }

    #[test]
    fn overlay_entry_helpers() {
        let c = OverlayEntry::Created {
            content: vec![1, 2, 3].into(),
            mode: 0o100644,
            mtime: 42,
            mtime_nsec: 0,
            origin: None,
        };
        assert_eq!(c.content(), Some(&[1u8, 2, 3][..]));
        assert_eq!(c.mode(), 0o100644);
        assert_eq!(c.mtime(), 42);
        assert!(!c.is_dir());
        assert!(!c.is_deleted());

        let d = OverlayEntry::CreatedDir {
            mode: 0o040755,
            mtime: 7,
            mtime_nsec: 0,
            origin: None,
            opaque: false,
        };
        assert!(d.is_dir());
        assert_eq!(d.content(), None);

        let t = OverlayEntry::Deleted;
        assert!(t.is_deleted());
        assert_eq!(t.content(), None);
        assert_eq!(t.mode(), 0);
        assert_eq!(t.mtime(), 0);
    }
}
