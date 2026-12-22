//! `erofs mount <image>` without `--part` mounts the first EROFS partition.
//!
//! The Explorer verb runs `Mount-Erofs.ps1 "%1"`, which passes no `--part`.
//! A whole-disk image was then read as one bare EROFS volume, so the mount
//! failed on the partition table (#36). These tests open images through
//! `Mount::open`, the call the CLI makes, and run the `erofs` binary itself
//! for what it reports. None of them needs WinFsp.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::Mount;
use fs_erofs::mkfs::{build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE};

const SECTOR: usize = 512;
const FIRST_LBA: usize = 64;

/// "Linux filesystem data" and "EFI system" type GUIDs, as on disk.
const GUID_LINUX: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];
const GUID_EFI: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

/// A bare EROFS image holding `/which.txt` with `which` as its contents, so
/// a test can tell which volume was opened.
fn erofs(which: &str) -> Vec<u8> {
    let file = Node::File {
        mode: DEFAULT_FILE_MODE,
        data: which.as_bytes().to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    };
    build_image(
        Node::Dir {
            mode: DEFAULT_DIR_MODE,
            entries: BTreeMap::from([("which.txt".to_string(), file)]),
            meta: NodeMeta::default(),
            xattrs: Vec::new(),
        },
        12,
    )
    .expect("build the EROFS image")
}

/// A partition's worth of bytes that are not an EROFS filesystem.
fn not_erofs() -> Vec<u8> {
    vec![0x5A; 16 * SECTOR]
}

/// Lay `parts` out one after the other from `FIRST_LBA`; returns the disk,
/// its table still empty, and each partition's (first LBA, sector count).
fn lay_out(parts: &[Vec<u8>]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut disk = vec![0u8; FIRST_LBA * SECTOR];
    let mut extents = Vec::new();
    for part in parts {
        let sectors = part.len().div_ceil(SECTOR);
        extents.push((disk.len() / SECTOR, sectors));
        disk.extend_from_slice(part);
        disk.resize(disk.len().next_multiple_of(SECTOR), 0);
    }
    disk[510] = 0x55;
    disk[511] = 0xAA;
    (disk, extents)
}

fn mbr_slot(disk: &mut [u8], slot: usize, kind: u8, lba: usize, sectors: usize) {
    let at = 446 + slot * 16;
    disk[at + 4] = kind;
    disk[at + 8..at + 12].copy_from_slice(&(lba as u32).to_le_bytes());
    disk[at + 12..at + 16].copy_from_slice(&(sectors as u32).to_le_bytes());
}

fn mbr_disk(parts: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let bodies: Vec<_> = parts.iter().map(|(_, body)| body.clone()).collect();
    let (mut disk, extents) = lay_out(&bodies);
    for (slot, ((kind, _), (lba, sectors))) in parts.iter().zip(extents).enumerate() {
        mbr_slot(&mut disk, slot, *kind, lba, sectors);
    }
    disk
}

fn gpt_disk(parts: &[([u8; 16], Vec<u8>)]) -> Vec<u8> {
    let bodies: Vec<_> = parts.iter().map(|(_, body)| body.clone()).collect();
    let (mut disk, extents) = lay_out(&bodies);
    let last = disk.len() / SECTOR - 1;
    mbr_slot(&mut disk, 0, 0xEE, 1, last);
    // The header at LBA 1, the entry array at LBA 2.
    disk[512..520].copy_from_slice(b"EFI PART");
    disk[524..528].copy_from_slice(&92u32.to_le_bytes());
    disk[584..592].copy_from_slice(&2u64.to_le_bytes());
    disk[592..596].copy_from_slice(&128u32.to_le_bytes());
    disk[596..600].copy_from_slice(&128u32.to_le_bytes());
    for (i, ((guid, _), (lba, sectors))) in parts.iter().zip(extents).enumerate() {
        let at = 2 * SECTOR + i * 128;
        disk[at..at + 16].copy_from_slice(guid);
        disk[at + 32..at + 40].copy_from_slice(&(lba as u64).to_le_bytes());
        disk[at + 40..at + 48].copy_from_slice(&((lba + sectors - 1) as u64).to_le_bytes());
    }
    disk
}

