//! Mutation test runner with parallel execution
//!
//! This module handles running tests against mutated code and collecting results.

mod test_command;

pub use crate::mutation::{MutantStatus, Mutation};
use anyhow::Result;
use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
pub use test_command::{TestCommand, TestRun};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, info, warn};

/// RAII guard that restores a file to its original content on drop, unless
/// [`FileRestoreGuard::restore`] already ran
struct FileRestoreGuard {
    path: PathBuf,
    original_content: String,
    restored: bool,
}

impl FileRestoreGuard {
    /// Restore the file now and report the outcome. Drop does nothing after it.
    fn restore(&mut self) -> std::io::Result<()> {
        self.restored = true;
        restore_file(&self.path, &self.original_content, RESTORE_RETRY_WINDOW)
    }
}

/// How long a restore keeps retrying while another process holds the file.
const RESTORE_RETRY_WINDOW: Duration = Duration::from_secs(5);

/// The pause between two restore attempts.
const RESTORE_RETRY_PAUSE: Duration = Duration::from_millis(50);

/// Write `content` back to `path`, retrying for up to `window` while another
/// process has the file open.
///
/// Implements [RUNNER-RESTORE]: on Windows, a process that maps or locks a file
/// (`git diff` maps the files it compares) makes writes to it fail for a moment.
fn restore_file(path: &Path, content: &str, window: Duration) -> std::io::Result<()> {
    let start = Instant::now();
    loop {
        match std::fs::write(path, content) {
            Ok(()) => return Ok(()),
            Err(error) if is_file_in_use(&error) && start.elapsed() < window => {
                debug!(file = %path.display(), %error, "file in use, retrying restore");
                std::thread::sleep(RESTORE_RETRY_PAUSE);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Windows errors that mean another process has the file open: a sharing
/// violation (32), a lock violation (33) or a mapped section (1224).
fn is_file_in_use(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33 | 1224))
}

impl Drop for FileRestoreGuard {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        if let Err(e) = restore_file(&self.path, &self.original_content, RESTORE_RETRY_WINDOW) {
            eprintln!(
                "Warning: Failed to restore file {}: {}",
                self.path.display(),
                e
            );
        }
    }
}

/// Result of testing a single mutation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutantTestResult {
    pub mutation: Mutation,
    pub status: MutantStatus,
    pub duration: Duration,
    pub output: Option<String>,
    pub error: Option<String>,
}

/// Type alias for per-file locks to prevent concurrent mutations on same file
type FileLocks = Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>;

