use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::HalBundle;
use pico_pipe::{PipeError, PipePool, PipeReadEnd, PipeWriteEnd};
use pico_vfs::{DevContext, FileHandle, MountFs, Vfs, VfsError};

use crate::ast::{ParseError, TextSpan, MAX_ARGS, MAX_ASSIGNS};
use crate::env::EnvTable;

/// Maximum concurrent foreground/background jobs tracked in [`crate::JobTable`].
pub const MAX_JOBS: usize = 6;

/// Maximum captured stdout byte buffer for one `$(...)` substitution.
pub const MAX_CAPTURE_BYTES: usize = 256;

/// Maximum nesting depth for `$(...)` command substitutions.
pub const MAX_SUBST_DEPTH: usize = 2;

/// Maximum expanded text arena per command stage.
pub const MAX_EXPANDED_BUF: usize = 384;

/// Maximum job command summary string length stored in [`JobSummary`].
pub const MAX_JOB_CMD_LEN: usize = 64;

/// Errors returned by shell parsing, expansion, VFS redirection, and job control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellError {
    Parse(ParseError),
    Vfs(VfsError),
    Pipe(PipeError),
    CommandNotFound,
    JobTableFull,
    EnvFull,
    SubstDepthExceeded,
    CapacityExceeded,
    Interrupted,
}

impl From<ParseError> for ShellError {
    fn from(value: ParseError) -> Self {
        Self::Parse(value)
    }
}

impl From<VfsError> for ShellError {
    fn from(value: VfsError) -> Self {
        Self::Vfs(value)
    }
}

impl From<PipeError> for ShellError {
    fn from(value: PipeError) -> Self {
        Self::Pipe(value)
    }
}

impl ShellError {
    /// Returns a concise ASCII diagnostic label suitable for TTY output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Parse(e) => e.as_str(),
            Self::Vfs(e) => e.as_str(),
            Self::Pipe(PipeError::PoolExhausted) => "pipe pool exhausted",
            Self::Pipe(PipeError::BrokenPipe) => "broken pipe",
            Self::CommandNotFound => "command not found",
            Self::JobTableFull => "job table full",
            Self::EnvFull => "environment table full",
            Self::SubstDepthExceeded => "command substitution depth exceeded",
            Self::CapacityExceeded => "shell capacity exceeded",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Expanded command arguments, leading assignments, and redirection targets.
#[derive(Clone)]
pub struct ExpandedCommand {
    buf: [u8; MAX_EXPANDED_BUF],
    buf_len: usize,
    assign_names: [TextSpan; MAX_ASSIGNS],
    assign_vals: [TextSpan; MAX_ASSIGNS],
    assign_count: usize,
    arg_spans: [TextSpan; MAX_ARGS],
    argc: usize,
    stdin: Option<TextSpan>,
    stdout: Option<(TextSpan, bool)>,
}

impl Default for ExpandedCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl ExpandedCommand {
    /// Creates an empty expanded command container.
    pub const fn new() -> Self {
        let zero = TextSpan { start: 0, len: 0 };
        Self {
            buf: [0; MAX_EXPANDED_BUF],
            buf_len: 0,
            assign_names: [zero; MAX_ASSIGNS],
            assign_vals: [zero; MAX_ASSIGNS],
            assign_count: 0,
            arg_spans: [zero; MAX_ARGS],
            argc: 0,
            stdin: None,
            stdout: None,
        }
    }

    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Result<TextSpan, ShellError> {
        let end = self.buf_len + bytes.len();
        if end > MAX_EXPANDED_BUF {
            return Err(ShellError::CapacityExceeded);
        }
        let start = self.buf_len;
        for (dst, &src) in self.buf.iter_mut().skip(start).zip(bytes.iter()) {
            *dst = src;
        }
        self.buf_len = end;
        Ok(TextSpan {
            start: start as u16,
            len: bytes.len() as u16,
        })
    }

    pub(crate) fn push_assign(&mut self, name: TextSpan, val: TextSpan) {
        for (idx, (n_slot, v_slot)) in self
            .assign_names
            .iter_mut()
            .zip(self.assign_vals.iter_mut())
            .enumerate()
        {
            if idx == self.assign_count {
                *n_slot = name;
                *v_slot = val;
            }
        }
        self.assign_count += 1;
    }

    pub(crate) fn push_arg(&mut self, span: TextSpan) {
        for (idx, slot) in self.arg_spans.iter_mut().enumerate() {
            if idx == self.argc {
                *slot = span;
            }
        }
        self.argc += 1;
    }

    pub(crate) fn set_stdin(&mut self, span: TextSpan) {
        self.stdin = Some(span);
    }

