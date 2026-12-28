### Fixed

- **WinFsp security callbacks are honest about ACLs.** `get_security` is
  implemented and reports the same effective security descriptor as
  `get_security_by_name`, and `set_security` returns `STATUS_NOT_SUPPORTED`
  instead of reporting success while discarding the requested change.
- **Open handles follow their object through rename and recreation.**
  Handles carry a stable object identity and current path, so writes and
  resizes through a handle after a rename affect the renamed file, a handle
  whose object was deleted and its path recreated returns `STATUS_FILE_CLOSED`
  rather than touching the new file, delete-on-close targets the renamed
  object (including symlinks without touching their target), and a cleanup
  delete disposition is honoured.
