//! A rebuild keeps the ownership and xattrs of a file or directory that was
//! renamed (#74).
//!
//! A new name is not a request to give a file to root or to drop its ACL and
//! security label. The metadata follows the file, not the path: a file moved
//! over another one takes nothing from it, and neither does a new file at a
//! path another one moved away from.
//!
//! Every rebuilt image is read back twice: by this driver's own reader, and
//! by erofs-utils (`dump.erofs` and `fsck.erofs`), which share none of its
//! code. A host without erofs-utils fails these tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use erofs_win_driver::mount::{rebuild_image, Mount};
use fs_erofs::mkfs::{build_image, encode_posix_acl, Node, NodeMeta, XattrSpec};
use fs_erofs::xattr::ns;

const FILE_MODE: u16 = 0o100640;
const DIR_MODE: u16 = 0o040750;

type Xattrs = BTreeMap<Vec<u8>, Vec<u8>>;

fn acl() -> Vec<u8> {
    encode_posix_acl(&[(0x01, 6, 0), (0x04, 4, 0), (0x20, 4, 0)])
}

/// Every node has its own uid, gid and note, so metadata taken from the wrong
/// one shows. The ids are past 16 bits, so a compact inode cannot hold them.
fn meta(id: u32) -> NodeMeta {
    NodeMeta {
        uid: 100_000 + id,
        gid: 200_000 + id,
        mtime: 1_700_000_002,
        mtime_nsec: 0,
    }
}

/// As long as `id`, so the size dump.erofs prints tells most nodes apart.
fn note(id: u32) -> Vec<u8> {
    vec![b'n'; 8 * id as usize]
}

fn xattrs(id: u32) -> Vec<XattrSpec> {
    vec![
        XattrSpec::new(ns::USER, b"note", note(id)),
        XattrSpec::new(ns::SECURITY, b"selinux", b"u:object_r:vendor_file:s0"),
        XattrSpec::new(ns::POSIX_ACL_ACCESS, b"", acl()),
    ]
}

fn xattrs_read(id: u32) -> Xattrs {
    BTreeMap::from([
        (b"user.note".to_vec(), note(id)),
        (
            b"security.selinux".to_vec(),
            b"u:object_r:vendor_file:s0".to_vec(),
        ),
        (b"system.posix_acl_access".to_vec(), acl()),
    ])
}

fn file(id: u32, data: &[u8]) -> Node<'static> {
    Node::File {
        mode: FILE_MODE,
        data: data.to_vec(),
        meta: meta(id),
        xattrs: xattrs(id),
    }
}

