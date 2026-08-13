use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;

use thiserror::Error;

pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StdoutCapture {
    #[default]
    Bounded,
    Full,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<OsString, OsString>,
    pub stdout_capture: StdoutCapture,
}

impl CommandSpec {
    pub fn display(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.to_string_lossy().into_owned());
        parts.extend(
            self.args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        parts.join(" ")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    pub fn diagnostic_stdout(&self) -> String {
        render_diagnostic(&self.stdout, self.stdout_truncated)
    }

    pub fn diagnostic_stderr(&self) -> String {
        render_diagnostic(&self.stderr, self.stderr_truncated)
    }
}

pub trait CommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError>;

    /// Like `run`, but kills the process and returns `ProcessError::TimedOut`
    /// if it hasn't exited within `timeout`. The default implementation just
    /// delegates to `run` with no enforcement -- fakes and other test
    /// doubles never spawn a real process, so they can't hang, and inherit
    /// this without needing any changes. Only `SystemRunner` overrides it.
    ///
    /// Exists for callers where an unbounded process run is a real
    /// operational risk, not merely inconvenient: mutation testing
    /// deliberately runs code with small, arbitrary source-level changes,
    /// and a mutation that turns a loop's exit condition into `true` (or
    /// similar) can turn a previously fast, terminating test into one that
    /// spins forever. Without a bound, one such mutant would hang the whole
    /// `mutate` run indefinitely with no way to recover short of killing the
    /// process by hand.
    fn run_with_timeout(
        &self,
        spec: &CommandSpec,
        timeout: std::time::Duration,
    ) -> Result<CommandOutput, ProcessError> {
        let _ = timeout;
        self.run(spec)
    }
}

#[derive(Debug, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
        let command = spec.display();
        let (mut child, stdout_handle, stderr_handle) = spawn_with_captures(spec, &command)?;

        let status = child.wait().map_err(|source| ProcessError::Wait {
            command: command.clone(),
            source,
        })?;

        let stdout = join_capture(stdout_handle, command.clone(), "stdout")?;
        let stderr = join_capture(stderr_handle, command, "stderr")?;

        Ok(CommandOutput {
            status: status.code().unwrap_or(-1),
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        })
    }

    fn run_with_timeout(
        &self,
        spec: &CommandSpec,
        timeout: std::time::Duration,
    ) -> Result<CommandOutput, ProcessError> {
        let command = spec.display();
        let (mut child, stdout_handle, stderr_handle) = spawn_with_captures(spec, &command)?;

        // Instant::add panics on overflow, and this is a public trait method
        // a future caller could reach with an unreasonably large timeout.
        // Clamping to a day is generous for anything this method is actually
        // for (bounding a single subprocess call) and is small enough that
        // adding it to `Instant::now()` cannot itself overflow.
        let clamped_timeout = timeout.min(std::time::Duration::from_secs(24 * 60 * 60));
        let deadline = std::time::Instant::now() + clamped_timeout;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|source| ProcessError::Wait {
                command: command.clone(),
                source,
            })? {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                // Best-effort: the process may have exited in the instant
                // between the check above and here, in which case `kill`
                // harmlessly errors (already exited) and `wait` reaps it
                // normally. Either way this returns rather than blocking
                // further -- the capture threads are left unjoined; they
                // finish on their own once the child's pipes close and are
                // not needed for a timeout's error output.
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProcessError::TimedOut { command, timeout });
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };

        let stdout = join_capture(stdout_handle, command.clone(), "stdout")?;
        let stderr = join_capture(stderr_handle, command, "stderr")?;

        Ok(CommandOutput {
            status: status.code().unwrap_or(-1),
            stdout: stdout.bytes,
            stderr: stderr.bytes,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        })
    }
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("failed to spawn `{command}`: {source}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed while waiting for `{command}`: {source}")]
    Wait {
        command: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed while reading {stream} from `{command}`: {source}")]
    Capture {
        command: String,
        stream: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("`{command}` did not expose a piped {stream} stream")]
    MissingPipe {
        command: String,
        stream: &'static str,
    },
    #[error("`{command}` did not finish within {timeout:?} and was killed")]
    TimedOut {
        command: String,
        timeout: std::time::Duration,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureResult {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

type CaptureHandle = thread::JoinHandle<Result<CaptureResult, ProcessError>>;

/// Spawns `spec` with piped stdout/stderr and starts their capture threads,
/// shared by `run` and `run_with_timeout` (which differ only in how they
/// wait for the child to exit).
fn spawn_with_captures(
    spec: &CommandSpec,
    command: &str,
) -> Result<(std::process::Child, CaptureHandle, CaptureHandle), ProcessError> {
    let mut child = Command::new(&spec.program)
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .envs(spec.env.iter())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| ProcessError::Spawn {
            command: command.to_owned(),
            source,
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProcessError::MissingPipe {
            command: command.to_owned(),
            stream: "stdout",
        })?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProcessError::MissingPipe {
            command: command.to_owned(),
            stream: "stderr",
        })?;

    let stdout_handle = spawn_capture(stdout, command.to_owned(), "stdout", spec.stdout_capture);
    let stderr_handle = spawn_capture(stderr, command.to_owned(), "stderr", StdoutCapture::Bounded);

    Ok((child, stdout_handle, stderr_handle))
}

fn spawn_capture<R>(
    reader: R,
    command: String,
    stream: &'static str,
    capture: StdoutCapture,
) -> thread::JoinHandle<Result<CaptureResult, ProcessError>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || read_capture(reader, command, stream, capture))
}

