### Security

- **The WinFsp.Launcher `erofs-mount` class is limited to SYSTEM and
  Administrators.** The installer registered it with WinFsp's world DACL,
  letting any local user start, stop and list mounts the launcher spawns as
  SYSTEM; it now uses WinFsp's default `SY`/`BA` service-instance DACL.
- **WinFsp's DLL is loaded from its registered full path before WinFsp
  initializes.** `erofs mount` resolves `InstallDir` under
  `HKLM\SOFTWARE\WOW6432Node\WinFsp` (or the native view) and calls
  `LoadLibraryExW` on `<InstallDir>\bin\winfsp-<arch>.dll` with only the DLL
  directory and System32 in the search path, so WinFsp's own bare-name load
  resolves to that loaded module.
- **Mounted paths report a security descriptor that limits writes.**
  `get_security_by_name` now returns a self-relative DACL granting full
  control to SYSTEM and Administrators and read/execute to Everyone, instead
  of size 0 and Windows' default writable-by-all descriptor. The descriptor
  names Administrators as owner.
