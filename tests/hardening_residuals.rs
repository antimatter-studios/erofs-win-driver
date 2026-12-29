//! Hardening residuals from the audit tracked in #140.
//!
//! These checks read the mount adapter, installer and scripts as text; the
//! WinFsp callbacks and Windows launcher need no Windows host to be guarded
//! against the contract gaps that were fixed.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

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

fn registry_value(text: &str, name: &str) -> String {
    let needle = format!("Name=\"{name}\"");
    let at = text
        .find(&needle)
        .unwrap_or_else(|| panic!("no RegistryValue named {name}"));
    let rest = &text[at + needle.len()..];
    let value_at = rest
        .find("Value=\"")
        .unwrap_or_else(|| panic!("RegistryValue {name} has no Value"));
    let after = &rest[value_at + "Value=\"".len()..];
    let end = after
        .find('"')
        .unwrap_or_else(|| panic!("RegistryValue {name} has an unterminated Value"));
    after[..end].to_string()
}

#[test]
fn security_callbacks_honor_buffer_overflow_and_reparse_contracts() {
    let source = read("src/mount.rs");
    let by_name = callback_body(&source, "get_security_by_name");
    let by_handle = callback_body(&source, "get_security");

    for (name, body) in [
        ("get_security_by_name", by_name),
        ("get_security", by_handle),
    ] {
        assert!(
            body.contains("BUFFER_OVERFLOW"),
            "{name} must return STATUS_BUFFER_OVERFLOW when the caller's buffer is too small"
        );
        assert!(
            body.contains("write_security_descriptor"),
            "{name} must serve the effective mount descriptor"
        );
    }
    assert!(
        by_name.contains("resolve_reparse(") && !by_name.contains("_resolve_reparse"),
        "get_security_by_name must invoke the supplied reparse-point resolver"
    );
    assert!(
        source.contains(".persistent_acls(true)"),
        "VolumeParams must declare persistent_acls so Windows enforces the descriptor"
    );
    assert!(
        source.contains(".reparse_points(true)"),
        "VolumeParams must declare reparse_points so Windows uses the symlink callbacks"
    );
}

#[test]
fn powershell_is_launched_by_full_path_with_no_profile() {
    let product = read("installer/Product.wxs");
    let full = r#"[WindowsFolder]System32\WindowsPowerShell\v1.0\powershell.exe"#;
    assert!(
        product.contains(full),
        "the verb and shortcut must invoke PowerShell by its installed full path, not a bare name"
    );
    assert!(
        !product.contains(r#"Value="powershell.exe"#)
            && !product.contains(r#"Target="powershell.exe""#),
        "no launcher entry may depend on resolving bare powershell.exe"
    );
    assert!(
        product.matches("-NoProfile").count() >= 2,
        "both the Explorer verb and Start Menu shortcut must pass -NoProfile"
    );
}

#[test]
fn mount_script_does_not_fall_back_to_path() {
    let script = read("installer/Mount-Erofs.ps1");
    assert!(
        !script.contains("Get-Command erofs.exe"),
        "Mount-Erofs.ps1 must not resolve erofs.exe from PATH"
    );
    assert!(
        !script.contains("or on PATH"),
        "Mount-Erofs.ps1 error must not advertise a PATH fallback"
    );
    assert!(
        script.contains("Join-Path $scriptDir 'erofs.exe'"),
        "Mount-Erofs.ps1 must require erofs.exe beside itself"
    );
}

#[test]
fn winfsp_record_checksum_cannot_be_empty() {
    let build = read("installer/build.ps1");
    assert!(
        build.contains("-notmatch '^[0-9a-f]{64}$'"),
        "build.ps1 must reject an empty or malformed WinFsp SHA256"
    );
    assert!(
        !build.contains("WinFspSha256 is empty"),
        "an empty WinFsp checksum must fail, not warn and continue"
    );
}

#[test]
fn launcher_command_line_leaves_device_path_quoting_to_winfsp() {
    let product = read("installer/Product.wxs");
    let command = registry_value(&product, "CommandLine");
    assert_eq!(
        command, "mount %2 --drive %1 --part %3",
        "WinFsp.Launcher quotes each substituted template argument itself; quoting %2 in the \
         template double-quotes a spaced device path and splits it: {command}"
    );
    assert!(
        !command.contains("&quot;%2&quot;"),
        "the launcher CommandLine must not add quotes around %2: {command}"
    );
}