fn join_capture(
    handle: thread::JoinHandle<Result<CaptureResult, ProcessError>>,
    command: String,
    stream: &'static str,
) -> Result<CaptureResult, ProcessError> {
    handle.join().map_err(|_| ProcessError::Capture {
        command,
        stream,
        source: std::io::Error::other("capture thread panicked"),
    })?
}

fn read_capture<R: Read>(
    mut reader: R,
    command: String,
    stream: &'static str,
    capture: StdoutCapture,
) -> Result<CaptureResult, ProcessError> {
    if capture == StdoutCapture::Full {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|source| ProcessError::Capture {
                command,
                stream,
                source,
            })?;
        return Ok(CaptureResult {
            bytes,
            truncated: false,
        });
    }

    let mut capture = CaptureBuffer::new(MAX_CAPTURE_BYTES);
    let mut chunk = [0_u8; 8192];

    loop {
        let read = reader
            .read(&mut chunk)
            .map_err(|source| ProcessError::Capture {
                command: command.clone(),
                stream,
                source,
            })?;
        if read == 0 {
            break;
        }
        capture.push_bytes(&chunk[..read]);
    }

    Ok(capture.finish())
}

struct CaptureBuffer {
    limit: usize,
    head_keep: usize,
    tail_keep: usize,
    total: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
}

impl CaptureBuffer {
    fn new(limit: usize) -> Self {
        let head_keep = limit / 2;
        let tail_keep = limit.saturating_sub(head_keep);
        Self {
            limit,
            head_keep,
            tail_keep,
            total: 0,
            head: Vec::with_capacity(head_keep),
            tail: VecDeque::with_capacity(tail_keep),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push_byte(byte);
        }
    }

    fn push_byte(&mut self, byte: u8) {
        self.total += 1;

        if self.limit == 0 {
            return;
        }

        if self.head.len() < self.head_keep {
            self.head.push(byte);
            return;
        }

        self.tail.push_back(byte);
        let max_tail = if self.total > self.limit {
            self.tail_keep
        } else {
            self.limit.saturating_sub(self.head.len())
        };
        while self.tail.len() > max_tail {
            self.tail.pop_front();
        }
    }

    fn finish(self) -> CaptureResult {
        let mut bytes = self.head;
        bytes.extend(self.tail);
        CaptureResult {
            bytes,
            truncated: self.total > self.limit,
        }
    }
}

pub fn truncate_capture(input: Vec<u8>, limit: usize) -> CaptureResult {
    let mut capture = CaptureBuffer::new(limit);
    capture.push_bytes(&input);
    capture.finish()
}

