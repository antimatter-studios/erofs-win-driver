### Fixed

- The released driver writes the `--scratch-sidecar` file. It was built without the feature, so the flag was accepted and the changes were lost at dismount.
