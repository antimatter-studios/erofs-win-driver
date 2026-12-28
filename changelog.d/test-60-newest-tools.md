### Changed

- CI resolves the newest LLVM-MinGW and LLVM releases when a job runs, verifies the LLVM archive against its published SHA-256 and build attestation, and records both in the log and run summary.
- The installer fetches the newest WinFsp MSI at release time, checks it against the published SHA-256 and its Authenticode signature, and keeps the verified download for release-host outages.