fn render_diagnostic(input: &[u8], already_truncated: bool) -> String {
    let capture = truncate_capture(input.to_vec(), MAX_CAPTURE_BYTES);
    let mut rendered = String::from_utf8_lossy(&capture.bytes).into_owned();
    if already_truncated || capture.truncated {
        rendered.push_str("\n<truncated>");
    }
    rendered
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io::Cursor;

    use tempfile::tempdir;

    use super::{
        CommandOutput, CommandRunner, CommandSpec, MAX_CAPTURE_BYTES, ProcessError, StdoutCapture,
        SystemRunner, read_capture, truncate_capture,
    };

    #[test]
    fn truncate_capture_keeps_full_small_output() {
        let original = b"hello world".to_vec();
        let capture = truncate_capture(original.clone(), 32);

        assert_eq!(capture.bytes, original);
        assert!(!capture.truncated);
    }

    #[test]
    fn truncate_capture_keeps_balanced_head_and_tail_when_needed() {
        let input: Vec<u8> = (0..16).collect();
        let capture = truncate_capture(input, 10);

        assert_eq!(capture.bytes, vec![0, 1, 2, 3, 4, 11, 12, 13, 14, 15]);
        assert!(capture.truncated);
    }

    #[test]
    fn truncate_capture_uses_documented_default_limit() {
        assert_eq!(MAX_CAPTURE_BYTES, 1024 * 1024);
    }

    #[test]
    fn full_stdout_capture_keeps_parser_payload_beyond_diagnostic_limit() {
        let mut input = vec![b'x'; MAX_CAPTURE_BYTES + 4096];
        input.extend_from_slice(b"parser-tail");

        let capture = read_capture(
            Cursor::new(input.clone()),
            "fixture".to_owned(),
            "stdout",
            StdoutCapture::Full,
        )
        .unwrap();

        assert_eq!(capture.bytes, input);
        assert!(!capture.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn system_runner_keeps_full_stdout_beyond_diagnostic_limit() {
        let temp = tempdir().unwrap();
        let output = SystemRunner
            .run(&CommandSpec {
                program: OsString::from("dd"),
                args: ["if=/dev/zero", "bs=1049600", "count=1"]
                    .into_iter()
                    .map(OsString::from)
                    .collect(),
                cwd: temp.path().to_path_buf(),
                env: BTreeMap::new(),
                stdout_capture: StdoutCapture::Full,
            })
            .unwrap();

        assert!(output.success());
        assert_eq!(output.stdout.len(), 1_049_600);
        assert!(!output.stdout_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_kills_a_process_that_outlives_the_deadline() {
        let temp = tempdir().unwrap();
        let started = std::time::Instant::now();

        let error = SystemRunner
            .run_with_timeout(
                &CommandSpec {
                    program: OsString::from("sleep"),
                    args: vec![OsString::from("30")],
                    cwd: temp.path().to_path_buf(),
                    env: BTreeMap::new(),
                    stdout_capture: StdoutCapture::Bounded,
                },
                std::time::Duration::from_millis(200),
            )
            .unwrap_err();

        assert!(
            matches!(error, ProcessError::TimedOut { .. }),
            "expected TimedOut, got {error:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "run_with_timeout must return promptly after the deadline, not wait out the full \
             sleep: took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_returns_the_real_output_when_the_process_finishes_in_time() {
        let temp = tempdir().unwrap();

        let output = SystemRunner
            .run_with_timeout(
                &CommandSpec {
                    program: OsString::from("echo"),
                    args: vec![OsString::from("hi")],
                    cwd: temp.path().to_path_buf(),
                    env: BTreeMap::new(),
                    stdout_capture: StdoutCapture::Bounded,
                },
                std::time::Duration::from_secs(30),
            )
            .unwrap();

        assert!(output.success());
        assert_eq!(output.stdout, b"hi\n");
    }

    #[test]
    fn run_with_timeout_defaults_to_run_for_runners_that_do_not_override_it() {
        struct AlwaysSucceeds;
        impl CommandRunner for AlwaysSucceeds {
            fn run(&self, _spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
                Ok(CommandOutput {
                    status: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                })
            }
        }

        let output = AlwaysSucceeds
            .run_with_timeout(
                &CommandSpec {
                    program: OsString::from("irrelevant"),
                    args: Vec::new(),
                    cwd: std::path::PathBuf::from("."),
                    env: BTreeMap::new(),
                    stdout_capture: StdoutCapture::Bounded,
                },
                std::time::Duration::from_secs(1),
            )
            .unwrap();

        assert!(output.success());
    }

    #[test]
    fn full_stdout_is_still_bounded_when_rendered_as_a_diagnostic() {
        let output = CommandOutput {
            status: 1,
            stdout: vec![b'x'; MAX_CAPTURE_BYTES + 4096],
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        };

        let rendered = output.diagnostic_stdout();

        assert!(rendered.len() <= MAX_CAPTURE_BYTES + "\n<truncated>".len());
        assert!(rendered.ends_with("\n<truncated>"));
    }
}
