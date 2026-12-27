# Changelog

Notable changes to `erofs-win-driver`, newest first. Sections for releases before this
file existed were drawn from the commits between their tags; from here on each
release's section is written before it is tagged, and the GitHub release's
notes are that section (rust-fs-core's `release-notes`).

Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.1.2] — 2026-12-27

### Changed

- **Built on rust-fs-erofs 0.6 and rust-fs-core 0.4.** A rebuilt image has its
  file data before its metadata, and keeps the end of a small file, a directory
  or a symlink beside its inode, so it is often smaller.

### Fixed

- **A corrupt GPT no longer overflows the partition parser.** A partition
  table whose entry array lies past `u64::MAX` bytes is an error instead of
  a table read from elsewhere on the disk, and an entry spanning every LBA
  is not listed as a partition of 0 sectors.
- **`erofs service` fails in a Windows build without the `service` feature.** It
  printed a hint and exited 0 with nothing running.

- **A Ctrl-C sent as soon as the volume is ready no longer loses the
  changes.** The mount announced itself before it could handle a stop, so an
  early one ended the process and `--scratch-sidecar` or `--scratch-rebuild`
  wrote nothing. The handler is now installed before the volume is mounted,
  and a mount that cannot install it is an error (#100).

- **A new directory renamed below a deleted one keeps its files.** Moving a
  directory created in the mount below a directory deleted in the same mount
  lost its files, from the mount and from the `--scratch-rebuild` image, while
  the rename reported success. The deleted parent is now recreated, as it
  already was for a file moved there.

- **A corrupt file size no longer ends the process.** Reading, writing,
  resizing, renaming or rebuilding a file whose size the image does not back
  is an error, instead of a panic or a request for that much memory. In a
  mount the panic took the staged changes with it.

- **A mount without `--part` finds the first EROFS partition on a disk with
  4096-byte sectors.** Each partition is looked for at its offset in the
  disk's logical sector size, instead of always in 512-byte sectors, which
  missed the partition or selected another one.

- **A huge file size or write offset no longer ends the process.** Setting a
  size, or writing at an offset, that memory cannot hold is refused as a full
  disk and leaves the file as it was, instead of a panic that took the staged
  changes with it.

- **Looking at a changed file no longer copies it.** Each open, stat, read,
  listing or rename of a file changed on the mount copied its whole content,
  and the process ended, with every unsaved change, when memory had no room
  for the copy. A write that needs a copy and cannot have one is now refused.

- **Saving at dismount no longer needs room in memory for the whole output.**
  `--scratch-sidecar` and `--scratch-rebuild` built it all first, and the
  process ended, with every unsaved change, when memory had no room for it.
  Both now write the file as they produce it (#115).

- **A `--scratch-sidecar` file says that a recreated directory's old files are
  gone.** A directory that took a deleted one's place was written like any new
  directory, so a replay over the image brought the deleted files back. Its
  entry now has `"opaque": true`. Older sidecars still parse, and every other
  entry is written as before.

- **`mount` fails in a build that has no WinFsp mount.** Without the `mount`
  feature, or off Windows, it printed a message and exited 0 with nothing
  mounted. It now returns an error naming what the build lacks (#51).

- **A `--scratch-sidecar` or `--scratch-rebuild` path that becomes a link to
  the image during the mount no longer costs the image.** The dismount wrote
  through the link. It now writes a new file and renames it into place, so a
  link is replaced, and a write that fails leaves an earlier output whole. The
  output's directory must allow new files (#68).

- **A `--scratch-sidecar` or `--scratch-rebuild` output whose directory becomes
  a link to the image's directory during the mount no longer costs the image.**
  With the image's file name, the path then named the image itself, and the
  dismount replaced it. The dismount now compares the file it is about to
  replace with the image by identity, leaves the image alone, and reports that
  the changes were not saved (#70).

- **A corrupt file size no longer overflows the allocation size.** A file
  whose size in the image is within 4 KiB of `u64::MAX` reports an allocation
  size of `u64::MAX`, instead of 0 in a release build or a panic in a debug
  build.

- **`--part N` opens the right partition on a disk with 4096-byte sectors.**
  The partition's offset and length are counted in the disk's logical sector
  size, instead of always in 512-byte sectors, which opened an eighth of the
  right offset.

- **A directory renamed over an existing one keeps its changed and new files.**
  Files changed or created in the directory before the rename were lost where
  the replaced directory had the same names, from the mount and from the
  `--scratch-rebuild` image, while the rename reported success.

- **A file or directory is no longer renamed to a path below a file.** The
  rename reported success and removed the source, and the image
  `--scratch-rebuild` wrote had it in neither place. It is now refused and the
  source stays. Creating a file or directory below a file is refused too.

- **A `--scratch-*` output that replaces a private file is private while it is
  written.** Off Windows, the new contents were written at the default mode and
  given the earlier file's permissions only afterwards, so others could read
  them meanwhile (#91).

- **A file or directory is no longer renamed to a path whose parent never
  existed.** The rename reported success and removed the source, and the image
  `--scratch-rebuild` wrote had it in neither place. It is now refused and the
  source stays. Creating a file or directory there is refused too.

- **A `--scratch-sidecar` or `--scratch-rebuild` that fails at dismount is an
  error.** The changes were lost with only a warning, and `erofs mount` exited
  0. A path that cannot be written is now refused before anything is mounted
  (#62).

- The documented Windows build commands include the `service` and `overlay-sidecar` features, as a release does, so an installer built from them registers an `ErofsWatcher` service that mounts disks instead of one that exits at once.
- The error for `--scratch-sidecar` in a build without `overlay-sidecar` names the full build command, `cargo build --release --features mount,service,overlay-sidecar`.

- **A file that takes a deleted directory's path hides the directory's
  files.** After a directory was deleted and a file was created at its path,
  or renamed to it, the deleted files could be read and written again.

- **Overwriting a file keeps its mode.** Replacing the contents of an
  existing file on a writable mount reset its mode to 0644, so an executable
  stopped being one after a rebuild. The allocation size the caller asks for
  is now reported back instead of being dropped.

- **A corrupt GPT entry no longer opens the wrong bytes.** `--part N` on a
  partition whose first LBA or sector count does not fit in 64 bits of bytes
  is refused with an error naming the geometry, instead of wrapping to
  another offset in the image.

- **`--scratch-rebuild` keeps the ownership and xattrs of a modified file.**
  Changing a file's content reset its uid and gid to 0 and dropped its
  xattrs, ACLs and security labels included. A file created in the mount
  still gets the defaults, also where the image's own file was deleted.

- **A directory renamed into a recreated directory keeps its changed and new
  files.** Moving a directory below one that was deleted and created again in
  the same mount lost every file changed or created in it before the move, from
  the mount and from the `--scratch-rebuild` image, while the rename reported
  success.

- **A rename keeps the modification time.** Renaming or moving a file or
  directory, or a directory above it, set its modification time to the time of
  the rename, in the mount and in the `--scratch-rebuild` image. An unchanged
  one now keeps the time it has in the image, nanoseconds included, and a
  changed one keeps the time of the change. A `--scratch-sidecar` file records
  the nanoseconds of a renamed entry as `mtime_nsec` when they are not 0.

- **`--scratch-rebuild` keeps the ownership and xattrs of a renamed file or
  directory.** Renaming or moving one, or a directory above it, reset its uid
  and gid to 0 and dropped its xattrs, ACLs and security labels included. A
  `--scratch-sidecar` file records the path a renamed entry had in the image
  as its `origin`; other entries are written as before.

- **A directory renamed over a deleted one no longer brings the deleted one's
  files back.** After a directory was deleted or moved away and another was
  renamed to its path in the same mount, files that only the old directory had
  could be opened and read there again.

- **A `--scratch-sidecar` or `--scratch-rebuild` that is the mounted image is
  refused.** The dismount wrote over the image. The path is now compared with
  the image by file identity before anything is mounted, so another spelling or
  a link to the image is refused too, and so is any raw device (#63).

- **A partitioned image mounts without `--part`.** `erofs mount <image>` and
  the Explorer "Mount as erofs" verb open the first EROFS partition and name
  it, instead of failing on the partition table; an image with no EROFS
  partition fails with the partitions it does hold.

- **The winget default-locale manifest advertises only CLI subcommands that exist.** The description listed `stat`, `tree`, `parts` and `audit`; it now names `info`, `ls`, `cat`, `watch`, `service` and `mount`, and a test checks the manifest and README against `enum Cmd` and `erofs --help`.

- The released driver writes the `--scratch-sidecar` file. It was built without the feature, so the flag was accepted and the changes were lost at dismount.

### Security

- **The WinFsp.Launcher `erofs-mount` class is limited to SYSTEM and
  Administrators.** The installer registered it with WinFsp's world DACL,
  letting any local user start, stop and list mounts the launcher spawns as
  SYSTEM; it now uses WinFsp's default `SY`/`BA` service-instance DACL.
- **WinFsp's DLL is loaded from its registered full path before WinFsp
  initializes.** `erofs mount` resolves `InstallDir` under
  `HKLM\SOFTWARE\WOW6432Node\WinFsp` (or the native view) and calls
  `LoadLibraryExW` on `<InstallDir>\bin\winfsp-<arch>.dll` with only the DLL
  directory and System32 in the search path, so WinFsp's own bare-name load
  resolves to that loaded module.
- **Mounted paths report a security descriptor that limits writes.**
  `get_security_by_name` now returns a self-relative DACL granting full
  control to SYSTEM and Administrators and read/execute to Everyone, instead
  of size 0 and Windows' default writable-by-all descriptor. The descriptor
  names Administrators as owner.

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

