//! The WinFsp security callbacks must agree with each other and must not
//! report success for an ACL change they discard (#136).
//!
//! These checks read the mount adapter as text, matching the other guards
//! over its Windows-only callbacks; they need no Windows host.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The body of the callback `name` in the mount adapter, up to the next
/// callback at the same indentation.
fn callback_body<'a>(source: &'a str, name: &str) -> &'a str {
    let needle = format!("fn {name}(");
    let start = source
        .find(&needle)
        .unwrap_or_else(|| panic!("src/mount.rs has no {name} callback"));
    let rest = &source[start..];
    let line_rest = rest
        .find('\n')
        .unwrap_or_else(|| panic!("{name} has no body line"));
    let body = &rest[line_rest + 1..];
    let end = body
        .find("\n        fn ")
        .unwrap_or_else(|| panic!("{name} has no following callback"));
    &body[..end]
}

#[test]
fn get_security_reports_the_same_effective_descriptor_as_get_security_by_name() {
    let source = read("src/mount.rs");
    let by_name = callback_body(&source, "get_security_by_name");
    let by_handle = callback_body(&source, "get_security");
    let effective = "mount_security_descriptor()";
    assert!(
        by_name.contains(effective) && by_handle.contains(effective),
        "both get_security_by_name and get_security must serve the effective mount descriptor"
    );
    assert!(
        by_handle.contains("write_security_descriptor")
            && by_handle.contains("security_descriptor"),
        "get_security must copy the descriptor into the caller's buffer and report its size"
    );
}

#[test]
fn set_security_does_not_claim_success_for_a_discarded_acl_change() {
    let source = read("src/mount.rs");
    let body = callback_body(&source, "set_security");
    assert!(
        !body.contains("Ok(())"),
        "set_security must not report success while discarding the requested ACL change"
    );
    assert!(
        body.contains("NOT_SUPPORTED") || body.contains("INVALID_DEVICE_REQUEST"),
        "set_security must return an explicit not-supported status"
    );
}