fn dir(id: u32, entries: Vec<(&str, Node<'static>)>) -> Node<'static> {
    Node::Dir {
        mode: DIR_MODE,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
        meta: meta(id),
        xattrs: xattrs(id),
    }
}

const OWNED: u32 = 1;
const OTHER: u32 = 2;
const SRC: u32 = 3;
const SRC_F: u32 = 4;
const SRC_G: u32 = 5;
const SRC_SUB: u32 = 6;
const SRC_SUB_H: u32 = 7;
const ROOT: u32 = 8;

struct Volume {
    dir: tempfile::TempDir,
    mount: Mount,
}

impl Volume {
    fn new() -> Self {
        let root = dir(
            ROOT,
            vec![
                ("owned.txt", file(OWNED, b"owned\n")),
                ("other.txt", file(OTHER, b"other\n")),
                (
                    "src",
                    dir(
                        SRC,
                        vec![
                            ("f", file(SRC_F, b"source f\n")),
                            ("g", file(SRC_G, b"source g\n")),
                            (
                                "sub",
                                dir(SRC_SUB, vec![("h", file(SRC_SUB_H, b"source h\n"))]),
                            ),
                        ],
                    ),
                ),
            ],
        );
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let image = scratch.path().join("underlay.img");
        fs::write(&image, build_image(root, 12).expect("build the image")).expect("write it");
        let mount = Mount::open_direct(&image).expect("open the image");
        Self {
            dir: scratch,
            mount,
        }
    }

    fn rename(&self, from: &str, to: &str) {
        self.mount.rename_path(from, to, false).expect("rename");
    }

    fn replace(&self, from: &str, to: &str) {
        self.mount.rename_path(from, to, true).expect("replace");
    }

    fn write(&self, path: &str, offset: u64, data: &[u8]) {
        self.mount.write_path(path, offset, data).expect("write");
    }

    fn create(&self, path: &str, data: &[u8]) {
        self.mount
            .overlay
            .create_file(path, data.to_vec(), FILE_MODE);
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
            underlay: self.dir.path().join("underlay.img"),
            image,
            tree,
        }
    }
}

struct Rebuilt {
    mount: Mount,
    underlay: PathBuf,
    image: PathBuf,
    /// The tree `fsck.erofs` extracted.
    tree: PathBuf,
}

impl Rebuilt {
    /// `path` holds `content` and the metadata of node `id`, which was at
    /// `origin` in the underlay image.
    fn assert_file(&self, path: &str, content: &[u8], id: u32, origin: &str) {
        self.assert_content(path, content);
        self.assert_metadata(path, id, origin);
    }

    fn assert_content(&self, path: &str, content: &[u8]) {
        assert_eq!(
            self.mount.read_path(path).expect("read"),
            content,
            "{path}: content"
        );
        assert_eq!(
            fs::read(self.tree.join(&path[1..])).expect("read"),
            content,
            "{path}: extracted content"
        );
    }

    fn assert_metadata(&self, path: &str, id: u32, origin: &str) {
        let expected = meta(id);
        assert_eq!(
            self.owner(path),
            (expected.uid, expected.gid),
            "{path}: uid and gid"
        );
        assert_eq!(self.xattrs(path), xattrs_read(id), "{path}: xattrs");
        // dump.erofs prints the size of the xattrs and not their names, so
        // what it prints for the original is what it must print here.
        let original = Dumped::read(&self.underlay, origin);
        assert_eq!(original.owner, (expected.uid, expected.gid));
        assert_ne!(original.xattr_size, 0);
        assert_eq!(
            Dumped::read(&self.image, path),
            original,
            "{path}: dump.erofs, against {origin} in the underlay"
        );
    }

    fn assert_default_metadata(&self, path: &str) {
        assert_eq!(self.owner(path), (0, 0), "{path}: uid and gid");
        assert_eq!(self.xattrs(path), Xattrs::new(), "{path}: xattrs");
        assert_eq!(
            Dumped::read(&self.image, path),
            Dumped {
                owner: (0, 0),
                xattr_size: 0
            },
            "{path}: dump.erofs"
        );
    }

    fn owner(&self, path: &str) -> (u32, u32) {
        let inode = self.mount.fs.lookup_path(path).expect("find the path");
        (inode.uid, inode.gid)
    }

    fn xattrs(&self, path: &str) -> Xattrs {
        let fs = &self.mount.fs;
        let inode = fs.lookup_path(path).expect("find the path");
        fs.xattrs(&inode)
            .expect("read xattrs")
            .into_iter()
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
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
fn a_renamed_file_keeps_its_owner_and_xattrs() {
    let v = Volume::new();
    v.rename("/owned.txt", "/moved.txt");
    v.rebuild()
        .assert_file("/moved.txt", b"owned\n", OWNED, "/owned.txt");
}

#[test]
fn a_file_modified_before_its_rename_keeps_its_owner_and_xattrs() {
    let v = Volume::new();
    v.write("/owned.txt", 0, b"O");
    v.rename("/owned.txt", "/moved.txt");
    v.rebuild()
        .assert_file("/moved.txt", b"Owned\n", OWNED, "/owned.txt");
}

#[test]
fn a_file_modified_after_its_rename_keeps_its_owner_and_xattrs() {
    let v = Volume::new();
    v.rename("/owned.txt", "/moved.txt");
    v.write("/moved.txt", 0, b"O");
    v.rebuild()
        .assert_file("/moved.txt", b"Owned\n", OWNED, "/owned.txt");
}

#[test]
fn a_renamed_directory_and_everything_in_it_keep_their_owners_and_xattrs() {
    let v = Volume::new();
    v.write("/src/g", 0, b"S");
    v.rename("/src", "/moved");
    let rebuilt = v.rebuild();
    rebuilt.assert_file("/moved/f", b"source f\n", SRC_F, "/src/f");
    rebuilt.assert_file("/moved/g", b"Source g\n", SRC_G, "/src/g");
    rebuilt.assert_file("/moved/sub/h", b"source h\n", SRC_SUB_H, "/src/sub/h");
    rebuilt.assert_metadata("/moved", SRC, "/src");
    rebuilt.assert_metadata("/moved/sub", SRC_SUB, "/src/sub");
}

#[test]
fn a_second_rename_keeps_the_owner_and_xattrs() {
    let v = Volume::new();
    v.rename("/owned.txt", "/once.txt");
    v.rename("/once.txt", "/twice.txt");
    v.write("/src/g", 0, b"S");
    v.rename("/src", "/once");
    v.rename("/once", "/twice");
    v.rename("/twice/f", "/out.txt");
    let rebuilt = v.rebuild();
    rebuilt.assert_file("/twice.txt", b"owned\n", OWNED, "/owned.txt");
    rebuilt.assert_file("/twice/g", b"Source g\n", SRC_G, "/src/g");
    rebuilt.assert_file("/out.txt", b"source f\n", SRC_F, "/src/f");
    rebuilt.assert_metadata("/twice", SRC, "/src");
    rebuilt.assert_metadata("/twice/sub", SRC_SUB, "/src/sub");
}

#[test]
fn a_file_renamed_over_another_keeps_its_own_metadata() {
    let v = Volume::new();
    v.replace("/owned.txt", "/other.txt");
    v.rebuild()
        .assert_file("/other.txt", b"owned\n", OWNED, "/owned.txt");

    // Both modified first.
    let v = Volume::new();
    v.write("/owned.txt", 0, b"O");
    v.write("/other.txt", 0, b"X");
    v.replace("/owned.txt", "/other.txt");
    v.rebuild()
        .assert_file("/other.txt", b"Owned\n", OWNED, "/owned.txt");
}

#[test]
fn a_created_file_renamed_over_another_takes_nothing_from_it() {
    let v = Volume::new();
    v.create("/new.txt", b"new\n");
    v.replace("/new.txt", "/other.txt");
    // Over one that was itself moved there.
    v.rename("/owned.txt", "/moved.txt");
    v.create("/new.txt", b"newer\n");
    v.replace("/new.txt", "/moved.txt");
    let rebuilt = v.rebuild();
    rebuilt.assert_content("/other.txt", b"new\n");
    rebuilt.assert_default_metadata("/other.txt");
    rebuilt.assert_content("/moved.txt", b"newer\n");
    rebuilt.assert_default_metadata("/moved.txt");
}

#[test]
fn a_new_file_or_directory_at_a_vacated_path_has_the_default_metadata() {
    let v = Volume::new();
    v.rename("/owned.txt", "/moved.txt");
    v.create("/owned.txt", b"new\n");
    v.rename("/src", "/moved");
    v.mount.overlay.create_dir("/src", DIR_MODE);
    v.create("/src/f", b"new f\n");
    // A moved file that is deleted takes its metadata with it.
    v.rename("/other.txt", "/gone.txt");
    v.mount.overlay.delete("/gone.txt");
    v.create("/gone.txt", b"again\n");
    let rebuilt = v.rebuild();
    for (path, content) in [
        ("/owned.txt", &b"new\n"[..]),
        ("/src/f", b"new f\n"),
        ("/gone.txt", b"again\n"),
    ] {
        rebuilt.assert_content(path, content);
        rebuilt.assert_default_metadata(path);
    }
    rebuilt.assert_default_metadata("/src");
}
