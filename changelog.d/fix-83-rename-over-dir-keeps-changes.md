### Fixed

- **A directory renamed over an existing one keeps its changed and new files.**
  Files changed or created in the directory before the rename were lost where
  the replaced directory had the same names, from the mount and from the
  `--scratch-rebuild` image, while the rename reported success.
