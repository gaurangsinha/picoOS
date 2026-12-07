use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::{Clock, HalBundle};
use pico_shell::{ExecEnv, ExpandedCommand, StageIo};
use pico_vfs::{FileHandle, OpenFlags, Vfs, MAX_PATH_LEN};

use crate::common::{
    copy_path_into, fail_msg, fail_shell, fail_vfs, path_str, push_bytes, push_u64_dec,
    write_slice_step,
};
use crate::fs_tools::{build_ls_opt, LsTask};
use crate::line_io::{
    copy_into_line_buf, open_readonly_with_flash, parse_i64_bytes, parse_ms_arg, write_line_step,
    LineEvent, LineReader, LINE_MAX,
};
use crate::stream_tools::{close_opt_fh, read_source_or_stdin};
use crate::sys_tools::JobsTask;

const WATCH_ECHO_MAX: usize = 160;

#[derive(Clone, Copy)]
pub(crate) enum CmpOp {
    Gt,
    Lt,
    Eq,
    Ne,
}

fn parse_cmp_op(s: &str) -> Option<CmpOp> {
    match s {
        "-gt" => Some(CmpOp::Gt),
        "-lt" => Some(CmpOp::Lt),
        "-eq" => Some(CmpOp::Eq),
        "-ne" => Some(CmpOp::Ne),
        _ => None,
    }
}

fn eval_cmp(lhs: i64, op: CmpOp, rhs: i64) -> bool {
    match op {
        CmpOp::Gt => lhs > rhs,
        CmpOp::Lt => lhs < rhs,
        CmpOp::Eq => lhs == rhs,
        CmpOp::Ne => lhs != rhs,
    }
}

pub(crate) enum CmpTask {
    Direct {
        ok: bool,
    },
    Stream {
        reader: LineReader,
        op: CmpOp,
        rhs: i64,
        matched: bool,
        writing: bool,
        out_len: u8,
        out_nl: bool,
        out_pos: u8,
    },
}

pub(crate) fn build_cmp(cmd: &ExpandedCommand) -> Result<CmpTask, &'static str> {
    let usage = "usage: cmp [lhs] <-gt|-lt|-eq|-ne> <rhs>\n";
    match cmd.argc() {
        3 => {
            let op_s = cmd.arg(1).unwrap_or("");
            let Some(op) = parse_cmp_op(op_s) else {
                return Err(usage);
            };
            let rhs_s = cmd.arg(2).unwrap_or("");
            let Some(rhs) = parse_i64_bytes(rhs_s.as_bytes()) else {
                return Err("cmp: invalid integer\n");
            };
            Ok(CmpTask::Stream {
                reader: LineReader::new(None),
                op,
                rhs,
                matched: false,
                writing: false,
                out_len: 0,
                out_nl: false,
                out_pos: 0,
            })
        }
        4 => {
            let lhs_s = cmd.arg(1).unwrap_or("");
            let op_s = cmd.arg(2).unwrap_or("");
            let rhs_s = cmd.arg(3).unwrap_or("");
            let Some(op) = parse_cmp_op(op_s) else {
                return Err(usage);
            };
            let Some(lhs) = parse_i64_bytes(lhs_s.as_bytes()) else {
                return Err("cmp: invalid integer\n");
            };
            let Some(rhs) = parse_i64_bytes(rhs_s.as_bytes()) else {
                return Err("cmp: invalid integer\n");
            };
            Ok(CmpTask::Direct {
                ok: eval_cmp(lhs, op, rhs),
            })
        }
        _ => Err(usage),
    }
}

impl CmpTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        match self {
            Self::Direct { ok } => Poll::Ready(u8::from(!*ok)),
            Self::Stream {
                reader,
                op,
                rhs,
                matched,
                writing,
                out_len,
                out_nl,
                out_pos,
            } => loop {
                if *writing {
                    let body = reader.line_slice(*out_len);
                    match write_line_step(io, env, body, *out_nl, out_pos, cx) {
                        Poll::Ready(Ok(())) => *writing = false,
                        Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                match reader.poll_line(io, env, cx) {
                    Poll::Ready(Ok(LineEvent::Line { len, had_nl })) => {
                        let Some(val) = parse_i64_bytes(reader.line_slice(len)) else {
                            return fail_msg(io, env, cx, b"cmp: invalid integer\n");
                        };
                        if eval_cmp(val, *op, *rhs) {
                            *matched = true;
                            *writing = true;
                            *out_len = len;
                            *out_nl = had_nl;
                            *out_pos = 0;
                        }
                    }
                    Poll::Ready(Ok(LineEvent::Eof)) => return Poll::Ready(u8::from(!*matched)),
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                }
            },
        }
    }
}

