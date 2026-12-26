### Fixed

- **A corrupt GPT no longer overflows the partition parser.** A partition
  table whose entry array lies past `u64::MAX` bytes is an error instead of
  a table read from elsewhere on the disk, and an entry spanning every LBA
  is not listed as a partition of 0 sectors.
- **`erofs service` fails in a Windows build without the `service` feature.** It
  printed a hint and exited 0 with nothing running.
