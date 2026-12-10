use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::{Clock, HalBundle, RebootMode, SysControl};
use pico_shell::{ExecEnv, ExpandedCommand, StageIo};
use pico_vfs::{parse_u64, parse_u8};

use crate::common::{fail_msg, fail_shell, fail_vfs, push_bytes, push_u64_dec, write_slice_step};

const HELP_LINES: &[&str] = &[
    "ls [path]        cat [file...]      echo [-n] [args]\n",
    "tee [-a] <file>  head [-n N] [file] tail [-n N] [file]\n",
    "cp <src> <dst>   rm <path>          mkdir <path>\n",
    "stat <path>      grep [-v] <pat>    cut [-d C] -f N\n",
    "tr [-d] <s1> [2] wc [-lwc] [file]   cmp [a] <op> <b>\n",
    "changed          debounce <ms>      toggle [file]\n",
    "watch <ms> <cmd> jobs               kill <id>\n",
    "sleep <dur>      sh <path>          uptime\n",
    "free             reboot [mode]      help\n",
];

pub(crate) fn check_no_args(
    cmd: &ExpandedCommand,
    usage: &'static str,
) -> Result<(), &'static str> {
    if cmd.argc() > 1 {
        return Err(usage);
    }
    Ok(())
}

pub(crate) struct JobsTask {
    built: bool,
    buf: [u8; 256],
    len: u16,
    pos: u16,
}

pub(crate) fn build_jobs(cmd: &ExpandedCommand) -> Result<JobsTask, &'static str> {
    check_no_args(cmd, "usage: jobs\n")?;
    Ok(JobsTask {
        built: false,
        buf: [0; 256],
        len: 0,
        pos: 0,
    })
}

impl JobsTask {
    pub(crate) const fn new() -> Self {
        Self {
            built: false,
            buf: [0; 256],
            len: 0,
            pos: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.built = false;
        self.pos = 0;
    }

    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        if !self.built {
            self.built = true;
            let mut len = 0usize;
            for summary in env.jobs_snapshot.iter().flatten() {
                push_bytes(&mut self.buf, &mut len, b"[");
                push_u64_dec(&mut self.buf, &mut len, u64::from(summary.id));
                push_bytes(&mut self.buf, &mut len, b"] ");
                let mode = if summary.background { "bg " } else { "fg " };
                push_bytes(&mut self.buf, &mut len, mode.as_bytes());
                push_bytes(&mut self.buf, &mut len, summary.label_str().as_bytes());
                push_bytes(&mut self.buf, &mut len, b"\n");
            }
            self.len = len as u16;
        }
        write_slice_step(io, env, &self.buf, usize::from(self.len), &mut self.pos, cx)
    }
}

pub(crate) struct KillTask {
    id: u8,
}

pub(crate) fn build_kill(cmd: &ExpandedCommand) -> Result<KillTask, &'static str> {
    let Some(arg1) = cmd.arg(1) else {
        return Err("usage: kill <id>\n");
    };
    if arg1.starts_with('-') || cmd.argc() != 2 {
        return Err("usage: kill <id>\n");
    }
    let clean = arg1.strip_prefix('%').unwrap_or(arg1);
    let id = parse_u8(clean).map_err(|_| "kill: invalid job id\n")?;
    if id == 0 {
        return Err("kill: invalid job id\n");
    }
    Ok(KillTask { id })
}

impl KillTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        for summary in env.jobs_snapshot.iter().flatten() {
            if summary.id == self.id {
                *env.kill_request = Some(self.id);
                return Poll::Ready(0);
            }
        }
        fail_msg(io, env, cx, b"kill: no such job\n")
    }
}

pub(crate) struct SleepTask {
    duration_us: u64,
    deadline_us: Option<u64>,
    token: Option<usize>,
}

pub(crate) fn build_sleep(cmd: &ExpandedCommand) -> Result<SleepTask, &'static str> {
    let Some(arg1) = cmd.arg(1) else {
        return Err("usage: sleep <ms|s>\n");
    };
    if arg1.starts_with('-') || cmd.argc() != 2 {
        return Err("usage: sleep <ms|s>\n");
    }
    let trimmed = arg1.trim();
    let duration_us = if let Some(ms_str) = trimmed.strip_suffix("ms") {
        let ms = parse_u64(ms_str).map_err(|_| "sleep: invalid duration\n")?;
        ms.checked_mul(1_000).ok_or("sleep: duration overflow\n")?
    } else if let Some(s_str) = trimmed.strip_suffix('s') {
        let secs = parse_u64(s_str).map_err(|_| "sleep: invalid duration\n")?;
        secs.checked_mul(1_000_000)
            .ok_or("sleep: duration overflow\n")?
    } else {
        let ms = parse_u64(trimmed).map_err(|_| "sleep: invalid duration\n")?;
        ms.checked_mul(1_000).ok_or("sleep: duration overflow\n")?
    };
    Ok(SleepTask {
        duration_us,
        deadline_us: None,
        token: None,
    })
}

impl SleepTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        let now = env.dev.hal.clock().now_us();
        let target = match self.deadline_us {
            Some(d) => d,
            None => {
                let d = now.saturating_add(self.duration_us);
                self.deadline_us = Some(d);
                d
            }
        };
        if now >= target {
            env.dev.timers.cancel_token(&mut self.token);
            return Poll::Ready(0);
        }
        let _ = env
            .dev
            .timers
            .arm_or_update(&mut self.token, target, cx.waker().clone());
        Poll::Pending
    }

    pub(crate) fn on_cancel(&mut self, timers: &TimerQueue) {
        timers.cancel_token(&mut self.token);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SysCmdKind {
    Uptime,
    Free,
    Reboot(RebootMode),
}

pub(crate) enum SysTask {
    Run(SysCmdKind),
    Flush { buf: [u8; 192], len: u16, pos: u16 },
}

pub(crate) fn build_uptime(cmd: &ExpandedCommand) -> Result<SysTask, &'static str> {
    check_no_args(cmd, "usage: uptime\n")?;
    Ok(SysTask::Run(SysCmdKind::Uptime))
}