pub(crate) struct ChangedTask {
    reader: LineReader,
    last: [u8; LINE_MAX],
    last_len: u8,
    has_last: bool,
    writing: bool,
    out_nl: bool,
    out_pos: u8,
}

pub(crate) fn build_changed(cmd: &ExpandedCommand) -> Result<ChangedTask, &'static str> {
    if cmd.argc() > 1 {
        return Err("usage: changed\n");
    }
    Ok(ChangedTask {
        reader: LineReader::new(None),
        last: [0; LINE_MAX],
        last_len: 0,
        has_last: false,
        writing: false,
        out_nl: false,
        out_pos: 0,
    })
}

impl ChangedTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            if self.writing {
                let body = self.last.get(..usize::from(self.last_len)).unwrap_or(&[]);
                match write_line_step(io, env, body, self.out_nl, &mut self.out_pos, cx) {
                    Poll::Ready(Ok(())) => self.writing = false,
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                }
            }
            match self.reader.poll_line(io, env, cx) {
                Poll::Ready(Ok(LineEvent::Line { len, had_nl })) => {
                    let cur = self.reader.line_slice(len);
                    let prev = self.last.get(..usize::from(self.last_len)).unwrap_or(&[]);
                    let same = self.has_last && cur == prev;
                    if !same {
                        copy_into_line_buf(&mut self.last, cur);
                        self.last_len = len;
                        self.has_last = true;
                        self.writing = true;
                        self.out_nl = had_nl;
                        self.out_pos = 0;
                    }
                }
                Poll::Ready(Ok(LineEvent::Eof)) => return Poll::Ready(0),
                Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

pub(crate) struct DebounceTask {
    reader: LineReader,
    pending: [u8; LINE_MAX],
    pending_len: u8,
    pending_nl: bool,
    has_pending: bool,
    writing: bool,
    out_pos: u8,
    window_us: u64,
    deadline_us: u64,
    token: Option<usize>,
}

pub(crate) fn build_debounce(cmd: &ExpandedCommand) -> Result<DebounceTask, &'static str> {
    let usage = "usage: debounce <ms>\n";
    let Some(arg1) = cmd.arg(1) else {
        return Err(usage);
    };
    if arg1.starts_with('-') || cmd.argc() != 2 {
        return Err(usage);
    }
    let window_us = parse_ms_arg(arg1, usage)?;
    Ok(DebounceTask {
        reader: LineReader::new(None),
        pending: [0; LINE_MAX],
        pending_len: 0,
        pending_nl: false,
        has_pending: false,
        writing: false,
        out_pos: 0,
        window_us,
        deadline_us: 0,
        token: None,
    })
}

