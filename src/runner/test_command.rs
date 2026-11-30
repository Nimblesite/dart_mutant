//! The test command run against the unmutated baseline and every mutant.
//!
//! Implements [RUNNER-TEST-COMMAND]: `--test-command` decides what runs, so a
//! Flutter package can use `flutter test` where the default `dart test` cannot
//! load `flutter_test`.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, info, trace, warn};

/// A parsed `--test-command`: the program to spawn and its arguments.
#[derive(Debug, Clone)]
pub struct TestCommand {
    /// The program as the user wrote it, for messages.
    name: String,
    /// The program resolved through `PATH`, or `name` when it has a path.
    program: PathBuf,
    /// The arguments passed to `program`.
    args: Vec<String>,
}

impl TestCommand {
    /// Parse a `--test-command` value and resolve its program.
    ///
    /// Whitespace separates words. Single or double quotes group a word that
    /// contains spaces. Backslashes are literal, so Windows paths need no
    /// escaping.
    pub fn parse(command: &str) -> Result<Self> {
        let mut words = split_words(command)?.into_iter();
        let name = words.next().context("--test-command is empty")?;
        let program = resolve_program(&name);
        let args: Vec<String> = words.collect();
        info!(program = %program.display(), args = args.len(), "using test command");
        debug!(?args, "test command arguments");
        Ok(Self {
            name,
            program,
            args,
        })
    }

    /// Run the command in `project_path`, giving up after `limit`.
    ///
    /// Implements [RUNNER-TIMEOUT]: when `limit` runs out, every process the
    /// command started is stopped before this returns, so no test from this
    /// run overlaps the next one.
    pub async fn run(&self, project_path: &Path, limit: Duration) -> Result<TestRun> {
        trace!(project = %project_path.display(), program = %self.name, "spawning test command");
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(project_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Its own process group, so a timeout can stop the whole tree.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to run test command `{}`", self.name))?;
        let pid = child.id();
        let stdout = read_all(child.stdout.take());
        let stderr = read_all(child.stderr.take());
        let deadline = tokio::time::Instant::now() + limit;

        let waited = tokio::time::timeout_at(deadline, child.wait()).await;
        let Ok(status) = waited else {
            debug!(program = %self.name, "test command timed out, stopping it");
            kill_tree(pid, &mut child).await;
            stdout.abort();
            stderr.abort();
            return Ok(TestRun::TimedOut);
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                kill_tree(pid, &mut child).await;
                stdout.abort();
                stderr.abort();
                return Err(error)
                    .with_context(|| format!("Failed to wait for test command `{}`", self.name));
            }
        };
        // A background process can keep the pipes open after the command
        // exits, so the output is read only until the same deadline.
        let (stdout, stdout_cut) = collect(stdout, deadline).await;
        let (stderr, stderr_cut) = collect(stderr, deadline).await;
        if stdout_cut || stderr_cut {
            debug!(program = %self.name, "test command left processes holding its output");
            kill_tree(pid, &mut child).await;
        }
        let run = TestRun::Finished {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        };
        Ok(run)
    }
}

/// What a test command did.
#[derive(Debug)]
pub enum TestRun {
    /// The command exited on its own.
    Finished {
        /// The exit code, or -1 when the process had none.
        exit_code: i32,
        /// Everything the command wrote to stdout.
        stdout: String,
        /// Everything the command wrote to stderr.
        stderr: String,
    },
    /// The command ran past the limit and was stopped.
    TimedOut,
}

/// Force-stop `child` and every process it started, then reap it.
///
/// `flutter test` runs as a tree (`flutter.bat`, the Flutter tool, the test
/// engine), and killing only the root leaves the rest running. Windows uses
/// `taskkill /T`; Unix kills the process group the child leads.
async fn kill_tree(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid {
        #[cfg(windows)]
        let stopped = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .output()
            .await;
        #[cfg(not(windows))]
        let stopped = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .output()
            .await;
        if let Err(error) = stopped {
            warn!(pid, %error, "could not stop the test process tree");
        }
    }
    if let Err(error) = child.kill().await {
        debug!(%error, "test process already gone");
    }
}

