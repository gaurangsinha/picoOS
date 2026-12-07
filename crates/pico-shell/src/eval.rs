use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::{FlashDevice, HalBundle};
use pico_pipe::{PipePool, PipeReadEnd};
use pico_vfs::{DevContext, FileHandle, MountFs, OpenFlags, Vfs, VfsError, MAX_PATH_LEN};

use crate::ast::{
    CommandSpec, Connector, ParseError, ParsedLine, PipelineSpec, TextSpan, WordPartKind, WordRef,
    MAX_PIPELINE_STAGES,
};
use crate::env::EnvTable;
use crate::io::{
    CaptureSink, CommandFactory, ExpandedCommand, OutputSink, ShellError, StageInput, StageIo,
    StageOutput, StageTask, MAX_CAPTURE_BYTES, MAX_EXPANDED_BUF, MAX_JOB_CMD_LEN,
};
use crate::jobs::{reborrow_etc, JobTable, PipelineRun, StageEntry};
use crate::parser::parse_line;
use crate::script::{ScriptLine, ScriptState};

/// Outcome of one non-blocking [`Shell::poll`] step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellPoll {
    Idle,
    Pending,
    Completed(u8),
}

#[derive(Clone, Copy)]
struct StageRedir {
    has_stdin: bool,
    stdin_buf: [u8; MAX_PATH_LEN],
    stdin_len: usize,
    has_stdout: bool,
    stdout_append: bool,
    stdout_buf: [u8; MAX_PATH_LEN],
    stdout_len: usize,
}

impl StageRedir {
    fn stdin_str(&self) -> Option<&str> {
        if !self.has_stdin {
            return None;
        }
        let slice = self.stdin_buf.get(..self.stdin_len).unwrap_or(&[]);
        Some(core::str::from_utf8(slice).unwrap_or(""))
    }

    fn stdout_spec(&self) -> Option<(&str, bool)> {
        if !self.has_stdout {
            return None;
        }
        let slice = self.stdout_buf.get(..self.stdout_len).unwrap_or(&[]);
        let path = core::str::from_utf8(slice).unwrap_or("");
        Some((path, self.stdout_append))
    }

    fn set_stdin(&mut self, path: &str) -> Result<(), ShellError> {
        if path.len() > MAX_PATH_LEN {
            return Err(ShellError::CapacityExceeded);
        }
        self.has_stdin = true;
        self.stdin_len = path.len();
        copy_bytes_into(&mut self.stdin_buf, path.as_bytes());
        Ok(())
    }

