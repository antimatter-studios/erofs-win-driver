# Changelog

Notable changes to `erofs-win-driver`, newest first. Sections for releases before this
file existed were drawn from the commits between their tags; from here on each
release's section is written before it is tagged, and the GitHub release's
notes are that section (rust-fs-core's `release-notes`).

Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.1.1] — 2026-12-22

### Fixed

- **A mounted volume has its own serial number.** It is the first eight digits
  of the EROFS UUID, as `vol X:` prints it. 0.1.0 gave none, so Windows had
  nothing to tell two mounted volumes apart by. An image with no UUID shows
  0000-0000.
- `installer/README.md` uninstalls with this driver's `Setup.exe`, not a path
  that belongs to ext4-win-driver.

## [0.1.0] — 2026-12-22

### Added

- Erofs probe, mount, and overlay backend.
- WiX MSI bundle and Mount-Erofs helper.
- Integrate fs-test-harness v3.5.0.

### Changed

- **The winget manifest declares GPL-3.0-or-later**, the licence
  `Cargo.toml` and the README already state, instead of GPL-3.0 only.

- Initialize Cargo project.
- Overlay integration coverage.
- Winget package manifests.
- Release workflow.
- Project README.
- Vendor build deps under vendor/, add service feature and [[bin]] erofs.
- Silent-install verification + project hygiene parity with ext4-win-driver.
- Bump rust-fs-erofs to b2527f6 (fsck.erofs-clean mkfs).
- Siblings for the family, submodule for the fork, and CI to prove it ([#1](https://github.com/antimatter-studios/erofs-win-driver/pull/1)).
- Use the shared time and path conversions ([#2](https://github.com/antimatter-studios/erofs-win-driver/pull/2)).
- No submodules left; chore orchestrates every dependency ([#3](https://github.com/antimatter-studios/erofs-win-driver/pull/3)).
- Move to winfsp-rs 0.13.0, with the portability fix ([#4](https://github.com/antimatter-studios/erofs-win-driver/pull/4)).
- A release is tested installed before it is published, and winget follows ([#7](https://github.com/antimatter-studios/erofs-win-driver/pull/7)).
- The driver builds on rust-fs-erofs 0.4 and rust-fs-core 0.3 ([#8](https://github.com/antimatter-studios/erofs-win-driver/pull/8)).

### Fixed

- `--scratch-rebuild` fails naming the parent directory when an underlay directory entry name is not valid UTF-8, instead of silently dropping the entry and reporting success.

- Deleting a directory in the writable overlay hides its whole subtree, including underlay and overlay-created children, from lookups, reads, merged listings and `--scratch-rebuild`; recreating a deleted directory keeps the old underlay subtree hidden while new children stay visible.

- Renaming a directory in the writable overlay moves its whole subtree, including underlay and overlay-created children, tombstones the old paths, replaces an existing destination when `replace_if_exists` is set, and emits the moved subtree from `--scratch-rebuild`.

- `--scratch-rebuild` keeps the underlay's symlinks, with their targets and modes, instead of silently dropping them from the rebuilt image; a symlink whose target cannot be read or is not UTF-8 fails the rebuild naming its path.

- `--scratch-rebuild` preserves each underlay inode's mode, uid, gid, mtime, mtime_nsec and xattrs (inline, shared and custom-prefix/ACL), including directories, regular files and symlinks, and each overlay entry's stored mode and mtime, instead of emitting default metadata; metadata it cannot represent fails the rebuild naming the path.

- `--part N --scratch-rebuild OUT` on a partitioned image reopens the underlay at the mounted partition slice instead of byte zero of the whole image, so the rebuild writes `OUT` instead of printing `--scratch-rebuild reopen failed`.

- `--scratch-rebuild` keeps underlay character and block devices as device nodes with their original mode and rdev, and FIFOs and sockets as special nodes with their original mode, preserving each node's ownership, timestamps and xattrs; a special node whose metadata cannot be read or represented, or an inode of an unsupported type, fails the rebuild naming its path instead of omitting the entry.

- EROFS symlinks are exposed through `get_reparse_point`, so Windows applications and Explorer can follow relative, absolute and chained symlinks on a mounted volume; broken targets and chains past `MAXSYMLINKS` return their NTSTATUS instead of succeeding.

- **Explorer no longer lists a directory for ever.** winfsp-rs 0.13.2 stops
  `set_name` writing a NUL into directory entries, which kept WinFSP from
  finding where a listing had got to.

- **The WinFsp install fails its own step when nothing was installed.** `choco install winfsp` passes having installed nothing when the Chocolatey feed cannot serve the package, and the build then failed later in winfsp-sys; `scripts/install-winfsp.ps1` retries four times and fails unless WinFsp's headers are on disk (#16).
- **A directory the reader cannot list is an I/O error, never an empty folder.** A directory whose contents, or one of whose children, could not be read was shown to Windows as empty or short; the listing now fails with `STATUS_IO_DEVICE_ERROR`, or `STATUS_FILE_CORRUPT_ERROR` for corrupt metadata (including a bad directory block, which was reported as "not found").
- **A rebuild that cannot read the underlay fails.** `--scratch-rebuild` left out any subtree it could not read and reported success; it now fails and names the path.
- **A transient HTTP 5xx from the chore release download no longer fails a CI job.** Every chore download in the workflows retries up to five times on any error.
- Use winfsp_sys FILE_FLAGS_AND_ATTRIBUTES; patch system fsctl.h.
- Cover Hit(OverlayEntry::Deleted) match arm.
- Rename Ext4 -> Erofs throughout WiX sources.

