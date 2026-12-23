### Fixed

- **A `--scratch-sidecar` file says that a recreated directory's old files are
  gone.** A directory that took a deleted one's place was written like any new
  directory, so a replay over the image brought the deleted files back. Its
  entry now has `"opaque": true`. Older sidecars still parse, and every other
  entry is written as before.
