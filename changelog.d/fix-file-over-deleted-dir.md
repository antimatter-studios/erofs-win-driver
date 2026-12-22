### Fixed

- **A file that takes a deleted directory's path hides the directory's
  files.** After a directory was deleted and a file was created at its path,
  or renamed to it, the deleted files could be read and written again.
