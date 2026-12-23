//! The allocation size of a file is its size rounded up to 4 KiB.
//!
//! The size comes from the image: an extended inode carries 64 bits of it, so
//! a corrupt one can hold a size with no multiple of 4 KiB above it (#80). A
//! file never has less allocated than it holds, so such a size reports
//! `u64::MAX`. Arithmetic that overflows panics in a debug build and reports 0
//! in a release build, and these fail in both.

use erofs_win_driver::mount::allocation_size_for;

/// The largest multiple of 4 KiB that fits in 64 bits.
const LAST_MULTIPLE: u64 = u64::MAX - 4095;

#[test]
fn a_size_is_rounded_up_to_4_kib() {
    for (size, want) in [
        (0, 0),
        (1, 4096),
        (4095, 4096),
        (4096, 4096),
        (4097, 8192),
        (LAST_MULTIPLE - 1, LAST_MULTIPLE),
        (LAST_MULTIPLE, LAST_MULTIPLE),
    ] {
        assert_eq!(allocation_size_for(size), want, "size {size}");
    }
}

#[test]
fn a_size_too_large_to_round_up_is_not_wrapped() {
    for size in [LAST_MULTIPLE + 1, u64::MAX - 1, u64::MAX] {
        assert_eq!(allocation_size_for(size), u64::MAX, "size {size}");
    }
}
