### Fixed

- **A new directory renamed below a deleted one keeps its files.** Moving a
  directory created in the mount below a directory deleted in the same mount
  lost its files, from the mount and from the `--scratch-rebuild` image, while
  the rename reported success. The deleted parent is now recreated, as it
  already was for a file moved there.
