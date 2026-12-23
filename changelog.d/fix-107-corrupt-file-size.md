### Fixed

- **A corrupt file size no longer ends the process.** Reading, writing,
  resizing, renaming or rebuilding a file whose size the image does not back
  is an error, instead of a panic or a request for that much memory. In a
  mount the panic took the staged changes with it.
