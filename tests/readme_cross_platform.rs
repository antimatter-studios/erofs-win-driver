//! The README names only the subcommands that work off Windows as
//! cross-platform (#65).
//!
//! It listed `watch` beside `info`, `ls` and `cat`. Off Windows `watch` is a
//! stub in winfsp-fs-skeleton that watches nothing.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// The backticked names in the parentheses just before "work cross-platform".
fn documented_as_cross_platform() -> BTreeSet<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("README.md");
    let readme = fs::read_to_string(&path).expect("read README.md");
    let (before, _) = readme
        .split_once(") work cross-platform")
        .expect("README no longer says which subcommands \"work cross-platform\"");
    let (_, list) = before
        .rsplit_once('(')
        .expect("README lists no subcommands before \"work cross-platform\"");
    list.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// `info`, `ls` and `cat` only read an image, which needs nothing of Windows.
#[test]
fn the_readme_calls_only_the_image_readers_cross_platform() {
    let expected = BTreeSet::from(["info", "ls", "cat"].map(String::from));
    assert_eq!(
        documented_as_cross_platform(),
        expected,
        "README's \"work cross-platform\" list (left) is not the subcommands that work off Windows (right)"
    );
}
