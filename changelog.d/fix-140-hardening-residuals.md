### Fixed

- **WinFsp security and reparse callbacks honor their contracts.** Both
  `get_security_by_name` and `get_security` report `STATUS_BUFFER_OVERFLOW`
  when the caller's descriptor buffer is too small, `get_security_by_name`
  invokes the supplied reparse-point resolver, and the volume declares
  `persistent_acls` and `reparse_points`.
- **PowerShell launchers do not trust PATH or user profiles.** The Explorer
  verb and Start Menu shortcut invoke Windows PowerShell by its installed
  full path with `-NoProfile`, and `Mount-Erofs.ps1` requires `erofs.exe`
  beside the script instead of falling back to PATH.
- **The launcher command line leaves device-path quoting to WinFsp.** The
  WinFsp.Launcher `erofs-mount` template is `mount %2 --drive %1 --part %3`.
