// Allow panics and expects in test code - tests need to fail loudly
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! End-to-end test: a run leaves the source tree as it found it.
//!
//! It runs the real binary with the default parallelism on a git copy of
//! `simple_dart_project`, with `git diff --quiet` as the test command. Each
//! `git diff` maps the files it compares, which on Windows blocks writes to
//! them for a moment, so restores race against those mappings.

use std::path::{Path, PathBuf};
use std::process::Command;

const FIXTURE: &str = "simple_dart_project";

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

fn git(project: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(project)
        .output()
        .expect("run git")
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn run_leaves_every_source_file_unchanged() {
    if !git_available() {
        println!("Skipping restore e2e: git not found");
        return;
    }
    let temp = tempfile::tempdir().expect("temp dir");
    let project = temp.path().join(FIXTURE);
    copy_fixture(&project);
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(git(&project, args).status.success(), "git {args:?} failed");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_dart_mutant"))
        .arg("--path")
        .arg(&project)
        .args(["--test-command", "git diff --quiet", "--json", "--output"])
        .arg(temp.path().join("report"))
        .output()
        .expect("run dart_mutant");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dart_mutant failed:\n{stdout}\n{stderr}"
    );

    let changed = git(&project, &["status", "--porcelain", "--untracked-files=no"]);
    assert_eq!(
        String::from_utf8_lossy(&changed.stdout),
        "",
        "the run left mutated files behind:\n{stderr}"
    );
}
