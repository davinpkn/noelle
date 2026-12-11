//! External acceptance profile runner (C39-C41).
//!
//! The checks drive the real binary so the process exit codes are asserted,
//! not only the in-process result.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_noelle")
}

fn profile() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/acceptance/profile")
}

fn run(profile: &Path) -> std::process::Output {
    Command::new(binary())
        .arg("acceptance")
        .arg("--profile")
        .arg(profile)
        .output()
        .expect("the noelle binary starts")
}

/// Copies the committed profile and applies one documented mutation to its
/// manifest, so a negative case exercises the real binary exit code.
fn mismatched_profile(original: &str, replacement: &str) -> std::process::Output {
    let directory = tempfile::tempdir().expect("a scratch profile");
    fs::copy(
        profile().join("schema.sql"),
        directory.path().join("schema.sql"),
    )
    .expect("the schema is copied");
    let source =
        fs::read_to_string(profile().join("manifest.json")).expect("the manifest is readable");
    let manifest = source.replace(original, replacement);
    assert_ne!(
        source, manifest,
        "the mutation must change the manifest: {original:?}"
    );
    fs::write(directory.path().join("manifest.json"), manifest).expect("the manifest is written");
    run(directory.path())
}

#[test]
fn manifest_full_match_exits_zero() {
    let output = run(&profile());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the committed manifest must match: {stdout}{stderr}"
    );
    assert!(stdout.contains("OK"), "{stdout}");
    assert!(
        stdout.contains("checks=2"),
        "both documented statements must run: {stdout}"
    );

    // Every documented comparison is load-bearing: a different row count, a
    // different column name, and a different scalar value must each fail the
    // run rather than being ignored.
    let mutations = [
        ("row count", "\"rows\": 2", "\"rows\": 99"),
        (
            "column name",
            "\"columns\": [\"category_id\", \"items\", \"total\"]",
            "\"columns\": [\"category_id\", \"items\", \"totals\"]",
        ),
        (
            "scalar value",
            "\"values\": [[\"1\", \"2\", \"5\"], [\"2\", \"1\", \"5\"]]",
            "\"values\": [[\"1\", \"2\", \"6\"], [\"2\", \"1\", \"5\"]]",
        ),
    ];
    for (label, original, replacement) in mutations {
        let mismatch = mismatched_profile(original, replacement);
        assert!(
            !mismatch.status.success(),
            "a {label} mismatch must not exit 0"
        );
        assert_ne!(mismatch.status.code(), Some(0), "a {label} mismatch");
        let stderr = String::from_utf8_lossy(&mismatch.stderr);
        assert!(
            stderr.contains("category_totals"),
            "a {label} mismatch must name the check: {stderr}"
        );
    }
}

#[test]
fn sequence_increments_by_quantity() {
    let report = noelle::acceptance::run(&profile()).expect("the committed profile matches");
    assert_eq!(report.sequence_values.len(), 2);
    assert_eq!(report.sequence_values[0], 17);
    assert_eq!(report.sequence_values[1], 24);
    let quantity = 7;
    assert_eq!(
        report.sequence_values[1] - report.sequence_values[0],
        quantity
    );
}

#[test]
fn missing_profile_exits_64() {
    let directory = tempfile::tempdir().expect("a scratch directory");
    let missing = directory.path().join("profile-that-does-not-exist");
    let output = run(&missing);
    assert_eq!(
        output.status.code(),
        Some(64),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&missing.display().to_string()),
        "the missing path must be printed: {stderr}"
    );
}
