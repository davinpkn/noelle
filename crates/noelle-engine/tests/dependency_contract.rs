//! Dependency-contract checks for the front-end freeze (C8-C9).

use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn workspace_dir() -> PathBuf {
    crate_dir()
        .parent()
        .and_then(Path::parent)
        .expect("crate lives under the workspace")
        .to_path_buf()
}

#[test]
fn sqlparser_version_is_pinned() {
    let manifest = fs::read_to_string(workspace_dir().join("Cargo.toml"))
        .expect("workspace Cargo.toml is readable");
    let pin = manifest
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("sqlparser"))
        .expect("workspace dependencies declare sqlparser");
    assert_eq!(
        pin, r#"sqlparser = "=0.63.0""#,
        "sqlparser must be exactly pinned with =0.63.0"
    );

    let engine_manifest =
        fs::read_to_string(crate_dir().join("Cargo.toml")).expect("engine Cargo.toml is readable");
    assert!(
        engine_manifest
            .lines()
            .any(|line| line.trim() == "sqlparser.workspace = true"),
        "noelle-engine must inherit the workspace pin"
    );

    let lock =
        fs::read_to_string(workspace_dir().join("Cargo.lock")).expect("Cargo.lock is readable");
    let mut locked_version = None;
    let mut in_sqlparser = false;
    for line in lock.lines() {
        let line = line.trim();
        if line.starts_with("name = ") {
            in_sqlparser = line == r#"name = "sqlparser""#;
        } else if in_sqlparser && line.starts_with("version = ") {
            locked_version = Some(line.to_owned());
            break;
        }
    }
    assert_eq!(
        locked_version.as_deref(),
        Some(r#"version = "0.63.0""#),
        "Cargo.lock must resolve sqlparser 0.63.0"
    );
}

#[test]
fn sqlparser_types_are_adapter_only() {
    let src = crate_dir().join("src");
    let adapter = src.join("frontend/sqlparser_adapter.rs");
    let mut files = Vec::new();
    collect_rust_files(&src, &mut files);
    assert!(!files.is_empty(), "src/ contains Rust files");

    let mut adapter_mentions = 0;
    for file in &files {
        let contents = fs::read_to_string(file).expect("Rust source is readable");
        let mentions = contents.matches("sqlparser::").count();
        if file == &adapter {
            adapter_mentions += mentions;
        } else {
            assert_eq!(
                mentions,
                0,
                "{} names sqlparser:: directly; only frontend/sqlparser_adapter.rs may",
                file.display()
            );
        }
    }
    assert!(
        adapter_mentions > 0,
        "the adapter is expected to name sqlparser::"
    );
}

fn collect_rust_files(directory: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(directory).expect("source directory is readable");
    for entry in entries {
        let path = entry.expect("directory entry is readable").path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}