impl DebounceTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            if self.writing {
                let body = self
                    .pending
                    .get(..usize::from(self.pending_len))
                    .unwrap_or(&[]);
                match write_line_step(io, env, body, self.pending_nl, &mut self.out_pos, cx) {
                    Poll::Ready(Ok(())) => {
                        self.writing = false;
                        self.has_pending = false;
                        if self.reader.is_eof() {
                            return Poll::Ready(0);
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        env.dev.timers.cancel_token(&mut self.token);
                        return fail_shell(io, env, cx, e);
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            let now = env.dev.hal.clock().now_us();
            if self.has_pending && now >= self.deadline_us {
                env.dev.timers.cancel_token(&mut self.token);
                self.writing = true;
                self.out_pos = 0;
                continue;
            }

            match self.reader.poll_line(io, env, cx) {
                Poll::Ready(Ok(LineEvent::Line { len, had_nl })) => {
                    copy_into_line_buf(&mut self.pending, self.reader.line_slice(len));
                    self.pending_len = len;
                    self.pending_nl = had_nl;
                    self.has_pending = true;
                    self.deadline_us = env.dev.hal.clock().now_us().saturating_add(self.window_us);
                    let _ = env.dev.timers.arm_or_update(
                        &mut self.token,
                        self.deadline_us,
                        cx.waker().clone(),
                    );
                }
                Poll::Ready(Ok(LineEvent::Eof)) => {
                    env.dev.timers.cancel_token(&mut self.token);
                    if self.has_pending {
                        self.writing = true;
                        self.out_pos = 0;
                        continue;
                    }
                    return Poll::Ready(0);
                }
                Poll::Ready(Err(e)) => {
                    env.dev.timers.cancel_token(&mut self.token);
                    return fail_shell(io, env, cx, e);
                }
                Poll::Pending => {
                    if self.has_pending {
                        let _ = env.dev.timers.arm_or_update(
                            &mut self.token,
                            self.deadline_us,
                            cx.waker().clone(),
                        );
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, timers: &TimerQueue) {
        timers.cancel_token(&mut self.token);
    }
}

enum TogglePhase {
    ReadInput,
    ReadTarget {
        fh: FileHandle,
        buf: [u8; 8],
        len: u8,
    },
    WriteTarget {
        fh: FileHandle,
        pos: u8,
    },
    WriteOut {
        pos: u8,
    },
}

pub(crate) struct ToggleTask {
    reader: LineReader,
    path: [u8; MAX_PATH_LEN],
    path_len: u8,
    has_file: bool,
    local_state: bool,
    next_bit: u8,
    phase: TogglePhase,
}

pub(crate) fn build_toggle(cmd: &ExpandedCommand) -> Result<ToggleTask, &'static str> {
    let usage = "usage: toggle [file]\n";
    if cmd.argc() > 2 {
        return Err(usage);
    }
    let mut path = [0u8; MAX_PATH_LEN];
    let (has_file, path_len) = if let Some(arg) = cmd.arg(1) {
        if arg.starts_with('-') {
            return Err(usage);
        }
        (true, copy_path_into(&mut path, arg)?)
    } else {
        (false, 0)
    };
    Ok(ToggleTask {
        reader: LineReader::new(None),
        path,
        path_len,
        has_file,
        local_state: false,
        next_bit: b'0',
        phase: TogglePhase::ReadInput,
    })
}

impl ToggleTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            match &mut self.phase {
                TogglePhase::ReadInput => match self.reader.poll_line(io, env, cx) {
                    Poll::Ready(Ok(LineEvent::Line { .. })) => {
                        if self.has_file {
                            match open_readonly_with_flash(env, &self.path, self.path_len) {
                                Ok(fh) => {
                                    self.phase = TogglePhase::ReadTarget {
                                        fh,
                                        buf: [0; 8],
                                        len: 0,
                                    };
                                }
                                Err(e) => return fail_vfs(io, env, cx, e),
                            }
                        } else {
                            self.local_state = !self.local_state;
                            self.next_bit = if self.local_state { b'1' } else { b'0' };
                            self.phase = TogglePhase::WriteOut { pos: 0 };
                        }
                    }
                    Poll::Ready(Ok(LineEvent::Eof)) => return Poll::Ready(0),
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                },
                TogglePhase::ReadTarget { fh, buf, len } => {
                    let handle = *fh;
                    let mut tmp = [0u8; 8];
                    let rem = buf.len() - usize::from(*len);
                    let dst = tmp.get_mut(..rem).unwrap_or(&mut []);
                    match env
                        .vfs
                        .poll_read(handle, dst, env.etc.as_deref(), env.dev, cx)
                    {
                        Poll::Ready(Ok(0)) => {
                            let _ = env.vfs.close(handle);
                            let raw = buf.get(..usize::from(*len)).unwrap_or(&[]);
                            let is_one = raw.trim_ascii() == b"1";
                            self.next_bit = if is_one { b'0' } else { b'1' };
                            let target = path_str(&self.path, self.path_len);
                            let (vfs, dev) = (&mut *env.vfs, &mut *env.dev);
                            match vfs.open_with_flash(
                                env.env.cwd(),
                                target,
                                OpenFlags::WriteTruncate,
                                env.etc.as_deref_mut(),
                                dev.hal.flash_mut(),
                            ) {
                                Ok(wh) => {
                                    self.phase = TogglePhase::WriteTarget { fh: wh, pos: 0 };
                                }
                                Err(e) => {
                                    self.phase = TogglePhase::ReadInput;
                                    return fail_vfs(io, env, cx, e);
                                }
                            }
                        }
                        Poll::Ready(Ok(n)) => {
                            let cur = usize::from(*len);
                            let src = tmp.get(..n).unwrap_or(&[]);
                            for (i, &b) in src.iter().enumerate() {
                                let target_idx = cur + i;
                                for (bi, slot) in buf.iter_mut().enumerate() {
                                    if bi == target_idx {
                                        *slot = b;
                                    }
                                }
                            }
                            *len += n as u8;
                        }
                        Poll::Ready(Err(e)) => {
                            let _ = env.vfs.close(handle);
                            self.phase = TogglePhase::ReadInput;
                            return fail_vfs(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                TogglePhase::WriteTarget { fh, pos } => {
                    let handle = *fh;
                    let msg = [self.next_bit, b'\n'];
                    let slice = msg.get(usize::from(*pos)..).unwrap_or(&[]);
                    match env
                        .vfs
                        .poll_write(handle, slice, env.etc.as_deref_mut(), env.dev, cx)
                    {
                        Poll::Ready(Ok(n)) => {
                            *pos += n as u8;
                            if *pos >= 2 {
                                let _ = env.vfs.close(handle);
                                self.phase = TogglePhase::WriteOut { pos: 0 };
                            }
                        }
                        Poll::Ready(Err(e)) => {
                            let _ = env.vfs.close(handle);
                            self.phase = TogglePhase::ReadInput;
                            return fail_vfs(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                TogglePhase::WriteOut { pos } => {
                    let body = [self.next_bit];
                    match write_line_step(io, env, &body, true, pos, cx) {
                        Poll::Ready(Ok(())) => self.phase = TogglePhase::ReadInput,
                        Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        match &self.phase {
            TogglePhase::ReadTarget { fh, .. } | TogglePhase::WriteTarget { fh, .. } => {
                let _ = vfs.close(*fh);
            }
            TogglePhase::ReadInput | TogglePhase::WriteOut { .. } => {}
        }
    }
}

enum WatchSub {
    Cat {
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
        fh: Option<FileHandle>,
        buf: [u8; 48],
        pos: u8,
        len: u8,
        opened: bool,
        eof: bool,
    },
    Ls(LsTask),
    Jobs(JobsTask),
    Echo {
        buf: [u8; WATCH_ECHO_MAX],
        len: u16,
        pos: u16,
    },
    Uptime {
        buf: [u8; 32],
        len: u16,
        pos: u16,
        built: bool,
    },
}

impl WatchSub {
    fn reset(&mut self) {
        match self {
            Self::Cat {
                fh,
                pos,
                len,
                opened,
                eof,
                ..
            } => {
                *fh = None;
                *pos = 0;
                *len = 0;
                *opened = false;
                *eof = false;
            }
            Self::Ls(t) => t.reset(),
            Self::Jobs(t) => t.reset(),
            Self::Echo { pos, .. } => *pos = 0,
            Self::Uptime { pos, built, .. } => {
                *pos = 0;
                *built = false;
            }
        }
    }

    fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Cat { fh, .. } = self {
            close_opt_fh(vfs, fh);
        }
    }

    fn poll_tick<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        match self {
            Self::Cat {
                path,
                path_len,
                fh,
                buf,
                pos,
                len,
                opened,
                eof,
            } => {
                if !*opened {
                    let h = match open_readonly_with_flash(env, path, *path_len) {
                        Ok(h) => h,
                        Err(e) => return fail_vfs(io, env, cx, e),
                    };
                    *fh = Some(h);
                    *opened = true;
                }
                loop {
                    if *pos < *len {
                        let slice = buf.get(usize::from(*pos)..usize::from(*len)).unwrap_or(&[]);
                        match io.poll_write(env, slice, cx) {
                            Poll::Ready(Ok(n)) => *pos += n as u8,
                            Poll::Ready(Err(e)) => {
                                close_opt_fh(env.vfs, fh);
                                return fail_shell(io, env, cx, e);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                        continue;
                    }
                    if *eof {
                        return Poll::Ready(0);
                    }
                    match read_source_or_stdin(*fh, io, env, buf, cx) {
                        Poll::Ready(Ok(0)) => {
                            *eof = true;
                            close_opt_fh(env.vfs, fh);
                        }
                        Poll::Ready(Ok(n)) => {
                            *pos = 0;
                            *len = n as u8;
                        }
                        Poll::Ready(Err(e)) => {
                            close_opt_fh(env.vfs, fh);
                            return fail_shell(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
            Self::Ls(t) => t.poll_step(io, env, cx),
            Self::Jobs(t) => t.poll_step(io, env, cx),
            Self::Echo { buf, len, pos } => {
                write_slice_step(io, env, buf, usize::from(*len), pos, cx)
            }
            Self::Uptime {
                buf,
                len,
                pos,
                built,
            } => {
                if !*built {
                    *built = true;
                    let ms = env.dev.hal.clock().now_us() / 1_000;
                    let mut n = 0usize;
                    push_bytes(buf, &mut n, b"up ");
                    push_u64_dec(buf, &mut n, ms);
                    push_bytes(buf, &mut n, b"ms\n");
                    *len = n as u16;
                }
                write_slice_step(io, env, buf, usize::from(*len), pos, cx)
            }
        }
    }
}

pub(crate) struct WatchTask {
    interval_us: u64,
    deadline_us: u64,
    token: Option<usize>,
    waiting: bool,
    sub: WatchSub,
}

fn build_watch_echo(cmd: &ExpandedCommand) -> Result<WatchSub, &'static str> {
    let mut no_nl = false;
    let mut start = 3usize;
    if cmd.arg(3) == Some("-n") {
        no_nl = true;
        start = 4;
    }
    let mut buf = [0u8; WATCH_ECHO_MAX];
    let mut len = 0usize;
    for i in start..cmd.argc() {
        let arg = cmd.arg(i).unwrap_or("");
        if i > start {
            push_watch_echo(&mut buf, &mut len, b" ")?;
        }
        push_watch_echo(&mut buf, &mut len, arg.as_bytes())?;
    }
    if !no_nl {
        push_watch_echo(&mut buf, &mut len, b"\n")?;
    }
    Ok(WatchSub::Echo {
        buf,
        len: len as u16,
        pos: 0,
    })
}

fn push_watch_echo(
    buf: &mut [u8; WATCH_ECHO_MAX],
    len: &mut usize,
    src: &[u8],
) -> Result<(), &'static str> {
    if *len + src.len() > WATCH_ECHO_MAX {
        return Err("watch: echo too long\n");
    }
    push_bytes(buf, len, src);
    Ok(())
}

pub(crate) fn build_watch(cmd: &ExpandedCommand) -> Result<WatchTask, &'static str> {
    let usage = "usage: watch <ms> <cmd> [args...]\n";
    let Some(ms_arg) = cmd.arg(1) else {
        return Err(usage);
    };
    if ms_arg.starts_with('-') {
        return Err(usage);
    }
    let interval_us = parse_ms_arg(ms_arg, usage)?;
    let Some(sub_name) = cmd.arg(2) else {
        return Err(usage);
    };
    let sub = match sub_name {
        "cat" => {
            let Some(p) = cmd.arg(3) else {
                return Err("usage: watch <ms> cat <path>\n");
            };
            if cmd.argc() != 4 || p.starts_with('-') {
                return Err("usage: watch <ms> cat <path>\n");
            }
            let mut path = [0u8; MAX_PATH_LEN];
            let path_len = copy_path_into(&mut path, p)?;
            WatchSub::Cat {
                path,
                path_len,
                fh: None,
                buf: [0; 48],
                pos: 0,
                len: 0,
                opened: false,
                eof: false,
            }
        }
        "ls" => {
            if cmd.argc() > 4 {
                return Err("usage: ls [path]\n");
            }
            WatchSub::Ls(build_ls_opt(cmd.arg(3))?)
        }
        "jobs" => {
            if cmd.argc() > 3 {
                return Err("usage: jobs\n");
            }
            WatchSub::Jobs(JobsTask::new())
        }
        "echo" => build_watch_echo(cmd)?,
        "uptime" => {
            if cmd.argc() > 3 {
                return Err("usage: uptime\n");
            }
            WatchSub::Uptime {
                buf: [0; 32],
                len: 0,
                pos: 0,
                built: false,
            }
        }
        _ => return Err("watch: unsupported command\n"),
    };
    Ok(WatchTask {
        interval_us,
        deadline_us: 0,
        token: None,
        waiting: false,
        sub,
    })
}

impl WatchTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        if self.waiting {
            let now = env.dev.hal.clock().now_us();
            if now < self.deadline_us {
                let _ = env.dev.timers.arm_or_update(
                    &mut self.token,
                    self.deadline_us,
                    cx.waker().clone(),
                );
                return Poll::Pending;
            }
            self.waiting = false;
        }
        match self.sub.poll_tick(io, env, cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(0) => {
                self.sub.reset();
                let deadline = env
                    .dev
                    .hal
                    .clock()
                    .now_us()
                    .saturating_add(self.interval_us);
                self.deadline_us = deadline;
                self.waiting = true;
                let _ = env
                    .dev
                    .timers
                    .arm_or_update(&mut self.token, deadline, cx.waker().clone());
                Poll::Pending
            }
            Poll::Ready(code) => {
                self.on_cancel(env.vfs, env.dev.timers);
                Poll::Ready(code)
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs, timers: &TimerQueue) {
        timers.cancel_token(&mut self.token);
        self.sub.on_cancel(vfs);
    }
}
