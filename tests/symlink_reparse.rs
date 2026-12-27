//! The WinFsp adapter reports EROFS symlinks as Windows reparse
//! points and can hand Windows the `REPARSE_DATA_BUFFER` for them.
//!
//! Until now `get_security_by_name` always returned `reparse: false`
//! and there was no `get_reparse_point` callback, so Explorer showed a
//! symlink as an unusable entry and no Windows application could
//! follow it. These tests exercise the cross-platform half the adapter
//! calls, against an image written by `fs_erofs::mkfs` containing
//! relative and absolute symlinks, a broken symlink and symlink chains
//! at the library's `MAXSYMLINKS` limit.
//!
//! The buffer is parsed here independently from the Microsoft
//! `REPARSE_DATA_BUFFER` layout (`winnt.h` / MS-FSCC): the test does
//! not reuse the writer's offsets, so a wrong offset cannot agree with
//! itself.

use std::collections::BTreeMap;
use std::io::Write;

use erofs_win_driver::mount::{ntstatus, reparse, Mount};
use fs_erofs::mkfs::{
    build_image, Node, NodeMeta, DEFAULT_DIR_MODE, DEFAULT_FILE_MODE, DEFAULT_SYMLINK_MODE,
};

const TARGET: &str = "hello from erofs\n";
const MAXSYMLINKS: usize = 40;

