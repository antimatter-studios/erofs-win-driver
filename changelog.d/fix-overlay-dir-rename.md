### Fixed

- Renaming a directory in the writable overlay moves its whole subtree, including underlay and overlay-created children, tombstones the old paths, replaces an existing destination when `replace_if_exists` is set, and emits the moved subtree from `--scratch-rebuild`.
