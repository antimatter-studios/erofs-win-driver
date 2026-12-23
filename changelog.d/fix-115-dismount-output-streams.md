### Fixed

- **Saving at dismount no longer needs room in memory for the whole output.**
  `--scratch-sidecar` and `--scratch-rebuild` built it all first, and the
  process ended, with every unsaved change, when memory had no room for it.
  Both now write the file as they produce it (#115).

### Changed

- **Built on rust-fs-erofs 0.6 and rust-fs-core 0.4.** A rebuilt image has its
  file data before its metadata, and keeps the end of a small file, a directory
  or a symlink beside its inode, so it is often smaller.
