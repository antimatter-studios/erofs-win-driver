### Fixed

- **The launcher command line leaves template-argument quoting to WinFsp.**
  The WinFsp.Launcher `erofs-mount` template is now
  `mount %2 --drive %1 --part %3`; quoting `%2` in the template made WinFsp
  double-quote a spaced device path and split it into several arguments.
