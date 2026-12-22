//! The winget manifest advertises only the CLI commands the binary has.
//!
//! `winget/locale.en-US.yaml` promised `stat`, `tree`, `parts` and
//! `audit`, none of which exist in `Cmd` or `erofs --help`. The README and
//! the manifest are read against the CLI's subcommands so the advertised
//! list cannot drift again (#34).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The variants declared in `enum Cmd` in `src/main.rs`, with whether each
/// is gated to Windows. `Mount`'s fields are skipped by tracking braces.
fn cmd_variants() -> (BTreeSet<String>, BTreeSet<String>) {
    let source = read("src/main.rs");
    let mut lines = source.lines();
    let mut found_enum = false;
    for line in lines.by_ref() {
        if line.trim_start().starts_with("enum Cmd") && line.contains('{') {
            found_enum = true;
            break;
        }
    }
    assert!(found_enum, "src/main.rs has no enum Cmd");

    let mut all = BTreeSet::new();
    let mut windows_only = BTreeSet::new();
    let mut depth = 1usize;
    let mut next_is_windows = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("///") || trimmed.starts_with("//") || trimmed.starts_with("#[") {
            if trimmed == "#[cfg(windows)]" {
                next_is_windows = true;
            }
            continue;
        }
        if depth == 1 && !trimmed.is_empty() && !trimmed.starts_with('}') {
            let name: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                let command = name.to_ascii_lowercase();
                if next_is_windows {
                    windows_only.insert(command.clone());
                }
                all.insert(command);
            }
            next_is_windows = false;
        }
        depth += line.matches('{').count();
        depth = depth.saturating_sub(line.matches('}').count());
        if depth == 0 {
            break;
        }
    }
    assert!(!all.is_empty(), "parsed no variants from enum Cmd");
    (all, windows_only)
}

/// The subcommands listed by `erofs --help`. The `Commands:` block is
/// indented entries of the form `  <name>  <about>`, ending at a blank line.
fn help_subcommands() -> BTreeSet<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_erofs"))
        .arg("--help")
        .output()
        .expect("run erofs --help");
    assert!(
        output.status.success(),
        "erofs --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    let mut commands = BTreeSet::new();
    let mut in_commands = false;
    for line in help.lines() {
        if line.trim() == "Commands:" {
            in_commands = true;
            continue;
        }
        if !in_commands {
            continue;
        }
        if line.trim().is_empty() {
            if !commands.is_empty() {
                break;
            }
            continue;
        }
        if let Some(word) = line.split_whitespace().next() {
            if line.starts_with("  ") && !line.starts_with("   ") {
                commands.insert(word.to_string());
            }
        }
    }
    assert!(
        !commands.is_empty(),
        "could not parse Commands from --help:\n{help}"
    );
    commands
}

