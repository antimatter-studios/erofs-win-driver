### Fixed

- **A directory renamed over a deleted one no longer brings the deleted one's
  files back.** After a directory was deleted or moved away and another was
  renamed to its path in the same mount, files that only the old directory had
  could be opened and read there again.
