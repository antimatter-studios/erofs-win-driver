### Fixed

- **A huge file size or write offset no longer ends the process.** Setting a
  size, or writing at an offset, that memory cannot hold is refused as a full
  disk and leaves the file as it was, instead of a panic that took the staged
  changes with it.
