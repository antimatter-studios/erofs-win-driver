### Fixed

- EROFS symlinks are exposed through `get_reparse_point`, so Windows applications and Explorer can follow relative, absolute and chained symlinks on a mounted volume; broken targets and chains past `MAXSYMLINKS` return their NTSTATUS instead of succeeding.
