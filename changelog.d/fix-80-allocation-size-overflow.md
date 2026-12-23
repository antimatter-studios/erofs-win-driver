### Fixed

- **A corrupt file size no longer overflows the allocation size.** A file
  whose size in the image is within 4 KiB of `u64::MAX` reports an allocation
  size of `u64::MAX`, instead of 0 in a release build or a panic in a debug
  build.
