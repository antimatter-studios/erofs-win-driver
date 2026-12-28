//! The privileged surfaces the installer and the WinFsp mount expose are
//! restricted.
//!
//! These checks read the installer and the mount adapter as text; they need
//! no Windows.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The `Value` of the `RegistryValue` called `name` in `text`.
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

/// The body of `fn get_security_by_name` in the mount adapter.
fn get_security_by_name_body(source: &str) -> &str {
    let start = source
        .find("fn get_security_by_name(")
        .expect("src/mount.rs has no get_security_by_name callback");
    let rest = &source[start..];
    let line_rest = rest
        .find('\n')
        .expect("get_security_by_name has no body line");
    let body = &rest[line_rest + 1..];
    let end = body
        .find("\n        fn ")
        .expect("get_security_by_name has no following callback");
    &body[..end]
}

#[test]
fn the_launcher_service_class_is_not_controlled_by_everyone() {
    let product = read("installer/Product.wxs");
    let dacl = registry_value(&product, "Security");
    assert_eq!(
        dacl, "D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)",
        "the erofs-mount WinFsp.Launcher service class must allow Start/Stop/List only \
         to SYSTEM and Administrators, not Everyone"
    );
}

#[test]
fn the_winfsp_dll_is_preloaded_by_full_path_before_winfsp_initializes() {
    let source = read("src/mount.rs");
    let preload = source
        .find("preload_winfsp_dll()?")
        .expect("src/mount.rs never preloads the WinFsp DLL by full path");
    let init = source
        .find("winfsp::winfsp_init()")
        .expect("src/mount.rs never calls winfsp_init");
    assert!(
        preload < init,
        "the full-path WinFsp DLL preload must run before winfsp_init, whose first \
         load is by the bare name winfsp-<arch>.dll"
    );
    assert!(
        source.contains("LoadLibraryExW"),
        "the WinFsp DLL must be loaded with LoadLibraryExW on its full path"
    );
    assert!(
        source.contains("LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR")
            && source.contains("LOAD_LIBRARY_SEARCH_SYSTEM32"),
        "the full-path load must limit its dependency search to the DLL directory and System32"
    );
    assert!(
        source.contains(r#"w!("SOFTWARE\\WOW6432Node\\WinFsp")"#),
        "the WinFsp InstallDir must be read from HKLM\\SOFTWARE\\WOW6432Node\\WinFsp"
    );
    assert!(
        source.contains("InstallDir"),
        "the WinFsp install directory must come from the InstallDir registry value"
    );
}

/// Replacing a scratch output used to create the temporary file with the
/// directory's inherited permissions and set only `fs::Permissions` on it, so
/// on Windows a destination with a restricted DACL lost it across a rebuild
/// or sidecar write. The Windows regression test lives in `src/replace_file.rs`;
/// this guard makes the missing implementation fail on every host.
#[test]
fn a_replaced_output_preserves_its_windows_dacl() {
    let source = read("src/replace_file.rs");
    assert!(
        source.contains("GetNamedSecurityInfoW") || source.contains("GetFileSecurityW"),
        "src/replace_file.rs must capture the destination's Windows security descriptor"
    );
    assert!(
        source.contains("SetSecurityInfo") || source.contains("SetNamedSecurityInfoW"),
        "src/replace_file.rs must apply the captured DACL to the replacement"
    );
    assert!(
        source.contains("SECURITY_ATTRIBUTES"),
        "the temporary file must be created with the protected DACL, not inherit the directory's"
    );
    assert!(
        source.contains("PROTECTED_DACL_SECURITY_INFORMATION"),
        "the replacement must preserve whether the destination DACL is protected"
    );
}

#[test]
fn mounted_paths_report_a_security_descriptor_that_limits_writes() {
    let source = read("src/mount.rs");
    assert!(
        source.contains(r#"D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;WD)"#),
        "mounted paths need a fixed DACL giving SYSTEM and Administrators full control \
         and Everyone read/execute only"
    );
    let body = get_security_by_name_body(&source);
    assert!(
        !body.contains("sz_security_descriptor: 0"),
        "get_security_by_name reports no security descriptor, so the mounted volume \
         takes Windows' default and is writable by every local user"
    );
    assert!(
        body.contains("write_security_descriptor") && body.contains("sz_security_descriptor:"),
        "get_security_by_name must copy the security descriptor into the caller's buffer \
         and report its size"
    );
}