pub(crate) fn build_free(cmd: &ExpandedCommand) -> Result<SysTask, &'static str> {
    check_no_args(cmd, "usage: free\n")?;
    Ok(SysTask::Run(SysCmdKind::Free))
}

pub(crate) fn build_reboot(cmd: &ExpandedCommand) -> Result<SysTask, &'static str> {
    if cmd.argc() > 2 {
        return Err("usage: reboot [now|bootsel|--bootsel|factory-reset]\n");
    }
    let mode = if let Some(arg1) = cmd.arg(1) {
        if arg1 == "--bootsel" {
            RebootMode::Bootsel
        } else {
            RebootMode::parse(arg1).map_err(|_| "reboot: unknown mode\n")?
        }
    } else {
        RebootMode::Now
    };
    Ok(SysTask::Run(SysCmdKind::Reboot(mode)))
}

impl SysTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        match self {
            Self::Run(kind) => match *kind {
                SysCmdKind::Uptime => {
                    let ms = env.dev.hal.clock().now_ms();
                    let secs = ms / 1_000;
                    let rem = ms % 1_000;
                    let mut buf = [0u8; 192];
                    let mut len = 0usize;
                    push_u64_dec(&mut buf, &mut len, secs);
                    push_bytes(&mut buf, &mut len, b".");
                    if rem < 100 {
                        push_bytes(&mut buf, &mut len, b"0");
                    }
                    if rem < 10 {
                        push_bytes(&mut buf, &mut len, b"0");
                    }
                    push_u64_dec(&mut buf, &mut len, rem);
                    push_bytes(&mut buf, &mut len, b"s\n");
                    *self = Self::Flush {
                        buf,
                        len: len as u16,
                        pos: 0,
                    };
                    self.poll_step(io, env, cx)
                }
                SysCmdKind::Free => {
                    let mem = env.dev.hal.sys().mem_stats();
                    let (tmp_used, tmp_cap) = env.vfs.tmp_usage();
                    let pipes_used = env.pipes.active_count();
                    let pipes_cap = env.pipes.capacity();

                    let mut buf = [0u8; 192];
                    let mut len = 0usize;
                    push_ratio(
                        &mut buf,
                        &mut len,
                        b"tasks: ",
                        mem.tasks_used,
                        mem.tasks_cap,
                        b"\n",
                    );
                    push_ratio(&mut buf, &mut len, b"pipes: ", pipes_used, pipes_cap, b"\n");
                    push_ratio(&mut buf, &mut len, b"tmp:   ", tmp_used, tmp_cap, b" B\n");
                    let (flash_used, flash_cap) = env
                        .vfs
                        .etc_sector_usage()
                        .unwrap_or((mem.flash_sectors_used, mem.flash_sectors_cap));
                    push_ratio(
                        &mut buf,
                        &mut len,
                        b"flash: ",
                        flash_used,
                        flash_cap,
                        b" sectors\n",
                    );
                    *self = Self::Flush {
                        buf,
                        len: len as u16,
                        pos: 0,
                    };
                    self.poll_step(io, env, cx)
                }
                SysCmdKind::Reboot(mode) => {
                    let res = if mode == RebootMode::FactoryReset {
                        if let Err(e) = env.vfs.factory_reset_etc(env.dev.hal.flash_mut()) {
                            return fail_vfs(io, env, cx, e);
                        }
                        env.dev.hal.sys_mut().factory_reset()
                    } else {
                        env.dev.hal.sys_mut().request_reboot(mode)
                    };
                    match res {
                        Ok(()) => Poll::Ready(0),
                        Err(e) => fail_msg(io, env, cx, e.as_str().as_bytes()),
                    }
                }
            },
            Self::Flush { buf, len, pos } => {
                write_slice_step(io, env, buf, usize::from(*len), pos, cx)
            }
        }
    }
}

fn push_ratio(
    buf: &mut [u8],
    len: &mut usize,
    prefix: &[u8],
    used: usize,
    cap: usize,
    suffix: &[u8],
) {
    push_bytes(buf, len, prefix);
    push_u64_dec(buf, len, used as u64);
    push_bytes(buf, len, b"/");
    push_u64_dec(buf, len, cap as u64);
    push_bytes(buf, len, suffix);
}

pub(crate) struct HelpTask {
    line_idx: u8,
    col_pos: u8,
}

pub(crate) fn build_help(cmd: &ExpandedCommand) -> Result<HelpTask, &'static str> {
    check_no_args(cmd, "usage: help\n")?;
    Ok(HelpTask {
        line_idx: 0,
        col_pos: 0,
    })
}

impl HelpTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        while let Some(&line) = HELP_LINES.get(usize::from(self.line_idx)) {
            let bytes = line.as_bytes();
            let pos = usize::from(self.col_pos);
            if pos < bytes.len() {
                let slice = bytes.get(pos..).unwrap_or(&[]);
                match io.poll_write(env, slice, cx) {
                    Poll::Ready(Ok(n)) => self.col_pos += n as u8,
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                }
                continue;
            }
            self.line_idx += 1;
            self.col_pos = 0;
        }
        Poll::Ready(0)
    }
}
