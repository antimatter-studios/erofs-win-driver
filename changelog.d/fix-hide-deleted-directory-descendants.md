### Fixed

- Deleting a directory in the writable overlay hides its whole subtree, including underlay and overlay-created children, from lookups, reads, merged listings and `--scratch-rebuild`; recreating a deleted directory keeps the old underlay subtree hidden while new children stay visible.
