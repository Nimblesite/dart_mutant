// Allow panics and expects in test code - tests need to fail loudly
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! End-to-end test: a mutant that runs past `--timeout` stops its processes.
//!
//! The test command hangs only on the mutated source, through a grandchild
//! (`ping` under `cmd` on Windows, `sleep` under `sh` elsewhere) that would
//! run for 30 seconds. With a 2 second timeout the run must end long before
//! that, report the mutant as a timeout and leave the source unchanged.

use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(windows)]
const HANG_ON_MUTANT: &str =
    r"cmd /c findstr /l /c:- lib\calc.dart >nul && ping -n 30 127.0.0.1 >nul || exit 0";
#[cfg(not(windows))]
const HANG_ON_MUTANT: &str = r#"sh -c "grep -q -- - lib/calc.dart && sleep 30; exit 0""#;

#[test]
fn timed_out_mutant_does_not_keep_the_run_waiting() {
    let temp = tempfile::tempdir().expect("temp dir");
    let project = temp.path().join("hang");
    std::fs::create_dir_all(project.join("lib")).unwrap();
    std::fs::write(project.join("pubspec.yaml"), "name: hang\n").unwrap();
    std::fs::write(
        project.join("lib/calc.dart"),
        "int add(int a, int b) => a + b;\n",
    )
    .unwrap();

    let report_dir = temp.path().join("report");
    let start = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_dart_mutant"))
        .arg("--path")
        .arg(&project)
        .args(["--parallel", "1", "--timeout", "2", "--json"])
        .args(["--test-command", HANG_ON_MUTANT, "--output"])
        .arg(&report_dir)
        .output()
        .expect("run dart_mutant");
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "dart_mutant failed:\n{stdout}\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "the run waited {elapsed:?} for a timed-out test"
    );
    let report: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(report_dir.join("mutation-report.json")).unwrap(),
    )
    .unwrap();
    let timeouts = report["files"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|file| file["mutants"].as_array().unwrap())
        .filter(|mutant| mutant["status"] == "Timeout")
        .count();
    assert!(timeouts >= 1, "no mutant timed out:\n{stdout}");
    assert_eq!(
        std::fs::read_to_string(project.join("lib/calc.dart")).unwrap(),
        "int add(int a, int b) => a + b;\n"
    );
}
