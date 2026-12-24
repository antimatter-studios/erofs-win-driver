### Fixed

- The documented Windows build commands include the `service` and `overlay-sidecar` features, as a release does, so an installer built from them registers an `ErofsWatcher` service that mounts disks instead of one that exits at once.
- The error for `--scratch-sidecar` in a build without `overlay-sidecar` names the full build command, `cargo build --release --features mount,service,overlay-sidecar`.