/// Get or create a lock for a specific file
async fn get_file_lock(file_locks: &FileLocks, file_path: &Path) -> Arc<Mutex<()>> {
    let mut locks = file_locks.lock().await;
    locks
        .entry(file_path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Outcome of the pre-flight baseline test run on unmutated code.
#[derive(Debug)]
pub enum BaselineStatus {
    /// The unmutated test suite passes — safe to run mutation testing.
    Passing,
    /// The unmutated test suite fails; `details` holds captured output.
    Failing {
        /// Captured stdout/stderr (or a timeout note) explaining the failure.
        details: String,
    },
}

/// Run the test suite once against unmutated code to confirm a green baseline.
///
/// Implements [RUNNER-BASELINE]. Mutation scores are meaningless when the suite
/// already fails on unmutated code (every mutant would appear "killed"), so
/// callers MUST abort when this returns [`BaselineStatus::Failing`].
pub async fn verify_baseline(
    project_path: &Path,
    test_command: &TestCommand,
    timeout_secs: u64,
) -> Result<BaselineStatus> {
    info!(project = %project_path.display(), timeout_secs, "verifying baseline test suite");
    let timeout_duration = Duration::from_secs(timeout_secs);
    match test_command.run(project_path, timeout_duration).await? {
        TestRun::Finished { exit_code: 0, .. } => {
            info!("baseline passed — proceeding with mutation testing");
            Ok(BaselineStatus::Passing)
        }
        TestRun::Finished {
            exit_code,
            stdout,
            stderr,
        } => {
            warn!(exit_code, "baseline test suite failed on unmutated code");
            Ok(BaselineStatus::Failing {
                details: format!("{stdout}{stderr}"),
            })
        }
        TestRun::TimedOut => {
            warn!(timeout_secs, "baseline test run timed out");
            Ok(BaselineStatus::Failing {
                details: format!("baseline test run timed out after {timeout_secs}s"),
            })
        }
    }
}

/// Run mutation tests in parallel
///
/// Mutations are run in parallel, but mutations targeting the same file
/// are serialized to prevent race conditions where one mutation overwrites
/// another's changes.
pub async fn run_mutation_tests(
    project_path: &Path,
    test_command: &TestCommand,
    mutations: &[Mutation],
    parallel_jobs: usize,
    timeout_secs: u64,
    progress: ProgressBar,
) -> Result<Vec<MutantTestResult>> {
    info!(
        mutations = mutations.len(),
        parallel_jobs,
        timeout_secs,
        project = %project_path.display(),
        "running mutation tests"
    );
    let semaphore = Arc::new(Semaphore::new(parallel_jobs));
    let project_path = Arc::new(project_path.to_path_buf());
    let test_command = Arc::new(test_command.clone());
    let timeout_duration = Duration::from_secs(timeout_secs);

    // Per-file locks to prevent concurrent mutations on the same file
    let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));

    // Counters for progress display
    let killed = Arc::new(AtomicUsize::new(0));
    let survived = Arc::new(AtomicUsize::new(0));

    // Implements [RUNNER-RESTORE]: once a mutated file cannot be restored, the
    // tree holds a stray mutant, so no further mutant may start.
    let stopped = Arc::new(AtomicBool::new(false));

    let handles: Vec<_> = mutations
        .iter()
        .map(|mutation| {
            let mutation = mutation.clone();
            let semaphore = semaphore.clone();
            let project_path = project_path.clone();
            let test_command = test_command.clone();
            let progress = progress.clone();
            let killed = killed.clone();
            let survived = survived.clone();
            let file_locks = file_locks.clone();
            let stopped = stopped.clone();

            tokio::spawn(async move {
                let Ok(_permit) = semaphore.acquire().await else {
                    return Ok(Some(MutantTestResult {
                        mutation: mutation.clone(),
                        status: MutantStatus::Error,
                        duration: Duration::ZERO,
                        output: None,
                        error: Some("Failed to acquire semaphore".to_owned()),
                    }));
                };

                // Acquire per-file lock to prevent concurrent mutations on same file
                let file_lock = get_file_lock(&file_locks, &mutation.location.file).await;
                let _file_guard = file_lock.lock().await;

                if stopped.load(Ordering::SeqCst) {
                    return Ok(None);
                }

                let result = match test_single_mutation(
                    &project_path,
                    &test_command,
                    &mutation,
                    timeout_duration,
                )
                .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        stopped.store(true, Ordering::SeqCst);
                        return Err(error);
                    }
                };

                // Update counters and progress
                match result.status {
                    MutantStatus::Killed | MutantStatus::Timeout => {
                        killed.fetch_add(1, Ordering::SeqCst);
                    }
                    MutantStatus::Survived => {
                        survived.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }

                let k = killed.load(Ordering::SeqCst);
                let s = survived.load(Ordering::SeqCst);
                progress.set_message(format!("killed: {} survived: {}", k, s));
                progress.inc(1);

                Ok(Some(result))
            })
        })
        .collect();

    // Wait for every task, so no mutant is still running when this returns.
    let mut results = Vec::with_capacity(handles.len());
    let mut failure = None;
    for handle in handles {
        let outcome = match handle.await {
            Ok(outcome) => outcome,
            Err(join_error) => Err(join_error.into()),
        };
        if outcome.is_err() {
            stopped.store(true, Ordering::SeqCst);
        }
        match outcome {
            Ok(Some(result)) => results.push(result),
            Ok(None) => {}
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = failure {
        warn!(%error, "stopping: a mutated file could not be restored");
        return Err(error);
    }

    info!(
        killed = killed.load(Ordering::SeqCst),
        survived = survived.load(Ordering::SeqCst),
        total = results.len(),
        "mutation test run complete"
    );
    Ok(results)
}

/// Restore the guarded file, or fail with a message that names the file and
/// the mutant and says where a copy of the original content is saved.
///
/// Implements [RUNNER-RESTORE]: the copy keeps the original safe when the file
/// has no other backup, such as uncommitted changes.
fn restore_or_stop(guard: &mut FileRestoreGuard, mutation: &Mutation) -> Result<()> {
    let Err(error) = guard.restore() else {
        return Ok(());
    };
    let file_name = guard.path.file_name().unwrap_or_default().to_string_lossy();
    let backup = std::env::temp_dir()
        .join("dart_mutant")
        .join(format!("{file_name}.{}.orig", mutation.id));
    let saved = backup
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&backup, &guard.original_content));
    let copy = match saved {
        Ok(()) => format!("The original content is saved at {}.", backup.display()),
        Err(copy_error) => format!("Saving a copy of the original also failed: {copy_error}."),
    };
    anyhow::bail!(
        "Could not restore {} after mutant {} (line {}, `{}` -> `{}`): {}. \
         The file still holds this mutant; restore it before running again. {}",
        guard.path.display(),
        mutation.id,
        mutation.location.start_line,
        mutation.original,
        mutation.mutated,
        error,
        copy
    )
}