/// Wait for a pipe reader until `deadline`. Returns the text and whether the
/// deadline cut it short.
async fn collect(
    mut reader: tokio::task::JoinHandle<String>,
    deadline: tokio::time::Instant,
) -> (String, bool) {
    let read = tokio::time::timeout_at(deadline, &mut reader).await;
    if let Ok(text) = read {
        (text.unwrap_or_default(), false)
    } else {
        reader.abort();
        (String::new(), true)
    }
}

/// Read a child's pipe to the end in the background.
fn read_all<R>(pipe: Option<R>) -> tokio::task::JoinHandle<String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut bytes)
                .await
                .ok();
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Resolve a bare program name through `PATH` (and `PATHEXT` on Windows, so
/// `flutter` finds `flutter.bat`). A name with a path separator is used as is.
fn resolve_program(name: &str) -> PathBuf {
    if name.contains(std::path::is_separator) {
        return PathBuf::from(name);
    }
    which::which(name).unwrap_or_else(|error| {
        debug!(program = name, %error, "program not found on PATH; spawning by name");
        PathBuf::from(name)
    })
}

/// Split a command line into words. Quotes group words; nothing is escaped.
fn split_words(command: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    for c in command.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.get_or_insert_with(String::new).push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            None if c.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_with(String::new).push(c),
        }
    }
    anyhow::ensure!(
        quote.is_none(),
        "--test-command has an unclosed quote: {command}"
    );
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn quoted_words_keep_their_spaces() {
        let words = split_words(r#"flutter test --plain-name "adds two numbers""#).unwrap();

        assert_eq!(
            words,
            ["flutter", "test", "--plain-name", "adds two numbers"]
        );
    }

    #[test]
    fn backslashes_in_windows_paths_stay_literal() {
        let words = split_words(r"C:\fvm\versions\3.50.1\bin\flutter.bat test").unwrap();

        assert_eq!(words, [r"C:\fvm\versions\3.50.1\bin\flutter.bat", "test"]);
    }

    #[test]
    fn unclosed_quote_is_rejected() {
        assert!(split_words(r#"flutter test --name "half"#).is_err());
    }

    /// A command whose grandchild writes `marker` after about two seconds.
    fn command_with_slow_grandchild() -> TestCommand {
        #[cfg(windows)]
        let line = r#"cmd /c cmd /c "ping -n 3 127.0.0.1 >nul & echo done> marker""#;
        #[cfg(not(windows))]
        let line = r#"sh -c "sh -c 'sleep 2; touch marker' & wait""#;
        TestCommand::parse(line).unwrap()
    }

    #[tokio::test]
    async fn finished_command_reports_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let command = command_with_slow_grandchild();

        let run = command
            .run(dir.path(), Duration::from_secs(30))
            .await
            .unwrap();

        assert!(matches!(run, TestRun::Finished { exit_code: 0, .. }));
        assert!(dir.path().join("marker").exists());
    }

    #[tokio::test]
    async fn background_child_holding_the_output_does_not_hang_the_run() {
        let dir = tempfile::tempdir().unwrap();
        // The root exits at once and leaves a 5 second child on its stdout.
        #[cfg(windows)]
        let line = "cmd /c start /b ping -n 6 127.0.0.1";
        #[cfg(not(windows))]
        let line = r#"sh -c "sleep 5 &""#;
        let command = TestCommand::parse(line).unwrap();

        let start = std::time::Instant::now();
        let run = command
            .run(dir.path(), Duration::from_secs(1))
            .await
            .unwrap();

        assert!(
            start.elapsed() < Duration::from_secs(3),
            "the run waited {:?} for a background child",
            start.elapsed()
        );
        assert!(matches!(run, TestRun::Finished { exit_code: 0, .. }));
    }

    #[tokio::test]
    async fn timed_out_command_stops_its_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let command = command_with_slow_grandchild();

        let run = command
            .run(dir.path(), Duration::from_millis(500))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;

        assert!(matches!(run, TestRun::TimedOut));
        assert!(
            !dir.path().join("marker").exists(),
            "a grandchild kept running after the timeout"
        );
    }

    #[test]
    fn blank_command_is_rejected() {
        assert!(TestCommand::parse("   ").is_err());
    }

    #[test]
    fn program_with_a_path_is_spawned_as_written() {
        let command = TestCommand::parse("tool/run_tests.sh --fast").unwrap();

        assert_eq!(command.program, PathBuf::from("tool/run_tests.sh"));
        assert_eq!(command.args, ["--fast"]);
    }
}