/// Partition 1 is not EROFS; partitions 2 and 3 are.
fn gpt_with_erofs_second_and_third() -> Vec<u8> {
    gpt_disk(&[
        (GUID_EFI, not_erofs()),
        (GUID_LINUX, erofs("second")),
        (GUID_LINUX, erofs("third")),
    ])
}

fn on_disk(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("tempfile");
    file.write_all(bytes).expect("write the image");
    file.flush().expect("flush the image");
    file
}

/// Which volume `Mount::open` opens, or its whole error chain.
fn opened(image: &[u8], part: Option<usize>) -> Result<String, String> {
    let file = on_disk(image);
    let mount = Mount::open(file.path(), part).map_err(|e| format!("{e:#}"))?;
    let which = mount.read_path("/which.txt").expect("read /which.txt");
    Ok(String::from_utf8(which).expect("utf-8"))
}

#[test]
fn gpt_image_opens_the_first_erofs_partition() {
    assert_eq!(
        opened(&gpt_with_erofs_second_and_third(), None).as_deref(),
        Ok("second")
    );
}

#[test]
fn mbr_image_opens_the_first_erofs_partition() {
    let disk = mbr_disk(&[
        (0x0C, not_erofs()),
        (0x83, erofs("second")),
        (0x83, erofs("third")),
    ]);
    assert_eq!(opened(&disk, None).as_deref(), Ok("second"));
}

#[test]
fn bare_image_opens_directly() {
    assert_eq!(opened(&erofs("bare"), None).as_deref(), Ok("bare"));
}

/// EROFS leaves the first 1024 bytes to a boot sector, so a bare volume can
/// carry something that reads as a partition table. It is still the volume.
#[test]
fn bare_image_with_a_boot_sector_opens_directly() {
    let mut image = erofs("bare");
    let sectors = image.len() / SECTOR;
    mbr_slot(&mut image, 0, 0x83, FIRST_LBA, sectors);
    image[510] = 0x55;
    image[511] = 0xAA;
    assert_eq!(opened(&image, None).as_deref(), Ok("bare"));
}

#[test]
fn explicit_partition_is_the_one_opened() {
    let disk = gpt_with_erofs_second_and_third();
    assert_eq!(opened(&disk, Some(2)).as_deref(), Ok("second"));
    assert_eq!(opened(&disk, Some(3)).as_deref(), Ok("third"));
    // Partition 1 is not EROFS: naming it is an error, never a search.
    let err = opened(&disk, Some(1)).expect_err("partition 1 is not EROFS");
    assert!(err.contains("partition 1"), "{err}");
}

#[test]
fn image_without_an_erofs_partition_names_the_partitions_found() {
    let disk = gpt_disk(&[(GUID_EFI, not_erofs()), (GUID_LINUX, not_erofs())]);
    let err = opened(&disk, None).expect_err("no partition is EROFS");
    assert!(err.contains("no EROFS partition"), "{err}");
    assert!(err.contains("1: ") && err.contains("GPT:efi"), "{err}");
    assert!(err.contains("2: ") && err.contains("GPT:linux"), "{err}");
}

/// The command the verb ends up running says which partition it chose. With
/// WinFsp linked in it would mount and block, so it runs in the builds where
/// `mount` stops after opening the image. What status such a build exits with
/// is not this test's subject (#51): that the image was opened shows in the
/// command getting as far as the missing WinFsp mount.
#[cfg(not(all(windows, feature = "mount")))]
#[test]
fn mount_command_reports_the_partition_it_selected() {
    let file = on_disk(&gpt_with_erofs_second_and_third());
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_erofs"))
        .arg("mount")
        .arg(file.path())
        .args(["--drive", "X:"])
        .output()
        .expect("run erofs mount");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let selected = format!(
        "erofs: mounting partition 2 of {} (EROFS partitions: 2, 3; choose one with --part N)",
        file.path().display()
    );
    assert!(
        stdout.lines().any(|line| line == selected),
        "{stdout}{stderr}"
    );
    assert!(stderr.contains("WinFsp mount"), "{stdout}{stderr}");
    assert!(!stderr.contains("opening EROFS on"), "{stdout}{stderr}");
}