/// The command list in the winget locale's Description: the
/// comma-separated parenthetical after "browsing without mounting".
fn winget_advertised_commands() -> BTreeSet<String> {
    let manifest = read("winget/locale.en-US.yaml");
    let mut description = String::new();
    let mut in_description = false;
    for line in manifest.lines() {
        if line.trim() == "Description: |" {
            in_description = true;
            continue;
        }
        if in_description {
            if !line.starts_with(' ') && !line.trim().is_empty() {
                break;
            }
            description.push_str(line.trim());
            description.push(' ');
        }
    }
    assert!(
        !description.is_empty(),
        "winget/locale.en-US.yaml has no Description block"
    );
    let anchor = description
        .find("browsing without mounting")
        .expect("winget Description no longer names the browser commands");
    let rest = &description[anchor..];
    let open = rest
        .find('(')
        .expect("winget Description has no command list");
    let close = rest[open..]
        .find(')')
        .map(|i| open + i)
        .expect("winget Description command list is not closed");
    rest[open + 1..close]
        .split(',')
        .map(|s| s.trim().trim_matches('`').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The explicit CLI list in the README's Status section: the backticked
/// names after `CLI:`.
fn readme_advertised_commands() -> BTreeSet<String> {
    let readme = read("README.md");
    let line = readme
        .lines()
        .find(|l| l.trim_start().starts_with("- [x] CLI:"))
        .expect("README has no status line listing the CLI");
    line.split_once("CLI:")
        .expect("README CLI line has no CLI:")
        .1
        .split('`')
        .skip(1)
        .step_by(2)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Every `erofs <subcommand>` shown in the README's fenced examples.
fn readme_example_commands() -> BTreeSet<String> {
    let readme = read("README.md");
    let mut in_fence = false;
    let mut commands = BTreeSet::new();
    for line in readme.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence && trimmed.starts_with("erofs ") {
            if let Some(command) = trimmed.split_whitespace().nth(1) {
                if command.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                    commands.insert(command.to_string());
                }
            }
        }
    }
    assert!(
        !commands.is_empty(),
        "README shows no `erofs <cmd>` examples"
    );
    commands
}

#[test]
fn the_winget_description_advertises_only_existing_cli_commands() {
    let (actual, _) = cmd_variants();
    let advertised = winget_advertised_commands();
    assert_eq!(
        advertised, actual,
        "winget/locale.en-US.yaml advertises {advertised:?}, but the CLI implements {actual:?}"
    );
}

#[test]
fn the_readme_advertises_only_existing_cli_commands() {
    let (actual, _) = cmd_variants();
    let listed = readme_advertised_commands();
    assert_eq!(
        listed, actual,
        "README status lists {listed:?}, but the CLI implements {actual:?}"
    );
    let examples = readme_example_commands();
    let unknown: Vec<&String> = examples.difference(&actual).collect();
    assert!(
        unknown.is_empty(),
        "README examples use subcommands the CLI does not implement: {unknown:?}"
    );
}

#[test]
fn the_help_and_enum_agree_on_the_cli_commands() {
    let (mut actual, windows_only) = cmd_variants();
    if !cfg!(windows) {
        for command in &windows_only {
            actual.remove(command);
        }
    }
    let help = help_subcommands();
    // `help` includes clap's built-in `help` subcommand, which is not a Cmd
    // variant; every other advertised command must match Cmd exactly.
    let help: BTreeSet<String> = help.into_iter().filter(|c| c != "help").collect();
    assert_eq!(
        help, actual,
        "`erofs --help` lists {help:?}, but enum Cmd has {actual:?}"
    );
}

#[test]
fn the_winget_default_locale_manifest_matches_the_1_6_0_schema() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("winget/locale.en-US.yaml");
    let manifest = fs::read_to_string(&path).unwrap();
    let first = manifest.lines().next().unwrap_or("");
    assert!(
        first.contains("https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json"),
        "locale manifest does not name the defaultLocale 1.6.0 schema: {first}"
    );
    for required in [
        "PackageIdentifier:",
        "PackageVersion:",
        "PackageLocale:",
        "Publisher:",
        "PublisherUrl:",
        "PublisherSupportUrl:",
        "PackageName:",
        "PackageUrl:",
        "License:",
        "LicenseUrl:",
        "ShortDescription:",
        "Description:",
        "ManifestType: defaultLocale",
        "ManifestVersion: 1.6.0",
    ] {
        assert!(
            manifest
                .lines()
                .any(|l| l.trim_start().starts_with(required)),
            "winget defaultLocale 1.6.0 schema requires {required} in {}",
            path.display()
        );
    }
    let short = manifest
        .lines()
        .find_map(|l| l.strip_prefix("ShortDescription: "))
        .expect("ShortDescription");
    assert!(
        (3..=256).contains(&short.len()),
        "ShortDescription length {}",
        short.len()
    );
    let license = manifest
        .lines()
        .find_map(|l| l.strip_prefix("License: "))
        .expect("License");
    assert!(
        (3..=512).contains(&license.len()),
        "License length {}",
        license.len()
    );
}
