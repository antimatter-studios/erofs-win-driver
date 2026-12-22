### Fixed

- **A partitioned image mounts without `--part`.** `erofs mount <image>` and
  the Explorer "Mount as erofs" verb open the first EROFS partition and name
  it, instead of failing on the partition table; an image with no EROFS
  partition fails with the partitions it does hold.
