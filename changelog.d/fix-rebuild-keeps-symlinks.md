### Fixed

- `--scratch-rebuild` keeps the underlay's symlinks, with their targets and modes, instead of silently dropping them from the rebuilt image; a symlink whose target cannot be read or is not UTF-8 fails the rebuild naming its path.
