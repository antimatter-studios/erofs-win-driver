### Fixed

- `--scratch-rebuild` preserves each underlay inode's mode, uid, gid, mtime, mtime_nsec and xattrs (inline, shared and custom-prefix/ACL), including directories, regular files and symlinks, and each overlay entry's stored mode and mtime, instead of emitting default metadata; metadata it cannot represent fails the rebuild naming the path.
