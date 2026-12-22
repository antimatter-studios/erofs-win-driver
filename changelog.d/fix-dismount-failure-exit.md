### Fixed

- **A `--scratch-sidecar` or `--scratch-rebuild` that fails at dismount is an
  error.** The changes were lost with only a warning, and `erofs mount` exited
  0. A path that cannot be written is now refused before anything is mounted
  (#62).
