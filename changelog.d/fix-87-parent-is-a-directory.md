### Fixed

- **A file or directory is no longer renamed to a path below a file.** The
  rename reported success and removed the source, and the image
  `--scratch-rebuild` wrote had it in neither place. It is now refused and the
  source stays. Creating a file or directory below a file is refused too.