    fn set_stdout(&mut self, path: &str, append: bool) -> Result<(), ShellError> {
        if path.len() > MAX_PATH_LEN {
            return Err(ShellError::CapacityExceeded);
        }
        self.has_stdout = true;
        self.stdout_append = append;
        self.stdout_len = path.len();
        copy_bytes_into(&mut self.stdout_buf, path.as_bytes());
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    Assign(usize),
    Arg(usize),
    Stdin,
    Stdout(bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FramePhase {
    Expanding,
    WaitingPipeline,
}

struct EvalFrame<T> {
    line: ParsedLine,
    item_idx: usize,
    last_status: u8,
    phase: FramePhase,
    stage_idx: usize,
    field: Option<ActiveField>,
    part_idx: usize,
    word_buf: [u8; MAX_EXPANDED_BUF],
    word_len: usize,
    expanded_cmd: ExpandedCommand,
    built_tasks: [Option<T>; MAX_PIPELINE_STAGES],
    redirs: [StageRedir; MAX_PIPELINE_STAGES],
    sub_run: PipelineRun<T>,
    capture: CaptureSink,
}

const EMPTY_REDIR: StageRedir = StageRedir {
    has_stdin: false,
    stdin_buf: [0; MAX_PATH_LEN],
    stdin_len: 0,
    has_stdout: false,
    stdout_append: false,
    stdout_buf: [0; MAX_PATH_LEN],
    stdout_len: 0,
};

impl<T> EvalFrame<T> {
    const fn empty() -> Self {
        Self {
            line: ParsedLine::new(),
            item_idx: 0,
            last_status: 0,
            phase: FramePhase::Expanding,
            stage_idx: 0,
            field: None,
            part_idx: 0,
            word_buf: [0; MAX_EXPANDED_BUF],
            word_len: 0,
            expanded_cmd: ExpandedCommand::new(),
            built_tasks: [const { None }; MAX_PIPELINE_STAGES],
            redirs: [EMPTY_REDIR; MAX_PIPELINE_STAGES],
            sub_run: PipelineRun {
                stages: [const { None }; MAX_PIPELINE_STAGES],
                stage_count: 0,
                last_exit: 0,
            },
            capture: CaptureSink::new(),
        }
    }

    fn reset_with_line(&mut self, line: ParsedLine, last_status: u8) {
        self.line = line;
        self.item_idx = 0;
        self.last_status = last_status;
        self.phase = FramePhase::Expanding;
        self.sub_run.stage_count = 0;
        self.sub_run.last_exit = 0;
        for slot in &mut self.sub_run.stages {
            *slot = None;
        }
        self.capture = CaptureSink::new();
        self.reset_pipeline_cursors();
    }

    fn reset_pipeline_cursors(&mut self) {
        for slot in &mut self.built_tasks {
            *slot = None;
        }
        for redir in &mut self.redirs {
            redir.has_stdin = false;
            redir.stdin_len = 0;
            redir.has_stdout = false;
            redir.stdout_len = 0;
        }
        self.reset_stage_cursor(0);
    }

    fn reset_stage_cursor(&mut self, stage_idx: usize) {
        self.stage_idx = stage_idx;
        self.expanded_cmd = ExpandedCommand::new();
        self.word_len = 0;
        self.part_idx = 0;
        if self.item_idx < self.line.item_count() {
            let item = self.line.list_item_at(self.item_idx);
            let cmd = self.line.pipeline_command_at(item.pipeline, stage_idx);
            self.field = initial_field_for_cmd(&cmd);
        } else {
            self.field = None;
        }
    }

    fn push_built_task(&mut self, target_idx: usize, task: T) {
        let mut opt = Some(task);
        for (idx, slot) in self.built_tasks.iter_mut().enumerate() {
            if idx == target_idx {
                *slot = opt.take();
            }
        }
    }

    fn commit_current_word(
        &mut self,
        field: ActiveField,
        assign_name_span: TextSpan,
    ) -> Result<(), ShellError> {
        let bytes = self.word_buf.get(..self.word_len).unwrap_or(&[]);
        let val_span = self.expanded_cmd.push_bytes(bytes)?;
        match field {
            ActiveField::Assign(_) => {
                let name_bytes = self.line.span_str(assign_name_span).as_bytes();
                let name_span = self.expanded_cmd.push_bytes(name_bytes)?;
                self.expanded_cmd.push_assign(name_span, val_span);
            }
            ActiveField::Arg(_) => {
                self.expanded_cmd.push_arg(val_span);
            }
            ActiveField::Stdin => {
                let path = core::str::from_utf8(bytes).unwrap_or("");
                self.expanded_cmd.set_stdin(val_span);
                let target_idx = self.stage_idx;
                for (idx, redir) in self.redirs.iter_mut().enumerate() {
                    if idx == target_idx {
                        redir.set_stdin(path)?;
                    }
                }
            }
            ActiveField::Stdout(append) => {
                let path = core::str::from_utf8(bytes).unwrap_or("");
                self.expanded_cmd.set_stdout(val_span, append);
                let target_idx = self.stage_idx;
                for (idx, redir) in self.redirs.iter_mut().enumerate() {
                    if idx == target_idx {
                        redir.set_stdout(path, append)?;
                    }
                }
            }
        }
        self.word_len = 0;
        self.part_idx = 0;
        Ok(())
    }
}

struct ActiveEval<T> {
    root: EvalFrame<T>,
    sub1_active: bool,
    sub1: EvalFrame<T>,
    sub2_active: bool,
    sub2: EvalFrame<T>,
}

impl<T> ActiveEval<T> {
    const fn new_empty() -> Self {
        Self {
            root: EvalFrame::empty(),
            sub1_active: false,
            sub1: EvalFrame::empty(),
            sub2_active: false,
            sub2: EvalFrame::empty(),
        }
    }

    fn reset_root(&mut self, line: ParsedLine, last_status: u8) {
        self.sub1_active = false;
        self.sub2_active = false;
        self.root.reset_with_line(line, last_status);
    }

    fn cancel_all<H: HalBundle>(&mut self, vfs: &mut Vfs, pipes: &PipePool, timers: &TimerQueue)
    where
        T: StageTask<H>,
    {
        if self.sub2_active {
            self.sub2_active = false;
            cancel_frame(&mut self.sub2, vfs, pipes, timers);
        }
        if self.sub1_active {
            self.sub1_active = false;
            cancel_frame(&mut self.sub1, vfs, pipes, timers);
        }
        cancel_frame(&mut self.root, vfs, pipes, timers);
    }
}

fn cancel_frame<H: HalBundle, T: StageTask<H>>(
    frame: &mut EvalFrame<T>,
    vfs: &mut Vfs,
    pipes: &PipePool,
    timers: &TimerQueue,
) {
    frame.sub_run.cancel_all(vfs, pipes, timers);
    for slot in &mut frame.built_tasks {
        if let Some(mut task) = slot.take() {
            task.on_cancel(vfs, timers);
        }
    }
}

enum StepSignal {
    Continue,
    Pending,
    PushSub(TextSpan),
    FrameFinished(u8),
}

/// Top-level pure pipeline shell owning [`EnvTable`], 6-slot [`JobTable`], and active evaluation state.
pub struct Shell<T> {
    env: EnvTable,
    jobs: JobTable<T>,
    active_running: bool,
    active: ActiveEval<T>,
    script: Option<ScriptState>,
}

impl<T> Default for Shell<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Shell<T> {
    /// Creates an idle shell with default environment (`cwd = "/"`, `$? = 0`).
    pub const fn new() -> Self {
        Self {
            env: EnvTable::new(),
            jobs: JobTable::new(),
            active_running: false,
            active: ActiveEval::new_empty(),
            script: None,
        }
    }

    /// Returns read-only access to the shell environment table.
    pub fn env(&self) -> &EnvTable {
        &self.env
    }

    /// Returns mutable access to the shell environment table.
    pub fn env_mut(&mut self) -> &mut EnvTable {
        &mut self.env
    }

    /// Returns read-only access to the 6-slot job table.
    pub fn jobs(&self) -> &JobTable<T> {
        &self.jobs
    }

    /// Returns true if a script file (`sh` or `/etc/init.sh`) is currently running.
    pub fn is_script_running(&self) -> bool {
        self.script.is_some()
    }

    /// Returns true if a line, script, or foreground pipeline job is currently active.
    pub fn is_busy(&self) -> bool {
        let fg = self.active_running || self.script.is_some();
        fg || self.jobs.has_foreground()
    }

    /// Opens and schedules a line-by-line script file (`sh <path>` or `/etc/init.sh`).
    pub fn start_script<'m, F: FlashDevice>(
        &mut self,
        path: &str,
        vfs: &mut Vfs,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: &mut F,
    ) -> Result<(), ShellError> {
        if self.is_busy() {
            return Err(ShellError::JobTableFull);
        }
        let fh = vfs.open_with_flash(self.env.cwd(), path, OpenFlags::Read, etc, flash)?;
        self.script = Some(ScriptState::new(fh));
        Ok(())
    }

    /// Parses `input` and schedules it for foreground/background execution via [`Shell::poll`].
    pub fn start_line(&mut self, input: &str) -> Result<(), ShellError> {
        if self.is_busy() {
            return Err(ShellError::JobTableFull);
        }
        let line = parse_line(input)?;
        self.active.reset_root(line, self.env.last_status());
        self.active_running = true;
        Ok(())
    }

    /// Cancels only active foreground execution, scripts, and nested substitutions, preserving `&` background jobs.
    pub fn handle_ctrl_c<H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        pipes: &PipePool,
        timers: &TimerQueue,
    ) -> bool
    where
        T: StageTask<H>,
    {
        let mut had_fg = false;
        if self.jobs.cancel_foreground(vfs, pipes, timers) {
            had_fg = true;
        }
        if self.active_running {
            self.active_running = false;
            self.active.cancel_all(vfs, pipes, timers);
            had_fg = true;
        }
        if let Some(script) = self.script.take() {
            script.close(vfs);
            had_fg = true;
        }
        if had_fg {
            self.env.set_last_status(130);
        }
        had_fg
    }

    /// Drives background jobs, foreground pipelines, active scripts, and nested `$(...)` evaluations.
    #[allow(clippy::too_many_arguments)]
    pub fn poll<'m, H, F>(
        &mut self,
        factory: &F,
        vfs: &mut Vfs,
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        dev: &mut DevContext<'_, H>,
        pipes: &PipePool,
        console_out: &mut dyn OutputSink,
        cx: &mut Context<'_>,
    ) -> Result<ShellPoll, ShellError>
    where
        H: HalBundle,
        T: StageTask<H>,
        F: CommandFactory<H, Task = T>,
    {
        loop {
            let job_out = self.jobs.poll_all(
                vfs,
                reborrow_etc(&mut etc),
                dev,
                pipes,
                &mut self.env,
                console_out,
                cx,
            );

            if let Some(mut script) = self.script.take() {
                while script.has_diag() {
                    let slice = script.diag_pending();
                    match console_out.poll_write(slice, cx) {
                        Poll::Ready(Ok(n)) => script.advance_diag(n),
                        Poll::Ready(Err(e)) => {
                            script.close(vfs);
                            return Err(e);
                        }
                        Poll::Pending => {
                            self.script = Some(script);
                            return Ok(ShellPoll::Pending);
                        }
                    }
                }
                self.script = Some(script);
            }

            if self.active_running {
                if let Some(fg_exit) = job_out.foreground_exit {
                    self.env.set_last_status(fg_exit);
                    self.active.root.last_status = fg_exit;
                    advance_after_item(&mut self.active.root, fg_exit);
                    if self.active.root.item_idx >= self.active.root.line.item_count() {
                        self.active_running = false;
                        if let Some(script) = self.script.as_mut() {
                            script.record_exit_status(fg_exit);
                            continue;
                        }
                        return Ok(ShellPoll::Completed(fg_exit));
                    }
                } else if job_out.foreground_active {
                    return Ok(ShellPoll::Pending);
                }

                let mut started_fh = None;
                let script_active = self.script.is_some();
                let step_res = drive_active_eval(
                    &mut self.active,
                    &mut self.env,
                    &mut self.jobs,
                    factory,
                    vfs,
                    reborrow_etc(&mut etc),
                    dev,
                    pipes,
                    if script_active {
                        None
                    } else {
                        Some(&mut started_fh)
                    },
                    cx,
                );

                match step_res {
                    Ok(Some(final_code)) => {
                        self.active_running = false;
                        self.env.set_last_status(final_code);
                        if let Some(fh) = started_fh {
                            self.script = Some(ScriptState::new(fh));
                            continue;
                        }
                        if let Some(script) = self.script.as_mut() {
                            script.record_exit_status(final_code);
                            continue;
                        }
                        return Ok(ShellPoll::Completed(final_code));
                    }
                    Ok(None) => {
                        let is_waiting = self.active.root.phase == FramePhase::WaitingPipeline;
                        if is_waiting {
                            continue;
                        }
                        return Ok(ShellPoll::Pending);
                    }
                    Err(err) => {
                        self.active_running = false;
                        self.active.cancel_all(vfs, pipes, dev.timers);
                        self.env.set_last_status(1);
                        if let Some(script) = self.script.as_mut() {
                            script.record_line_error(err.as_str());
                            script.last_status = 1;
                            script.had_error = true;
                            continue;
                        }
                        return Err(err);
                    }
                }
            }

            let Some(mut script) = self.script.take() else {
                return Ok(ShellPoll::Idle);
            };
            let etc_ref = etc.as_deref();
            match script.poll_next_line(vfs, etc_ref, dev, cx) {
                Poll::Ready(Ok(ScriptLine::Line { len, line_num })) => {
                    script.cur_line = line_num;
                    let text = script.line_str(len);
                    match parse_line(text) {
                        Ok(parsed) => {
                            self.active.reset_root(parsed, self.env.last_status());
                            self.active_running = true;
                        }
                        Err(ParseError::EmptyInput) => {}
                        Err(pe) => {
                            script.record_line_error(pe.as_str());
                            script.last_status = 1;
                            script.had_error = true;
                            self.env.set_last_status(1);
                        }
                    }
                    self.script = Some(script);
                }
                Poll::Ready(Ok(ScriptLine::Overflow(line_num))) => {
                    script.cur_line = line_num;
                    script.record_line_error("shell line capacity exceeded");
                    script.last_status = 1;
                    script.had_error = true;
                    self.env.set_last_status(1);
                    self.script = Some(script);
                }
                Poll::Ready(Ok(ScriptLine::Eof)) => {
                    let final_code = if script.had_error && script.last_status == 0 {
                        1
                    } else {
                        script.last_status
                    };
                    script.close(vfs);
                    self.env.set_last_status(final_code);
                    return Ok(ShellPoll::Completed(final_code));
                }
                Poll::Ready(Err(ve)) => {
                    script.close(vfs);
                    self.env.set_last_status(1);
                    return Err(ShellError::Vfs(ve));
                }
                Poll::Pending => {
                    self.script = Some(script);
                    return Ok(ShellPoll::Pending);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drive_active_eval<'m, H, F, T>(
    act: &mut ActiveEval<T>,
    env: &mut EnvTable,
    jobs: &mut JobTable<T>,
    factory: &F,
    vfs: &mut Vfs,
    mut etc: Option<&mut (dyn MountFs + 'm)>,
    dev: &mut DevContext<'_, H>,
    pipes: &PipePool,
    mut script_slot: Option<&mut Option<FileHandle>>,
    cx: &mut Context<'_>,
) -> Result<Option<u8>, ShellError>
where
    H: HalBundle,
    T: StageTask<H>,
    F: CommandFactory<H, Task = T>,
{
    loop {
        if act.sub2_active {
            match step_frame(
                &mut act.sub2,
                2,
                env,
                jobs,
                factory,
                vfs,
                reborrow_etc(&mut etc),
                dev,
                pipes,
                None,
                cx,
            )? {
                StepSignal::Continue => continue,
                StepSignal::Pending => return Ok(None),
                StepSignal::PushSub(_) => return Err(ShellError::SubstDepthExceeded),
                StepSignal::FrameFinished(_) => {
                    let captured = act.sub2.capture.trimmed_str();
                    let mut tmp = [0u8; MAX_CAPTURE_BYTES];
                    let len = captured.len();
                    copy_bytes_into(&mut tmp, captured.as_bytes());
                    let slice = tmp.get(..len).unwrap_or(&[]);
                    append_slice(&mut act.sub1.word_buf, &mut act.sub1.word_len, slice)?;
                    act.sub1.part_idx += 1;
                    act.sub2_active = false;
                    continue;
                }
            }
        }

        if act.sub1_active {
            match step_frame(
                &mut act.sub1,
                1,
                env,
                jobs,
                factory,
                vfs,
                reborrow_etc(&mut etc),
                dev,
                pipes,
                None,
                cx,
            )? {
                StepSignal::Continue => continue,
                StepSignal::Pending => return Ok(None),
                StepSignal::PushSub(span) => {
                    if let Some(inner_line) = parse_subst_span(&act.sub1.line, span)? {
                        let inherited_status = act.sub1.last_status;
                        act.sub2.reset_with_line(inner_line, inherited_status);
                        act.sub2_active = true;
                    } else {
                        act.sub1.part_idx += 1;
                    }
                    continue;
                }
                StepSignal::FrameFinished(_) => {
                    let captured = act.sub1.capture.trimmed_str();
                    let mut tmp = [0u8; MAX_CAPTURE_BYTES];
                    let len = captured.len();
                    copy_bytes_into(&mut tmp, captured.as_bytes());
                    let slice = tmp.get(..len).unwrap_or(&[]);
                    append_slice(&mut act.root.word_buf, &mut act.root.word_len, slice)?;
                    act.root.part_idx += 1;
                    act.sub1_active = false;
                    continue;
                }
            }
        }

        match step_frame(
            &mut act.root,
            0,
            env,
            jobs,
            factory,
            vfs,
            reborrow_etc(&mut etc),
            dev,
            pipes,
            script_slot.as_deref_mut(),
            cx,
        )? {
            StepSignal::Continue => continue,
            StepSignal::Pending => return Ok(None),
            StepSignal::PushSub(span) => {
                if let Some(inner_line) = parse_subst_span(&act.root.line, span)? {
                    let inherited_status = act.root.last_status;
                    act.sub1.reset_with_line(inner_line, inherited_status);
                    act.sub1_active = true;
                } else {
                    act.root.part_idx += 1;
                }
                continue;
            }
            StepSignal::FrameFinished(code) => return Ok(Some(code)),
        }
    }
}

fn parse_subst_span(line: &ParsedLine, span: TextSpan) -> Result<Option<ParsedLine>, ShellError> {
    let inner = line.span_str(span);
    match parse_line(inner) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(ParseError::EmptyInput) => Ok(None),
        Err(e) => Err(ShellError::Parse(e)),
    }
}

#[allow(clippy::too_many_arguments)]
fn step_frame<'m, H, F, T>(
    frame: &mut EvalFrame<T>,
    depth: usize,
    env_table: &mut EnvTable,
    jobs: &mut JobTable<T>,
    factory: &F,
    vfs: &mut Vfs,
    mut etc: Option<&mut (dyn MountFs + 'm)>,
    dev: &mut DevContext<'_, H>,
    pipes: &PipePool,
    script_slot: Option<&mut Option<FileHandle>>,
    cx: &mut Context<'_>,
) -> Result<StepSignal, ShellError>
where
    H: HalBundle,
    T: StageTask<H>,
    F: CommandFactory<H, Task = T>,
{
    if frame.phase == FramePhase::WaitingPipeline {
        let snapshots = jobs.snapshots();
        let mut kill_request: Option<u8> = None;
        let out_sink: &mut dyn OutputSink = &mut frame.capture;
        if let Some(code) = frame.sub_run.poll_step(
            vfs,
            reborrow_etc(&mut etc),
            dev,
            pipes,
            env_table,
            out_sink,
            &snapshots,
            &mut kill_request,
            cx,
        ) {
            frame.sub_run.cancel_all(vfs, pipes, dev.timers);
            frame.last_status = code;
            advance_after_item(frame, code);
            return Ok(StepSignal::Continue);
        }
        return Ok(StepSignal::Pending);
    }

    if frame.item_idx >= frame.line.item_count() {
        return Ok(StepSignal::FrameFinished(frame.last_status));
    }
    let item = frame.line.list_item_at(frame.item_idx);
    let pipeline = item.pipeline;

    while let Some(field) = frame.field {
        let cmd = frame.line.pipeline_command_at(pipeline, frame.stage_idx);
        let (word, assign_name) = word_for_field(&cmd, field);
        let parts = frame.line.word_parts(word);
        if let Some(part) = parts.get(frame.part_idx).copied() {
            match part.kind {
                WordPartKind::Literal => {
                    let s = frame.line.span_str(part.span).as_bytes();
                    append_slice(&mut frame.word_buf, &mut frame.word_len, s)?;
                    frame.part_idx += 1;
                }
                WordPartKind::Var => {
                    let name = frame.line.span_str(part.span);
                    if name == "?" {
                        let mut status_buf = [0u8; 3];
                        let len = format_u8_ascii(frame.last_status, &mut status_buf);
                        let slice = status_buf.get(..len).unwrap_or(&[]);
                        append_slice(&mut frame.word_buf, &mut frame.word_len, slice)?;
                    } else if let Some(val) = env_table.get(name) {
                        append_slice(&mut frame.word_buf, &mut frame.word_len, val.as_bytes())?;
                    }
                    frame.part_idx += 1;
                }
                WordPartKind::CmdSubst => {
                    return Ok(StepSignal::PushSub(part.span));
                }
            }
            continue;
        }
        frame.commit_current_word(field, assign_name)?;
        frame.field = advance_expand_field(&cmd, field);
    }

    let stage_count = usize::from(pipeline.cmd_count);
    let is_standalone_assign = stage_count == 1 && frame.expanded_cmd.argc() == 0;
    if is_standalone_assign {
        for idx in 0..frame.expanded_cmd.assign_count() {
            let (k, v) = frame.expanded_cmd.assign(idx).unwrap_or(("", ""));
            env_table.set(k, v)?;
        }
        frame.last_status = 0;
        if depth == 0 {
            env_table.set_last_status(0);
        }
        advance_after_item(frame, 0);
        return Ok(StepSignal::Continue);
    }

    if frame.expanded_cmd.name() == Some("sh") {
        let Some(slot) = script_slot else {
            return Err(ShellError::Vfs(VfsError::InvalidInput));
        };
        let single_fg = stage_count == 1 && !item.background;
        if !single_fg || frame.expanded_cmd.argc() != 2 {
            return Err(ShellError::Vfs(VfsError::InvalidInput));
        }
        let arg1 = frame.expanded_cmd.arg(1).unwrap_or("");
        if arg1.starts_with('-') {
            return Err(ShellError::Vfs(VfsError::InvalidInput));
        }
        let fh = vfs.open_with_flash(
            env_table.cwd(),
            arg1,
            OpenFlags::Read,
            reborrow_etc(&mut etc),
            dev.hal.flash_mut(),
        )?;
        *slot = Some(fh);
        return Ok(StepSignal::FrameFinished(0));
    }

    let task = factory.create(&frame.expanded_cmd)?;
    let cur_stage = frame.stage_idx;
    frame.push_built_task(cur_stage, task);

    if cur_stage + 1 < stage_count {
        frame.reset_stage_cursor(cur_stage + 1);
        return Ok(StepSignal::Continue);
    }

    let mut label_buf = [0u8; MAX_JOB_CMD_LEN];
    let label_len = build_pipeline_label(&frame.line, pipeline, &mut label_buf);
    let label_slice = label_buf.get(..label_len).unwrap_or(&[]);
    let label_str = core::str::from_utf8(label_slice).unwrap_or("");

    let run = build_pipeline_run(
        stage_count,
        &mut frame.built_tasks,
        &frame.redirs,
        env_table.cwd(),
        vfs,
        reborrow_etc(&mut etc),
        pipes,
        dev,
    )?;

    if depth == 0 {
        jobs.spawn(item.background, label_str, run)?;
        if item.background {
            frame.last_status = 0;
            env_table.set_last_status(0);
            advance_after_item(frame, 0);
            return Ok(StepSignal::Continue);
        }
        frame.phase = FramePhase::WaitingPipeline;
        return Ok(StepSignal::Pending);
    }

    frame.sub_run = run;
    frame.phase = FramePhase::WaitingPipeline;
    Ok(StepSignal::Pending)
}

#[allow(clippy::too_many_arguments)]
fn build_pipeline_run<'m, H: HalBundle, T: StageTask<H>>(
    stage_count: usize,
    built_tasks: &mut [Option<T>; MAX_PIPELINE_STAGES],
    redirs: &[StageRedir; MAX_PIPELINE_STAGES],
    cwd: &str,
    vfs: &mut Vfs,
    mut etc: Option<&mut (dyn MountFs + 'm)>,
    pipes: &PipePool,
    dev: &mut DevContext<'_, H>,
) -> Result<PipelineRun<T>, ShellError> {
    let timers = dev.timers;
    let mut run = PipelineRun {
        stages: [const { None }; MAX_PIPELINE_STAGES],
        stage_count: stage_count as u8,
        last_exit: 0,
    };
    let mut pending_read: Option<PipeReadEnd> = None;

    for (idx, (task_slot, run_slot)) in built_tasks
        .iter_mut()
        .zip(run.stages.iter_mut())
        .enumerate()
    {
        let Some(mut task) = task_slot.take() else {
            break;
        };
        let mut io = StageIo::new(StageInput::Null, StageOutput::Null);
        let [first_r, ..] = redirs;
        let cur_redir = redirs.get(idx).unwrap_or(first_r);

        if let Some(path) = cur_redir.stdin_str() {
            match vfs.open_with_flash(
                cwd,
                path,
                OpenFlags::Read,
                reborrow_etc(&mut etc),
                dev.hal.flash_mut(),
            ) {
                Ok(fh) => io.input = StageInput::File(fh),
                Err(e) => {
                    task.on_cancel(vfs, timers);
                    run.cancel_all(vfs, pipes, timers);
                    return Err(ShellError::Vfs(e));
                }
            }
        } else if let Some(prev_r) = pending_read.take() {
            io.input = StageInput::Pipe(prev_r);
        }

        if let Some((path, append)) = cur_redir.stdout_spec() {
            let flags = if append {
                OpenFlags::WriteAppend
            } else {
                OpenFlags::WriteTruncate
            };
            match vfs.open_with_flash(
                cwd,
                path,
                flags,
                reborrow_etc(&mut etc),
                dev.hal.flash_mut(),
            ) {
                Ok(fh) => io.output = StageOutput::File(fh),
                Err(e) => {
                    task.on_cancel(vfs, timers);
                    io.close_handles(vfs, pipes);
                    run.cancel_all(vfs, pipes, timers);
                    return Err(ShellError::Vfs(e));
                }
            }
        } else if idx + 1 < stage_count {
            let next_has_stdin = redirs.get(idx + 1).is_some_and(|r| r.has_stdin);
            if !next_has_stdin {
                match pipes.allocate_ends() {
                    Ok((r_end, w_end)) => {
                        io.output = StageOutput::Pipe(w_end);
                        pending_read = Some(r_end);
                    }
                    Err(e) => {
                        task.on_cancel(vfs, timers);
                        io.close_handles(vfs, pipes);
                        run.cancel_all(vfs, pipes, timers);
                        return Err(ShellError::Pipe(e));
                    }
                }
            }
        } else {
            io.output = StageOutput::Console;
        }

        *run_slot = Some(StageEntry {
            task,
            io,
            done: false,
        });
    }

    Ok(run)
}

fn initial_field_for_cmd(cmd: &CommandSpec) -> Option<ActiveField> {
    if cmd.assign_count > 0 {
        return Some(ActiveField::Assign(0));
    }
    Some(ActiveField::Arg(0))
}

fn word_for_field(cmd: &CommandSpec, field: ActiveField) -> (WordRef, TextSpan) {
    let empty_span = TextSpan { start: 0, len: 0 };
    let empty_word = WordRef {
        first_part: 0,
        part_count: 0,
    };
    match field {
        ActiveField::Assign(i) => {
            let [first_a, ..] = &cmd.assigns;
            let assign = *cmd.assigns.get(i).unwrap_or(first_a);
            (assign.value, assign.name)
        }
        ActiveField::Arg(i) => {
            let [first_w, ..] = &cmd.argv;
            (*cmd.argv.get(i).unwrap_or(first_w), empty_span)
        }
        ActiveField::Stdin => (cmd.stdin.unwrap_or(empty_word), empty_span),
        ActiveField::Stdout(_) => {
            let target = cmd.stdout.map_or(empty_word, |r| r.target);
            (target, empty_span)
        }
    }
}

fn advance_expand_field(cmd: &CommandSpec, field: ActiveField) -> Option<ActiveField> {
    match field {
        ActiveField::Assign(i) => {
            if i + 1 < cmd.assign_count {
                Some(ActiveField::Assign(i + 1))
            } else if cmd.argc > 0 {
                Some(ActiveField::Arg(0))
            } else {
                next_redir_field(cmd, true)
            }
        }
        ActiveField::Arg(i) => {
            if i + 1 < cmd.argc {
                Some(ActiveField::Arg(i + 1))
            } else {
                next_redir_field(cmd, true)
            }
        }
        ActiveField::Stdin => next_redir_field(cmd, false),
        ActiveField::Stdout(_) => None,
    }
}

fn next_redir_field(cmd: &CommandSpec, check_stdin: bool) -> Option<ActiveField> {
    if check_stdin && cmd.stdin.is_some() {
        return Some(ActiveField::Stdin);
    }
    cmd.stdout.map(|out| ActiveField::Stdout(out.append))
}

fn advance_after_item<T>(frame: &mut EvalFrame<T>, code: u8) {
    let mut cur = frame.item_idx;
    loop {
        let item = frame.line.list_item_at(cur);
        cur += 1;
        let skip = match item.connector {
            Connector::None | Connector::Semi => false,
            Connector::And => code != 0,
            Connector::Or => code == 0,
        };
        if !skip {
            break;
        }
    }
    frame.item_idx = cur;
    frame.phase = FramePhase::Expanding;
    frame.reset_pipeline_cursors();
}

fn format_u8_ascii(mut val: u8, out: &mut [u8; 3]) -> usize {
    if val == 0 {
        let [first, ..] = out;
        *first = b'0';
        return 1;
    }
    let mut rev = [0u8; 3];
    let mut len = 0usize;
    while val > 0 {
        let digit = (val % 10) + b'0';
        for (idx, b) in rev.iter_mut().enumerate() {
            if idx == len {
                *b = digit;
            }
        }
        len += 1;
        val /= 10;
    }
    for (i, dst) in out.iter_mut().take(len).enumerate() {
        let src_idx = len - 1 - i;
        let mut ch = b'0';
        for (j, &r) in rev.iter().enumerate() {
            if j == src_idx {
                ch = r;
            }
        }
        *dst = ch;
    }
    len
}

fn build_pipeline_label(
    line: &ParsedLine,
    pipeline: PipelineSpec,
    out: &mut [u8; MAX_JOB_CMD_LEN],
) -> usize {
    let mut len = 0usize;
    for (stage_i, cmd) in line.pipeline_commands(pipeline).iter().enumerate() {
        if stage_i > 0 {
            push_label_bytes(out, &mut len, b" | ");
        }
        for (arg_i, arg) in cmd.argv().iter().enumerate() {
            if arg_i > 0 {
                push_label_bytes(out, &mut len, b" ");
            }
            for part in line.word_parts(*arg) {
                if part.kind == WordPartKind::Literal {
                    push_label_bytes(out, &mut len, line.span_str(part.span).as_bytes());
                } else {
                    push_label_bytes(out, &mut len, b"$");
                }
            }
        }
    }
    len
}

fn push_label_bytes(out: &mut [u8; MAX_JOB_CMD_LEN], len: &mut usize, src: &[u8]) {
    let free = MAX_JOB_CMD_LEN - *len;
    let take = src.len().min(free);
    for (dst, &b) in out.iter_mut().skip(*len).zip(src.iter()).take(take) {
        *dst = b;
    }
    *len += take;
}

fn copy_bytes_into(dst: &mut [u8], src: &[u8]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = s;
    }
}

fn append_slice(
    buf: &mut [u8; MAX_EXPANDED_BUF],
    word_len: &mut usize,
    bytes: &[u8],
) -> Result<(), ShellError> {
    let end = *word_len + bytes.len();
    if end > MAX_EXPANDED_BUF {
        return Err(ShellError::CapacityExceeded);
    }
    for (dst, &src) in buf.iter_mut().skip(*word_len).zip(bytes.iter()) {
        *dst = src;
    }
    *word_len = end;
    Ok(())
}
