### Fixed

- **Looking at a changed file no longer copies it.** Each open, stat, read,
  listing or rename of a file changed on the mount copied its whole content,
  and the process ended, with every unsaved change, when memory had no room
  for the copy. A write that needs a copy and cannot have one is now refused.