    pub(crate) fn set_stdout(&mut self, span: TextSpan, append: bool) {
        self.stdout = Some((span, append));
    }

    fn span_str(&self, span: TextSpan) -> &str {
        let start = usize::from(span.start);
        let end = start + usize::from(span.len);
        let slice = self.buf.get(start..end).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    /// Returns the number of expanded arguments (including `argv[0]`).
    pub fn argc(&self) -> usize {
        self.argc
    }

    /// Returns argument `index` if in range `0..self.argc()`.
    pub fn arg(&self, index: usize) -> Option<&str> {
        if index >= self.argc {
            return None;
        }
        let [first, ..] = &self.arg_spans;
        let span = *self.arg_spans.get(index).unwrap_or(first);
        Some(self.span_str(span))
    }

    /// Returns `argv[0]`, the command name, if present.
    pub fn name(&self) -> Option<&str> {
        self.arg(0)
    }

    /// Returns the number of leading `KEY=VAL` assignments.
    pub fn assign_count(&self) -> usize {
        self.assign_count
    }

    /// Returns `(name, value)` for assignment `index` if present.
    pub fn assign(&self, index: usize) -> Option<(&str, &str)> {
        if index >= self.assign_count {
            return None;
        }
        let [first_n, ..] = &self.assign_names;
        let [first_v, ..] = &self.assign_vals;
        let name = *self.assign_names.get(index).unwrap_or(first_n);
        let val = *self.assign_vals.get(index).unwrap_or(first_v);
        Some((self.span_str(name), self.span_str(val)))
    }

    /// Returns the expanded stdin redirection path (`< file`), if any.
    pub fn stdin(&self) -> Option<&str> {
        self.stdin.map(|s| self.span_str(s))
    }

    /// Returns the expanded stdout redirection `(path, append)`, if any.
    pub fn stdout(&self) -> Option<(&str, bool)> {
        self.stdout.map(|(s, append)| (self.span_str(s), append))
    }
}

/// Non-blocking stdout sink implemented by TTY consoles, test harnesses, and [`CaptureSink`].
pub trait OutputSink {
    fn poll_write(&mut self, data: &[u8], cx: &mut Context<'_>) -> Poll<Result<usize, ShellError>>;
}

/// Bounded in-memory sink capturing stdout during `$(...)` command substitution.
pub struct CaptureSink {
    buf: [u8; MAX_CAPTURE_BYTES],
    len: usize,
    truncated: bool,
}

impl Default for CaptureSink {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureSink {
    /// Creates an empty 256-byte stdout capture buffer.
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_CAPTURE_BYTES],
            len: 0,
            truncated: false,
        }
    }

    /// Returns all captured bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or(&[])
    }

    /// Returns the captured UTF-8 string (losslessly returning `""` on invalid UTF-8).
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    /// Returns the captured string with trailing newlines (`\r` / `\n`) stripped.
    pub fn trimmed_str(&self) -> &str {
        self.as_str().trim_end_matches(['\r', '\n'])
    }

    /// Returns true if stdout exceeded [`MAX_CAPTURE_BYTES`] and trailing bytes were dropped.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
}

impl OutputSink for CaptureSink {
    fn poll_write(
        &mut self,
        data: &[u8],
        _cx: &mut Context<'_>,
    ) -> Poll<Result<usize, ShellError>> {
        let free = MAX_CAPTURE_BYTES - self.len;
        let copy_len = data.len().min(free);
        if copy_len < data.len() {
            self.truncated = true;
        }
        for (dst, &src) in self
            .buf
            .iter_mut()
            .skip(self.len)
            .zip(data.iter())
            .take(copy_len)
        {
            *dst = src;
        }
        self.len += copy_len;
        Poll::Ready(Ok(data.len()))
    }
}

/// Read-only snapshot of an active shell job exposed to the `jobs` and `kill` tools.
#[derive(Clone, Copy)]
pub struct JobSummary {
    pub id: u8,
    pub background: bool,
    pub stage_count: u8,
    pub(crate) label: [u8; MAX_JOB_CMD_LEN],
    pub(crate) label_len: usize,
}

impl JobSummary {
    pub(crate) fn from_raw(id: u8, background: bool, stage_count: u8, cmd_text: &str) -> Self {
        let mut label = [0u8; MAX_JOB_CMD_LEN];
        let copy_len = cmd_text.len().min(MAX_JOB_CMD_LEN);
        for (dst, &src) in label
            .iter_mut()
            .zip(cmd_text.as_bytes().iter())
            .take(copy_len)
        {
            *dst = src;
        }
        Self {
            id,
            background,
            stage_count,
            label,
            label_len: copy_len,
        }
    }

