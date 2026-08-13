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
}

#[derive(Debug, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
        let command = spec.display();
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| ProcessError::Spawn {
                command: command.clone(),
                source,
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProcessError::MissingPipe {
                command: command.clone(),
                stream: "stdout",
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProcessError::MissingPipe {
                command: command.clone(),
                stream: "stderr",
            })?;

        let stdout_handle = spawn_capture(stdout, command.clone(), "stdout", spec.stdout_capture);
        let stderr_handle =
            spawn_capture(stderr, command.clone(), "stderr", StdoutCapture::Bounded);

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
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureResult {
    pub bytes: Vec<u8>,
    pub truncated: bool,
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
        CommandOutput, CommandRunner, CommandSpec, MAX_CAPTURE_BYTES, StdoutCapture, SystemRunner,
        read_capture, truncate_capture,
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
