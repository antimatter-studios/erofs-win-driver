### Fixed

- **Overwriting a file keeps its mode.** Replacing the contents of an
  existing file on a writable mount reset its mode to 0644, so an executable
  stopped being one after a rebuild. The allocation size the caller asks for
  is now reported back instead of being dropped.
