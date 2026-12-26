### Fixed

- **A rebuild streams staged files and needs no room for a copy of them.**
  `--scratch-rebuild` copied every staged file into memory before writing
  the image, and failed when the copy could not be allocated. Staged files
  are now streamed from the shared overlay content like files of the image
  (#117).
