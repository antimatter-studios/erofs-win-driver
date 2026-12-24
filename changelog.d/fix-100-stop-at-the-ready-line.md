### Fixed

- **A Ctrl-C sent as soon as the volume is ready no longer loses the
  changes.** The mount announced itself before it could handle a stop, so an
  early one ended the process and `--scratch-sidecar` or `--scratch-rebuild`
  wrote nothing. The handler is now installed before the volume is mounted,
  and a mount that cannot install it is an error (#100).
