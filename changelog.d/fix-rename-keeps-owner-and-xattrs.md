### Fixed

- **`--scratch-rebuild` keeps the ownership and xattrs of a renamed file or
  directory.** Renaming or moving one, or a directory above it, reset its uid
  and gid to 0 and dropped its xattrs, ACLs and security labels included. A
  `--scratch-sidecar` file records the path a renamed entry had in the image
  as its `origin`; other entries are written as before.
