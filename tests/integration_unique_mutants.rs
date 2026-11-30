// Allow panics and expects in test code - tests need to fail loudly
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! End-to-end tests for mutant identity in the reports.
//!
//! They run the real binary on `unique_mutants_project`, a fixture with one
//! boolean literal and two `&&` on one line, and read the JSON report and the
//! console summary. Each mutant must appear once, with its own id, and the
//! console total must match the JSON.
//!
//! The fixture is copied to a temp directory before the run, so mutations
//! never touch the original files.

use std::path::{Path, PathBuf};
use std::process::Command;

const FIXTURE: &str = "unique_mutants_project";

/// Copy the fixture into `dest`, keeping its layout.
fn copy_fixture(dest: &Path) {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(FIXTURE);
    for entry in walkdir::WalkDir::new(&source) {
        let entry = entry.expect("walk fixture");
        let target = dest.join(entry.path().strip_prefix(&source).unwrap());
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).expect("create fixture dir");
        } else {
            std::fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

fn dart_available() -> bool {
    Command::new("dart")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn pub_get(project: &Path) {
    let status = Command::new("dart")
        .args(["pub", "get"])
        .current_dir(project)
        .status()
        .expect("run dart pub get");
    assert!(status.success(), "dart pub get failed in the fixture copy");
}

/// Run dart_mutant on a copy of the fixture.
///
/// Returns the JSON report and the console output, or `None` when `dart` is
/// not installed.
fn run_on_fixture() -> Option<(serde_json::Value, String)> {
    if !dart_available() {
        println!("Skipping unique-mutants e2e: dart not found");
        return None;
    }
    let temp = tempfile::tempdir().expect("temp dir");
    let project = temp.path().join(FIXTURE);
    copy_fixture(&project);
    pub_get(&project);
    let out_dir = temp.path().join("report");
    let output = run_dart_mutant(&project, &out_dir);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dart_mutant failed:\n{stdout}\n{stderr}"
    );
    let json = std::fs::read_to_string(out_dir.join("mutation-report.json")).expect("read report");
    Some((serde_json::from_str(&json).expect("parse report"), stdout))
}

fn run_dart_mutant(project: &Path, out_dir: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dart_mutant"))
        .arg("--path")
        .arg(project)
        .args(["--json", "--output"])
        .arg(out_dir)
        .args(["--threshold", "0", "--timeout", "120", "--parallel", "1"])
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .expect("run dart_mutant")
}

/// Every mutant in the report, across all files.
fn mutants(report: &serde_json::Value) -> Vec<&serde_json::Value> {
    report["files"]
        .as_object()
        .expect("files object")
        .values()
        .flat_map(|file| file["mutants"].as_array().expect("mutants array"))
        .collect()
}

/// The number on the `Total Mutants:` line of the console summary.
fn console_total(stdout: &str) -> usize {
    let line = stdout
        .lines()
        .find(|l| l.contains("Total Mutants:"))
        .expect("Total Mutants line");
    line.split(':')
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .expect("total")
}

fn mutator_name(mutant: &serde_json::Value) -> &str {
    mutant["mutatorName"].as_str().expect("mutatorName")
}

#[test]
fn boolean_literal_is_reported_once() {
    let Some((report, stdout)) = run_on_fixture() else {
        return;
    };
    let all = mutants(&report);
    let booleans = all
        .iter()
        .filter(|m| mutator_name(m).starts_with("Boolean"))
        .count();

    assert_eq!(booleans, 1, "the fixture has one boolean literal");
    assert_eq!(console_total(&stdout), all.len());
}

#[test]
fn equal_operators_on_one_line_keep_their_own_ids() {
    let Some((report, _)) = run_on_fixture() else {
        return;
    };
    let all = mutants(&report);
    let ids = |list: &[&&serde_json::Value]| {
        list.iter()
            .map(|m| m["id"].as_str().expect("id").to_owned())
            .collect::<std::collections::HashSet<_>>()
    };
    let ands: Vec<_> = all
        .iter()
        .filter(|m| mutator_name(m).starts_with("Logical: &&"))
        .collect();

    assert_eq!(ands.len(), 2, "the fixture has two && on one line");
    assert_eq!(ids(&ands).len(), 2, "each && keeps its own id");
    assert_eq!(ids(&all.iter().collect::<Vec<_>>()).len(), all.len());
}
