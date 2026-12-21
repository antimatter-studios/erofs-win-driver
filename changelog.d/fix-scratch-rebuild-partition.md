### Fixed

- `--part N --scratch-rebuild OUT` on a partitioned image reopens the underlay at the mounted partition slice instead of byte zero of the whole image, so the rebuild writes `OUT` instead of printing `--scratch-rebuild reopen failed`.