/// Test a single mutation
///
/// Returns an error only when the mutated file cannot be restored: the source
/// then still holds the mutant, and the run must stop.
async fn test_single_mutation(
    project_path: &Path,
    test_command: &TestCommand,
    mutation: &Mutation,
    timeout_duration: Duration,
) -> Result<MutantTestResult> {
    let start = Instant::now();

    // Read the original file
    let file_path = &mutation.location.file;
    debug!(
        file = %file_path.display(),
        line = mutation.location.start_line,
        operator = ?mutation.operator,
        original = %mutation.original,
        mutated = %mutation.mutated,
        "testing mutation"
    );
    let original_source = match std::fs::read_to_string(file_path) {
        Ok(s) => s,
        Err(e) => {
            warn!(file = %file_path.display(), error = %e, "failed to read file for mutation");
            return Ok(MutantTestResult {
                mutation: mutation.clone(),
                status: MutantStatus::Error,
                duration: start.elapsed(),
                output: None,
                error: Some(format!("Failed to read file: {}", e)),
            });
        }
    };

    // Apply the mutation
    let mutated_source = mutation.apply(&original_source);

    // Create RAII guard to restore file on any exit path (including panic)
    let mut restore_guard = FileRestoreGuard {
        path: file_path.clone(),
        original_content: original_source,
        restored: false,
    };

    // Write the mutated file
    if let Err(e) = std::fs::write(file_path, &mutated_source) {
        warn!(file = %file_path.display(), error = %e, "failed to write mutated file");
        // A failed write can leave the file untouched or cut it short.
        let untouched = std::fs::read_to_string(file_path)
            .is_ok_and(|now| now == restore_guard.original_content);
        if untouched {
            restore_guard.restored = true;
        } else {
            restore_or_stop(&mut restore_guard, mutation)?;
        }
        return Ok(MutantTestResult {
            mutation: mutation.clone(),
            status: MutantStatus::Error,
            duration: start.elapsed(),
            output: None,
            error: Some(format!("Failed to write mutated file: {}", e)),
        });
    }

    // Run the test command
    let test_result = test_command.run(project_path, timeout_duration).await;

    restore_or_stop(&mut restore_guard, mutation)?;

    // Interpret the result
    let (status, output, error) = match test_result {
        Ok(TestRun::Finished {
            exit_code,
            stdout,
            stderr,
        }) => {
            if exit_code == 0 {
                // Tests passed - mutation survived (bad!)
                (MutantStatus::Survived, Some(stdout), None)
            } else {
                // Tests failed - mutation killed (good!)
                (MutantStatus::Killed, Some(stdout), Some(stderr))
            }
        }
        Err(e) => (MutantStatus::Error, None, Some(e.to_string())),
        Ok(TestRun::TimedOut) => {
            // Timeout - counts as killed (infinite loop protection)
            (
                MutantStatus::Timeout,
                None,
                Some("Test timed out".to_string()),
            )
        }
    };

    let duration = start.elapsed();
    debug!(
        file = %file_path.display(),
        line = mutation.location.start_line,
        ?status,
        elapsed_ms = duration.as_millis(),
        "mutation result"
    );
    if let Some(error) = error.as_deref().filter(|_| status == MutantStatus::Error) {
        warn!(file = %file_path.display(), error, "mutation test errored");
    }

    Ok(MutantTestResult {
        mutation: mutation.clone(),
        status,
        duration,
        output,
        error,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::mutation::{MutationOperator, SourceLocation};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;

    fn create_test_mutation() -> Mutation {
        Mutation {
            id: "test".to_string(),
            location: SourceLocation {
                file: PathBuf::from("/tmp/test.dart"),
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
                byte_start: 0,
                byte_end: 1,
            },
            operator: MutationOperator::Arithmetic,
            original: "+".to_string(),
            mutated: "-".to_string(),
            description: "test".to_string(),
            replacements: vec!["-".to_string()],
            ai_suggested: false,
            ai_confidence: None,
        }
    }

    #[allow(dead_code)]
    fn create_mutation_for_file(file: &Path, id: &str) -> Mutation {
        Mutation {
            id: id.to_string(),
            location: SourceLocation {
                file: file.to_path_buf(),
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 2,
                byte_start: 0,
                byte_end: 1,
            },
            operator: MutationOperator::Arithmetic,
            original: "+".to_string(),
            mutated: "-".to_string(),
            description: format!("mutation {}", id),
            replacements: vec!["-".to_string()],
            ai_suggested: false,
            ai_confidence: None,
        }
    }

    /// Map `path` in memory, as `git diff` does, so Windows refuses to write it.
    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn map_file(path: &Path) -> (std::fs::File, memmap2::Mmap) {
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: the test only reads the mapping and nothing truncates the
        // file while it is mapped (Windows refuses that write).
        let map = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        (file, map)
    }

    #[cfg(windows)]
    #[test]
    fn restore_waits_until_a_mapped_file_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.dart");
        std::fs::write(&path, "mutated").unwrap();
        let mapped = map_file(&path);
        assert!(
            std::fs::write(&path, "probe").is_err(),
            "the mapping must block writes, or this test proves nothing"
        );

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(mapped);
        });
        let restored = restore_file(&path, "original", Duration::from_secs(5));
        releaser.join().unwrap();

        restored.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    }

    /// A test command that takes about a second, long enough to map a file.
    #[cfg(windows)]
    fn slow_command() -> TestCommand {
        TestCommand::parse("ping -n 2 127.0.0.1").unwrap()
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn run_stops_when_a_mutated_file_stays_locked() {
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join("a.dart"), dir.path().join("b.dart")];
        for file in &files {
            std::fs::write(file, "+ 1").unwrap();
        }
        let mutations: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(i, file)| create_mutation_for_file(file, &format!("mutant-{i}")))
            .collect();

        // Map whichever file gets mutated first and keep it mapped until the
        // run returns. Record whether the other file is ever mutated.
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let files = files.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                let mut held: Option<(usize, _)> = None;
                let mut other_mutated = false;
                while !done.load(Ordering::SeqCst) {
                    for (i, file) in files.iter().enumerate() {
                        // Only the full mutant counts: a read can land between
                        // the truncate and the write, or fail.
                        let mutated = std::fs::read_to_string(file).is_ok_and(|s| s == "- 1");
                        match &held {
                            None if mutated => held = Some((i, map_file(file))),
                            Some((h, _)) if *h != i && mutated => other_mutated = true,
                            _ => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                (held.map(|(i, _)| i), other_mutated)
            })
        };

        let result = run_mutation_tests(
            dir.path(),
            &slow_command(),
            &mutations,
            1,
            30,
            ProgressBar::hidden(),
        )
        .await;
        done.store(true, Ordering::SeqCst);
        let (held, other_mutated) = watcher.join().unwrap();

        let held = held.expect("the watcher never saw a mutated file");
        let message = format!("{:#}", result.expect_err("the run must stop"));
        assert!(
            message.contains(&files[held].display().to_string()),
            "the error must name the file: {message}"
        );
        assert!(
            message.contains(&format!("mutant-{held}")),
            "the error must name the mutant: {message}"
        );
        assert!(!other_mutated, "no mutant may run after the failed restore");

        let backup = message
            .split("saved at ")
            .nth(1)
            .expect("the error must say where the original is saved")
            .trim_end_matches('.');
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "+ 1");
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn mutant_that_cannot_be_written_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.dart");
        std::fs::write(&file, "+ 1").unwrap();
        let mutation = create_mutation_for_file(&file, "mutant-0");
        let mapped = map_file(&file);

        let start = Instant::now();
        let results = run_mutation_tests(
            dir.path(),
            &slow_command(),
            &[mutation],
            1,
            30,
            ProgressBar::hidden(),
        )
        .await
        .unwrap();
        let elapsed = start.elapsed();
        drop(mapped);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, MutantStatus::Error);
        assert!(
            elapsed < Duration::from_secs(2),
            "an untouched file needs no restore, yet the run took {elapsed:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "+ 1");
    }

    #[test]
    fn test_mutation_creation() {
        let mutation = create_test_mutation();
        assert_eq!(mutation.id, "test");
        assert_eq!(mutation.original, "+");
        assert_eq!(mutation.mutated, "-");
    }

    #[tokio::test]
    async fn test_file_lock_creation() {
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));
        let path = PathBuf::from("/tmp/test_file.dart");

        // Get lock for a file
        let lock1 = get_file_lock(&file_locks, &path).await;

        // Same file should return same lock
        let lock2 = get_file_lock(&file_locks, &path).await;

        // They should be the same Arc (same memory address)
        assert!(Arc::ptr_eq(&lock1, &lock2));
    }

    #[tokio::test]
    async fn test_different_files_get_different_locks() {
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));
        let path1 = PathBuf::from("/tmp/file1.dart");
        let path2 = PathBuf::from("/tmp/file2.dart");

        let lock1 = get_file_lock(&file_locks, &path1).await;
        let lock2 = get_file_lock(&file_locks, &path2).await;

        // Different files should have different locks
        assert!(!Arc::ptr_eq(&lock1, &lock2));
    }

    #[tokio::test]
    async fn test_file_lock_prevents_concurrent_access() {
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));
        let path = PathBuf::from("/tmp/concurrent_test.dart");

        // Counter to track concurrent access
        let concurrent_count = Arc::new(AtomicU32::new(0));
        let max_concurrent = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();

        // Spawn 10 tasks trying to access the same file
        for i in 0..10 {
            let file_locks = file_locks.clone();
            let path = path.clone();
            let concurrent_count = concurrent_count.clone();
            let max_concurrent = max_concurrent.clone();

            handles.push(tokio::spawn(async move {
                let file_lock = get_file_lock(&file_locks, &path).await;
                let _guard = file_lock.lock().await;

                // Increment counter (we're now accessing the "file")
                let current = concurrent_count.fetch_add(1, Ordering::SeqCst) + 1;

                // Track maximum concurrent access
                max_concurrent.fetch_max(current, Ordering::SeqCst);

                // Simulate some work
                tokio::time::sleep(Duration::from_millis(10)).await;

                // Decrement counter
                concurrent_count.fetch_sub(1, Ordering::SeqCst);

                i
            }));
        }

        // Wait for all tasks
        for handle in handles {
            handle.await.unwrap();
        }

        // Maximum concurrent access should be 1 (serialized)
        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "File lock should prevent concurrent access - max concurrent was {}",
            max_concurrent.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn test_different_files_can_be_accessed_concurrently() {
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));

        // Counter to track concurrent access
        let concurrent_count = Arc::new(AtomicU32::new(0));
        let max_concurrent = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();

        // Spawn 10 tasks accessing DIFFERENT files
        for i in 0..10 {
            let file_locks = file_locks.clone();
            let path = PathBuf::from(format!("/tmp/file_{}.dart", i));
            let concurrent_count = concurrent_count.clone();
            let max_concurrent = max_concurrent.clone();

            handles.push(tokio::spawn(async move {
                let file_lock = get_file_lock(&file_locks, &path).await;
                let _guard = file_lock.lock().await;

                // Increment counter
                let current = concurrent_count.fetch_add(1, Ordering::SeqCst) + 1;

                // Track maximum concurrent access
                max_concurrent.fetch_max(current, Ordering::SeqCst);

                // Simulate some work - long enough to overlap
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Decrement counter
                concurrent_count.fetch_sub(1, Ordering::SeqCst);

                i
            }));
        }

        // Wait for all tasks
        for handle in handles {
            handle.await.unwrap();
        }

        // Multiple files should be accessed concurrently
        assert!(
            max_concurrent.load(Ordering::SeqCst) > 1,
            "Different files should allow concurrent access - max concurrent was {}",
            max_concurrent.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn test_mixed_file_access_pattern() {
        // Test a realistic pattern: some mutations on same file, some on different files
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));

        let file_a = PathBuf::from("/tmp/file_a.dart");
        let file_b = PathBuf::from("/tmp/file_b.dart");

        let file_a_concurrent = Arc::new(AtomicU32::new(0));
        let file_a_max = Arc::new(AtomicU32::new(0));
        let file_b_concurrent = Arc::new(AtomicU32::new(0));
        let file_b_max = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();

        // 5 tasks for file A
        for i in 0..5 {
            let file_locks = file_locks.clone();
            let path = file_a.clone();
            let concurrent = file_a_concurrent.clone();
            let max = file_a_max.clone();

            handles.push(tokio::spawn(async move {
                let file_lock = get_file_lock(&file_locks, &path).await;
                let _guard = file_lock.lock().await;

                let current = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                max.fetch_max(current, Ordering::SeqCst);

                tokio::time::sleep(Duration::from_millis(20)).await;

                concurrent.fetch_sub(1, Ordering::SeqCst);
                format!("A-{}", i)
            }));
        }

        // 5 tasks for file B
        for i in 0..5 {
            let file_locks = file_locks.clone();
            let path = file_b.clone();
            let concurrent = file_b_concurrent.clone();
            let max = file_b_max.clone();

            handles.push(tokio::spawn(async move {
                let file_lock = get_file_lock(&file_locks, &path).await;
                let _guard = file_lock.lock().await;

                let current = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                max.fetch_max(current, Ordering::SeqCst);

                tokio::time::sleep(Duration::from_millis(20)).await;

                concurrent.fetch_sub(1, Ordering::SeqCst);
                format!("B-{}", i)
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // Each file should only have 1 concurrent access
        assert_eq!(
            file_a_max.load(Ordering::SeqCst),
            1,
            "File A max concurrent should be 1"
        );
        assert_eq!(
            file_b_max.load(Ordering::SeqCst),
            1,
            "File B max concurrent should be 1"
        );
    }

    #[tokio::test]
    async fn test_lock_released_after_scope() {
        let file_locks: FileLocks = Arc::new(Mutex::new(HashMap::new()));
        let path = PathBuf::from("/tmp/release_test.dart");

        // Acquire and release lock in inner scope
        {
            let file_lock = get_file_lock(&file_locks, &path).await;
            let _guard = file_lock.lock().await;
            // Lock is held here
        }
        // Lock should be released

        // Should be able to acquire immediately
        let file_lock = get_file_lock(&file_locks, &path).await;
        let guard = file_lock.try_lock();

        assert!(
            guard.is_ok(),
            "Lock should be available after previous guard dropped"
        );
    }
}
