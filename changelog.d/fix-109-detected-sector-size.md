### Fixed

- **A mount without `--part` finds the first EROFS partition on a disk with
  4096-byte sectors.** Each partition is looked for at its offset in the
  disk's logical sector size, instead of always in 512-byte sectors, which
  missed the partition or selected another one.