    /// Returns the truncated command label of this job.
    pub fn label_str(&self) -> &str {
        let slice = self.label.get(..self.label_len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }
}

/// Input endpoint bound to one pipeline stage.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StageInput {
    Null,
    Pipe(PipeReadEnd),
    File(FileHandle),
}

/// Output endpoint bound to one pipeline stage.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StageOutput {
    Null,
    Pipe(PipeWriteEnd),
    File(FileHandle),
    Console,
}

/// Stdin/stdout endpoints owned by a running pipeline stage.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StageIo {
    pub input: StageInput,
    pub output: StageOutput,
}

impl StageIo {
    /// Creates an I/O bundle with null input and the specified output.
    pub const fn new(input: StageInput, output: StageOutput) -> Self {
        Self { input, output }
    }

    /// Polls a non-blocking read from the stage's stdin endpoint.
    pub fn poll_read<H: HalBundle>(
        &mut self,
        env: &mut ExecEnv<'_, '_, '_, H>,
        dst: &mut [u8],
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, ShellError>> {
        match self.input {
            StageInput::Null => Poll::Ready(Ok(0)),
            StageInput::Pipe(end) => {
                let Poll::Ready(n) = env.pipes.poll_read_end(end, dst, cx) else {
                    return Poll::Pending;
                };
                Poll::Ready(Ok(n))
            }
            StageInput::File(fh) => {
                match env.vfs.poll_read(fh, dst, env.etc.as_deref(), env.dev, cx) {
                    Poll::Ready(res) => Poll::Ready(res.map_err(ShellError::Vfs)),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    /// Polls a non-blocking write to the stage's stdout endpoint.
    pub fn poll_write<H: HalBundle>(
        &mut self,
        env: &mut ExecEnv<'_, '_, '_, H>,
        src: &[u8],
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, ShellError>> {
        match self.output {
            StageOutput::Null => Poll::Ready(Ok(src.len())),
            StageOutput::Pipe(end) => match env.pipes.poll_write_end(end, src, cx) {
                Poll::Ready(res) => Poll::Ready(res.map_err(ShellError::Pipe)),
                Poll::Pending => Poll::Pending,
            },
            StageOutput::File(fh) => env
                .vfs
                .poll_write(fh, src, env.etc.as_deref_mut(), env.dev, cx)
                .map(|res| res.map_err(ShellError::Vfs)),
            StageOutput::Console => env.console_out.poll_write(src, cx),
        }
    }

    /// Writes error text to the active console output sink (bypassing pipeline stdout).
    pub fn write_err<H: HalBundle>(
        &self,
        env: &mut ExecEnv<'_, '_, '_, H>,
        msg: &[u8],
        cx: &mut Context<'_>,
    ) {
        let _ = env.console_out.poll_write(msg, cx);
    }

    /// Closes any owned pipe ends or open VFS file handles (idempotent).
    pub fn close_handles(&mut self, vfs: &mut Vfs, pipes: &PipePool) {
        let prev_in = self.input;
        self.input = StageInput::Null;
        match prev_in {
            StageInput::Null => {}
            StageInput::Pipe(end) => pipes.close_read_end(end),
            StageInput::File(fh) => {
                let _ = vfs.close(fh);
            }
        }

        let prev_out = self.output;
        self.output = StageOutput::Null;
        match prev_out {
            StageOutput::Null | StageOutput::Console => {}
            StageOutput::Pipe(end) => pipes.close_write_end(end),
            StageOutput::File(fh) => {
                let _ = vfs.close(fh);
            }
        }
    }
}

/// Shared execution context passed to every pipeline stage poll.
pub struct ExecEnv<'a, 'd, 'm, H: HalBundle> {
    pub vfs: &'a mut Vfs,
    pub etc: Option<&'a mut (dyn MountFs + 'm)>,
    pub dev: &'a mut DevContext<'d, H>,
    pub pipes: &'a PipePool,
    pub env: &'a mut EnvTable,
    pub console_out: &'a mut dyn OutputSink,
    pub jobs_snapshot: &'a [Option<JobSummary>; MAX_JOBS],
    pub kill_request: &'a mut Option<u8>,
}

/// Asynchronous runnable pipeline stage task.
pub trait StageTask<H: HalBundle> {
    fn poll_step(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8>;

    fn on_cancel(&mut self, vfs: &mut Vfs, timers: &TimerQueue);
}

/// Factory instantiating concrete [`StageTask`] values from expanded shell commands.
pub trait CommandFactory<H: HalBundle> {
    type Task: StageTask<H>;

    fn create(&self, cmd: &ExpandedCommand) -> Result<Self::Task, ShellError>;
}
