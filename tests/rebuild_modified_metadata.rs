//! A rebuild keeps the ownership and xattrs of a file whose content was
//! modified, and gives a file created in the overlay the defaults (#55).
//!
//! Changing one byte of a file is not a request to give it to root or to
//! drop its ACL and security label. A created file is a new file, even at
//! a path where the image had another one: it takes nothing from that one.
//!
//! Every rebuilt image is read back twice: by this driver's own reader, and
//! by erofs-utils (`dump.erofs` and `fsck.erofs`), which share none of its
//! code. A host without erofs-utils fails these tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use erofs_win_driver::mount::{rebuild_image, Mount};
use erofs_win_driver::overlay::OverlayLookup;
use fs_erofs::mkfs::{build_image, encode_posix_acl, Node, NodeMeta, XattrSpec, DEFAULT_DIR_MODE};
use fs_erofs::xattr::ns;

const FILE_MODE: u16 = 0o100640;
/// Past 16 bits, so a compact inode cannot hold them.
const OWNER: (u32, u32) = (100_001, 100_002);
const OTHER_OWNER: (u32, u32) = (2001, 2002);
const DEFAULT_OWNER: (u32, u32) = (0, 0);
const OLD_MTIME: u64 = 1_700_000_002;

type Xattrs = BTreeMap<Vec<u8>, Vec<u8>>;

fn acl() -> Vec<u8> {
    encode_posix_acl(&[(0x01, 6, 0), (0x04, 4, 0), (0x20, 4, 0)])
}

fn owned_xattrs() -> Xattrs {
    BTreeMap::from([
        (b"user.note".to_vec(), b"kept".to_vec()),
        (
            b"security.selinux".to_vec(),
            b"system_u:object_r:vendor_file:s0".to_vec(),
        ),
        (b"system.posix_acl_access".to_vec(), acl()),
    ])
}

fn file(data: &[u8], (uid, gid): (u32, u32)) -> Node<'static> {
    Node::File {
        mode: FILE_MODE,
        data: data.to_vec(),
        meta: NodeMeta {
            uid,
            gid,
            mtime: OLD_MTIME,
            mtime_nsec: 234_567_891,
        },
        xattrs: vec![
            XattrSpec::new(ns::USER, b"note", b"kept"),
            XattrSpec::new(
                ns::SECURITY,
                b"selinux",
                b"system_u:object_r:vendor_file:s0",
            ),
            XattrSpec::new(ns::POSIX_ACL_ACCESS, b"", acl()),
        ],
    }
}

