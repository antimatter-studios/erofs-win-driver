### Fixed

- **The winget default-locale manifest advertises only CLI subcommands that exist.** The description listed `stat`, `tree`, `parts` and `audit`; it now names `info`, `ls`, `cat`, `watch`, `service` and `mount`, and a test checks the manifest and README against `enum Cmd` and `erofs --help`.
