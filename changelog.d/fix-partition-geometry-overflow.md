### Fixed

- **A corrupt GPT entry no longer opens the wrong bytes.** `--part N` on a
  partition whose first LBA or sector count does not fit in 64 bits of bytes
  is refused with an error naming the geometry, instead of wrapping to
  another offset in the image.
