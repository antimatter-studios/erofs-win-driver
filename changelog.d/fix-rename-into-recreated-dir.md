### Fixed

- **A directory renamed into a recreated directory keeps its changed and new
  files.** Moving a directory below one that was deleted and created again in
  the same mount lost every file changed or created in it before the move, from
  the mount and from the `--scratch-rebuild` image, while the rename reported
  success.
