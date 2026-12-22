### Fixed

- **A `--scratch-sidecar` or `--scratch-rebuild` that is the mounted image is
  refused.** The dismount wrote over the image. The path is now compared with
  the image by file identity before anything is mounted, so another spelling or
  a link to the image is refused too, and so is any raw device (#63).
