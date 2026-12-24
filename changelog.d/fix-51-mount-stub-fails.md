### Fixed

- **`mount` fails in a build that has no WinFsp mount.** Without the `mount`
  feature, or off Windows, it printed a message and exited 0 with nothing
  mounted. It now returns an error naming what the build lacks (#51).
