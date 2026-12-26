### Fixed

- **A rename keeps the modification time.** Renaming or moving a file or
  directory, or a directory above it, set its modification time to the time of
  the rename, in the mount and in the `--scratch-rebuild` image. An unchanged
  one now keeps the time it has in the image, nanoseconds included, and a
  changed one keeps the time of the change. A `--scratch-sidecar` file records
  the nanoseconds of a renamed entry as `mtime_nsec` when they are not 0.
