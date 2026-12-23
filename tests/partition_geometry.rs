//! An explicit `--part` whose GPT entry cannot be a byte range is an error.
//!
//! A GPT entry carries 64-bit LBAs, so a corrupt one can name a byte offset or
//! length past `u64::MAX` (#53). Each corrupt entry here is the real one plus
//! 2^55 sectors, which is 2^64 bytes: arithmetic that wraps lands exactly on
//! the real volume and opens it, so these fail in a release build as well as
//! in a debug build, where the multiplication panics.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::Mount;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE};

const SECTOR: usize = 512;
const FIRST_LBA: u64 = 64;
/// 2^55 sectors of 512 bytes are 2^64 bytes.
const WRAP: u64 = 1 << 55;

/// "Linux filesystem data" type GUID, as on disk.
const GUID_LINUX: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];

fn erofs() -> Vec<u8> {
    let root = Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: BTreeMap::new(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    let mut image = build_image(root, 12).expect("build the EROFS image");
    image.resize(image.len().next_multiple_of(SECTOR), 0);
    image
}

/// Open partition 1 of a GPT disk holding one EROFS volume at `FIRST_LBA`,
/// whose entry has `extra_start` and `extra_sectors` added to its geometry.
/// Returns the entry's first LBA and sector count with the outcome.
fn open_part_1(extra_start: u64, extra_sectors: u64) -> (u64, u64, Result<(), String>) {
    let volume = erofs();
    let start = FIRST_LBA + extra_start;
    let sectors = (volume.len() / SECTOR) as u64 + extra_sectors;

    let mut disk = vec![0u8; FIRST_LBA as usize * SECTOR];
    // The protective MBR, the GPT header at LBA 1, the entry array at LBA 2.
    disk[450] = 0xEE;
    disk[454..458].copy_from_slice(&1u32.to_le_bytes());
    disk[458..462].copy_from_slice(&u32::MAX.to_le_bytes());
    disk[510..512].copy_from_slice(&[0x55, 0xAA]);
    disk[512..520].copy_from_slice(b"EFI PART");
    disk[524..528].copy_from_slice(&92u32.to_le_bytes());
    disk[584..592].copy_from_slice(&2u64.to_le_bytes());
    disk[592..596].copy_from_slice(&128u32.to_le_bytes());
    disk[596..600].copy_from_slice(&128u32.to_le_bytes());
    disk[1024..1040].copy_from_slice(&GUID_LINUX);
    disk[1056..1064].copy_from_slice(&start.to_le_bytes());
    disk[1064..1072].copy_from_slice(&(start + sectors - 1).to_le_bytes());
    disk.extend_from_slice(&volume);

    let mut file = tempfile::NamedTempFile::new().expect("tempfile");
    file.write_all(&disk).expect("write the image");
    file.flush().expect("flush the image");
    let outcome = Mount::open(file.path(), Some(1))
        .map(|_| ())
        .map_err(|e| format!("{e:#}"));
    (start, sectors, outcome)
}

fn assert_names_the_geometry((start, sectors, outcome): (u64, u64, Result<(), String>)) {
    let err = outcome.expect_err("a partition past u64::MAX bytes was opened");
    for want in [
        "partition 1".to_string(),
        "geometry".to_string(),
        format!("LBA {start}"),
        format!("{sectors} sectors"),
    ] {
        assert!(err.contains(&want), "no {want:?} in the error: {err}");
    }
}

#[test]
fn the_uncorrupted_entry_opens() {
    let (_, _, outcome) = open_part_1(0, 0);
    outcome.expect("open partition 1");
}

#[test]
fn a_first_lba_past_u64_bytes_is_an_error_naming_the_geometry() {
    assert_names_the_geometry(open_part_1(WRAP, 0));
}

#[test]
fn a_sector_count_past_u64_bytes_is_an_error_naming_the_geometry() {
    assert_names_the_geometry(open_part_1(0, WRAP));
}
