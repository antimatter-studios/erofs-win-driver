### Fixed

- **`--scratch-rebuild` keeps the ownership and xattrs of a modified file.**
  Changing a file's content reset its uid and gid to 0 and dropped its
  xattrs, ACLs and security labels included. A file created in the mount
  still gets the defaults, also where the image's own file was deleted.
