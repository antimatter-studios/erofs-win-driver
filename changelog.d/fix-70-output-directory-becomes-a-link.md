### Fixed

- **A `--scratch-sidecar` or `--scratch-rebuild` output whose directory becomes
  a link to the image's directory during the mount no longer costs the image.**
  With the image's file name, the path then named the image itself, and the
  dismount replaced it. The dismount now compares the file it is about to
  replace with the image by identity, leaves the image alone, and reports that
  the changes were not saved (#70).
