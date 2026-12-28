### Fixed

- **Scratch outputs on Windows keep the destination DACL.** Replacing an
  existing `--scratch-sidecar` or `--scratch-rebuild` output captures the
  destination security descriptor and creates the temporary file with that
  DACL and protected state before writing; a new output gets a protected
  owner-only DACL instead of inheriting the directory's permissions.
- **Corrupt image trees are bounded during rename and rebuild.** Directory
  walks track visited inodes and cap depth, entries and staged bytes, and
  whole-file reads are size-bounded, so a cyclic or deep tree or a large
  sparse inode returns a corrupt-image error instead of recursing forever or
  exhausting memory in the SYSTEM mount helper.
