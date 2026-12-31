### Changed

- **The Windows driver builds against winfsp-fs-skeleton v0.3.1.** The
  skeleton pin moves from commit ff9e2f76 to the v0.3.1 tag, bringing the
  32-bit Windows watcher and service compile fix, md-array and LVM
  partition support, and the hardened installer templates. `Cargo.lock`
  records the skeleton's new dependency set.
