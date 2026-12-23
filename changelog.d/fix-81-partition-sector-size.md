### Fixed

- **`--part N` opens the right partition on a disk with 4096-byte sectors.**
  The partition's offset and length are counted in the disk's logical sector
  size, instead of always in 512-byte sectors, which opened an eighth of the
  right offset.