fn file(data: &[u8]) -> Node<'static> {
    Node::File {
        mode: DEFAULT_FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn symlink(target: &str) -> Node<'static> {
    Node::Symlink {
        mode: DEFAULT_SYMLINK_MODE,
        target: target.to_string(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

fn dir(entries: BTreeMap<String, Node>) -> Node {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries,
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

/// An image holding:
/// - `/target.txt`
/// - `/rel-link` -> `target.txt`
/// - `/sub/rel-deep` -> `../target.txt`
/// - `/abs-link` -> `/target.txt`
/// - `/broken` -> `missing.txt`
/// - `/not-a-link` is `/target.txt` itself
/// - `/chain-ok` is a chain of `MAXSYMLINKS` symlinks ending at
///   `target.txt`
/// - `/chain-loop` is a chain of `MAXSYMLINKS + 1` symlinks, one past
///   the limit
fn image() -> Vec<u8> {
    let mut root = BTreeMap::new();
    root.insert("target.txt".to_string(), file(TARGET.as_bytes()));
    root.insert("rel-link".to_string(), symlink("target.txt"));
    root.insert("abs-link".to_string(), symlink("/target.txt"));
    root.insert("broken".to_string(), symlink("missing.txt"));

    let mut sub = BTreeMap::new();
    sub.insert("rel-deep".to_string(), symlink("../target.txt"));
    root.insert("sub".to_string(), dir(sub));

    // A chain of MAXSYMLINKS links succeeds, one more fails: the
    // library's budget counts expansions, matching Linux's
    // MAXSYMLINKS.
    for i in 0..MAXSYMLINKS {
        let target = if i + 1 == MAXSYMLINKS {
            "target.txt".to_string()
        } else {
            format!("chain-ok-{}", i + 1)
        };
        root.insert(format!("chain-ok-{i}"), symlink(&target));
    }

    for i in 0..=MAXSYMLINKS {
        let target = if i == MAXSYMLINKS {
            "target.txt".to_string()
        } else {
            format!("chain-loop-{}", i + 1)
        };
        root.insert(format!("chain-loop-{i}"), symlink(&target));
    }

    build_image(dir(root), 12).expect("build the image")
}

fn mount() -> (tempfile::NamedTempFile, Mount) {
    let mut tf = tempfile::NamedTempFile::new().expect("tempfile");
    tf.write_all(&image()).expect("write");
    tf.flush().expect("flush");
    let m = Mount::open_direct(tf.path()).expect("open");
    (tf, m)
}

/// The `REPARSE_DATA_BUFFER` for a symbolic link, as read back from
/// the bytes, not through the writer's own helpers.
struct SymlinkReparse {
    tag: u32,
    reserved: u16,
    substitute_off: u16,
    substitute_len: u16,
    print_off: u16,
    print_len: u16,
    flags: u32,
    substitute: String,
    print: String,
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn utf16_at(b: &[u8], off: usize, len: usize) -> String {
    assert_eq!(len % 2, 0, "UTF-16 byte length {len} is odd");
    let units: Vec<u16> = b[off..off + len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    assert_eq!(
        units.last().copied(),
        Some(0),
        "reparse name is not NUL-terminated: {units:?}"
    );
    String::from_utf16(&units[..units.len() - 1]).expect("UTF-16 name")
}

fn parse_symlink(buf: &[u8], written: usize) -> SymlinkReparse {
    assert_eq!(written % 2, 0, "write length {written} is not even");
    assert!(written <= buf.len(), "wrote {written} into {}", buf.len());
    let b = &buf[..written];
    assert!(written >= 20, "reparse buffer is only {written} bytes");
    let tag = u32_at(b, 0);
    let data_len = u16_at(b, 4);
    let reserved = u16_at(b, 6);
    let substitute_off = u16_at(b, 8);
    let substitute_len = u16_at(b, 10);
    let print_off = u16_at(b, 12);
    let print_len = u16_at(b, 14);
    let flags = u32_at(b, 16);
    let path = 20;
    assert_eq!(
        data_len as usize,
        written - 8,
        "ReparseDataLength excludes the 8-byte header"
    );
    let path_len = data_len as usize - 12;
    assert_eq!(
        path + path_len,
        written,
        "path buffer must fill the rest of the reparse data"
    );
    let sub_start = path + substitute_off as usize;
    let print_start = path + print_off as usize;
    assert!(
        substitute_off as usize + substitute_len as usize <= path_len,
        "substitute name runs past the path buffer"
    );
    assert!(
        print_off as usize + print_len as usize <= path_len,
        "print name runs past the path buffer"
    );
    SymlinkReparse {
        tag,
        reserved,
        substitute_off,
        substitute_len,
        print_off,
        print_len,
        flags,
        substitute: utf16_at(b, sub_start, substitute_len as usize),
        print: utf16_at(b, print_start, print_len as usize),
    }
}

#[test]
fn a_relative_symlink_is_reported_as_a_relative_reparse_point() {
    let (_tf, m) = mount();
    assert!(
        m.security_by_name_path("/rel-link")
            .expect("security by name")
            .reparse,
        "get_security_by_name must report reparse: true for a symlink"
    );
    let mut buf = [0u8; 512];
    let written = m
        .reparse_point_path("/rel-link", &mut buf)
        .expect("reparse point") as usize;
    let r = parse_symlink(&buf, written);
    assert_eq!(r.tag, reparse::IO_REPARSE_TAG_SYMLINK);
    assert_eq!(r.tag, 0xA000_000C);
    assert_eq!(r.reserved, 0);
    assert_eq!(r.substitute_off, 0);
    assert_eq!(r.print_off, r.substitute_len);
    assert_eq!(
        r.flags,
        reparse::SYMLINK_FLAG_RELATIVE,
        "a relative EROFS target must set SYMLINK_FLAG_RELATIVE"
    );
    assert_eq!(r.substitute, "target.txt");
    assert_eq!(r.print, "target.txt");
    assert_eq!(r.substitute_len, 11 * 2);
    assert_eq!(r.print_len, 11 * 2);
}

#[test]
fn a_relative_symlink_with_slashes_becomes_backslashes() {
    let (_tf, m) = mount();
    let mut buf = [0u8; 512];
    let written = m
        .reparse_point_path("/sub/rel-deep", &mut buf)
        .expect("reparse point") as usize;
    let r = parse_symlink(&buf, written);
    assert_eq!(r.flags, reparse::SYMLINK_FLAG_RELATIVE);
    assert_eq!(r.substitute, r"..\target.txt");
    assert_eq!(r.print, r"..\target.txt");
}

#[test]
fn an_absolute_symlink_is_reported_with_the_nt_prefix() {
    let (_tf, m) = mount();
    let sec = m
        .security_by_name_path("/abs-link")
        .expect("security by name");
    assert!(sec.reparse, "symlink is a reparse point");
    let mut buf = [0u8; 512];
    let written = m
        .reparse_point_path("/abs-link", &mut buf)
        .expect("reparse point") as usize;
    let r = parse_symlink(&buf, written);
    assert_eq!(r.tag, reparse::IO_REPARSE_TAG_SYMLINK);
    assert_eq!(
        r.flags, 0,
        "an absolute target clears SYMLINK_FLAG_RELATIVE"
    );
    assert_eq!(r.substitute, r"\??\target.txt");
    assert_eq!(r.print, r"\target.txt");
}

#[test]
fn a_non_symlink_is_not_a_reparse_point() {
    let (_tf, m) = mount();
    let sec = m
        .security_by_name_path("/target.txt")
        .expect("security by name");
    assert!(!sec.reparse, "a regular file is not a reparse point");
    let mut buf = [0u8; 512];
    assert_eq!(
        m.reparse_point_path("/target.txt", &mut buf),
        Err(ntstatus::NOT_A_REPARSE_POINT)
    );
    assert_eq!(
        m.reparse_point_path("/missing", &mut buf),
        Err(ntstatus::OBJECT_NAME_NOT_FOUND)
    );
}

#[test]
fn a_small_buffer_returns_buffer_too_small_and_writes_nothing() {
    let (_tf, m) = mount();
    let mut buf = [0xAAu8; 16];
    assert_eq!(
        m.reparse_point_path("/rel-link", &mut buf),
        Err(ntstatus::BUFFER_TOO_SMALL)
    );
    assert!(
        buf.iter().all(|&b| b == 0xAA),
        "a refused buffer must not be partially written"
    );
}

#[test]
fn a_broken_symlink_still_has_a_reparse_buffer_but_does_not_resolve() {
    let (_tf, m) = mount();
    let mut buf = [0u8; 512];
    let written = m
        .reparse_point_path("/broken", &mut buf)
        .expect("the target string is still readable") as usize;
    let r = parse_symlink(&buf, written);
    assert_eq!(r.flags, reparse::SYMLINK_FLAG_RELATIVE);
    assert_eq!(r.substitute, "missing.txt");
    assert_eq!(
        m.follow_symlink_path("/broken").err(),
        Some(ntstatus::OBJECT_NAME_NOT_FOUND),
        "following a dangling symlink must not succeed"
    );
}

#[test]
fn symlink_chains_follow_up_to_maxsymlinks_and_no_further() {
    let (_tf, m) = mount();
    let target = m
        .follow_symlink_path("/chain-ok-0")
        .expect("a chain of MAXSYMLINKS links resolves");
    assert!(target.is_regular_file(), "the chain ends at target.txt");
    assert_eq!(target.size as usize, TARGET.len());

    assert_eq!(
        m.follow_symlink_path("/chain-loop-0").err(),
        Some(ntstatus::TOO_MANY_LINKS),
        "one symlink past MAXSYMLINKS must fail, not resolve"
    );
}