fn dir(entries: Vec<(&str, Node<'static>)>) -> Node<'static> {
    Node::Dir {
        mode: DEFAULT_DIR_MODE,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
        meta: NodeMeta::default(),
        xattrs: Vec::new(),
    }
}

/// `/owned.txt`, `/src/f` and `/dst/f`, every one with an owner and xattrs.
struct Volume {
    dir: tempfile::TempDir,
    mount: Mount,
}

impl Volume {
    fn new() -> Self {
        let root = dir(vec![
            ("owned.txt", file(b"before\n", OWNER)),
            ("src", dir(vec![("f", file(b"source\n", OWNER))])),
            ("dst", dir(vec![("f", file(b"other\n", OTHER_OWNER))])),
        ]);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        Self {
            dir: scratch,
            mount,
        }
    }

    fn rebuild(&self) -> Rebuilt {
        let image = self.dir.path().join("rebuilt.img");
        rebuild_image(&self.mount.fs, &self.mount.overlay, &image).expect("rebuild the image");
        let tree = self.dir.path().join("extracted");
        run(
            "fsck.erofs",
            &[&format!("--extract={}", tree.display())],
            &image,
        );
        Rebuilt {
            mount: Mount::open_direct(&image).expect("open the rebuilt image"),
            image,
            tree,
        }
    }

    fn overlay_mtime(&self, path: &str) -> u64 {
        match self.mount.overlay.lookup(path) {
            OverlayLookup::Hit(entry) => entry.mtime(),
            other => panic!("{path} is not in the overlay: {other:?}"),
        }
    }
}

struct Rebuilt {
    mount: Mount,
    image: PathBuf,
    /// The tree `fsck.erofs` extracted.
    tree: PathBuf,
}

impl Rebuilt {
    fn assert_file(
        &self,
        path: &str,
        content: &[u8],
        mtime: u64,
        owner: (u32, u32),
        xattrs: &Xattrs,
    ) {
        let fs = &self.mount.fs;
        let inode = fs.lookup_path(path).expect("find the rebuilt file");
        assert_eq!(
            self.mount.read_path(path).expect("read"),
            content,
            "{path}: content"
        );
        assert_eq!((inode.mtime, inode.mtime_nsec), (mtime, 0), "{path}: mtime");
        assert_eq!((inode.uid, inode.gid), owner, "{path}: uid and gid");
        let found: Xattrs = fs
            .xattrs(&inode)
            .expect("read xattrs")
            .into_iter()
            .collect();
        assert_eq!(&found, xattrs, "{path}: xattrs");

        let extracted = self.tree.join(path.trim_start_matches('/'));
        assert_eq!(
            fs::read(&extracted).expect("read"),
            content,
            "{path}: extracted content"
        );
        let modified = fs::metadata(&extracted)
            .and_then(|meta| meta.modified())
            .expect("the extracted mtime");
        assert_eq!(
            modified
                .duration_since(UNIX_EPOCH)
                .expect("after 1970")
                .as_secs(),
            mtime,
            "{path}: extracted mtime"
        );
        let dumped = Dumped::read(&self.image, path);
        assert_eq!(dumped.owner, owner, "{path}: uid and gid from dump.erofs");
        // dump.erofs prints the size of the xattrs and not their names. The
        // same xattrs on an inode of their own take the same space.
        let expected = if xattrs.is_empty() {
            0
        } else {
            owned_xattr_size()
        };
        assert_eq!(
            dumped.xattr_size, expected,
            "{path}: xattr size from dump.erofs"
        );
    }
}

struct Dumped {
    owner: (u32, u32),
    xattr_size: u32,
}

impl Dumped {
    fn read(image: &Path, path: &str) -> Self {
        // It exits 0 for a path it cannot find: the fields are the evidence.
        let text = run("dump.erofs", &[&format!("--path={path}")], image);
        let field = |name: &str| -> u32 {
            text.split_once(name)
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| panic!("dump.erofs printed no '{name}' for {path}: {text}"))
        };
        Self {
            owner: (field("Uid:"), field("Gid:")),
            xattr_size: field("Xattr size:"),
        }
    }
}

/// What dump.erofs prints for the xattrs of an untouched file.
fn owned_xattr_size() -> u32 {
    let volume = Volume::new();
    let size = Dumped::read(&volume.dir.path().join("underlay.img"), "/owned.txt").xattr_size;
    assert_ne!(size, 0, "dump.erofs sees the xattrs of the underlay file");
    size
}

/// Run an erofs-utils tool on `image` and return what it printed.
fn run(tool: &str, args: &[&str], image: &Path) -> String {
    let out = Command::new(tool)
        .args(args)
        .arg(image)
        .output()
        .unwrap_or_else(|e| panic!("run {tool} (install erofs-utils): {e}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "{tool} {args:?}: {}: {text}",
        out.status
    );
    text
}

#[test]
fn a_file_with_one_byte_changed_keeps_its_owner_and_xattrs() {
    let v = Volume::new();
    v.mount.write_path("/owned.txt", 0, b"B").expect("write");
    let mtime = v.overlay_mtime("/owned.txt");
    assert_ne!(mtime, OLD_MTIME);
    v.rebuild()
        .assert_file("/owned.txt", b"Before\n", mtime, OWNER, &owned_xattrs());
}

#[test]
fn a_truncated_file_keeps_its_owner_and_xattrs() {
    let v = Volume::new();
    v.mount.set_size_path("/owned.txt", 0).expect("truncate");
    let mtime = v.overlay_mtime("/owned.txt");
    v.rebuild()
        .assert_file("/owned.txt", b"", mtime, OWNER, &owned_xattrs());
}

#[test]
fn a_created_file_has_the_default_metadata() {
    let v = Volume::new();
    v.mount
        .overlay
        .create_file("/new.txt", Vec::new(), FILE_MODE);
    v.mount.write_path("/new.txt", 0, b"new\n").expect("write");
    let mtime = v.overlay_mtime("/new.txt");
    v.rebuild()
        .assert_file("/new.txt", b"new\n", mtime, DEFAULT_OWNER, &Xattrs::new());
}

#[test]
fn a_file_created_where_one_was_deleted_takes_nothing_from_it() {
    let v = Volume::new();
    let overlay = &v.mount.overlay;
    // Created and then written, as Windows does it.
    overlay.delete("/owned.txt");
    overlay.create_file("/owned.txt", Vec::new(), FILE_MODE);
    v.mount
        .write_path("/owned.txt", 0, b"new\n")
        .expect("write");
    // Written with no create first.
    overlay.delete("/src/f");
    overlay.write_file("/src/f", b"new\n".to_vec(), FILE_MODE);
    // Below a directory that was deleted.
    overlay.delete("/dst");
    overlay.write_file("/dst/f", b"new\n".to_vec(), FILE_MODE);

    let rebuilt = v.rebuild();
    for path in ["/owned.txt", "/src/f", "/dst/f"] {
        let mtime = v.overlay_mtime(path);
        rebuilt.assert_file(path, b"new\n", mtime, DEFAULT_OWNER, &Xattrs::new());
    }
}

#[test]
fn a_modified_file_moved_with_its_directory_does_not_take_another_files_owner() {
    let v = Volume::new();
    v.mount.write_path("/src/f", 0, b"S").expect("write");
    v.mount.overlay.delete("/dst");
    v.mount.rename_path("/src", "/dst", false).expect("rename");

    let rebuilt = v.rebuild();
    assert_eq!(
        rebuilt.mount.read_path("/dst/f").expect("read"),
        b"Source\n"
    );
    let owner = Dumped::read(&rebuilt.image, "/dst/f").owner;
    assert_ne!(
        owner, OTHER_OWNER,
        "/dst/f has the owner of the deleted /dst/f"
    );
}
