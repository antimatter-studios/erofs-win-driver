### Fixed

- **A `--scratch-sidecar` or `--scratch-rebuild` path that becomes a link to
  the image during the mount no longer costs the image.** The dismount wrote
  through the link. It now writes a new file and renames it into place, so a
  link is replaced, and a write that fails leaves an earlier output whole. The
  output's directory must allow new files (#68).
