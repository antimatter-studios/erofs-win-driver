### Fixed

- **A `--scratch-*` output that replaces a private file is private while it is
  written.** Off Windows, the new contents were written at the default mode and
  given the earlier file's permissions only afterwards, so others could read
  them meanwhile (#91).
