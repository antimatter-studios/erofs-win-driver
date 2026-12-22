### Fixed

- `--scratch-rebuild` keeps underlay character and block devices as device nodes with their original mode and rdev, and FIFOs and sockets as special nodes with their original mode, preserving each node's ownership, timestamps and xattrs; a special node whose metadata cannot be read or represented, or an inode of an unsupported type, fails the rebuild naming its path instead of omitting the entry.
