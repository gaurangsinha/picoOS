use core::task::Context;

use pico_exec::TimerQueue;
use pico_hal_traits::HalBundle;
use pico_pipe::PipePool;
use pico_vfs::{DevContext, MountFs, Vfs};

use crate::ast::MAX_PIPELINE_STAGES;
use crate::env::EnvTable;
use crate::io::{ExecEnv, JobSummary, OutputSink, ShellError, StageIo, StageTask, MAX_JOBS};

pub(crate) struct StageEntry<T> {
    pub(crate) task: T,
    pub(crate) io: StageIo,
    pub(crate) done: bool,
}

/// Shared execution container for one active pipeline (top-level job or `$(...)` subshell).
pub(crate) struct PipelineRun<T> {
    pub(crate) stages: [Option<StageEntry<T>>; MAX_PIPELINE_STAGES],
    pub(crate) stage_count: u8,
    pub(crate) last_exit: u8,
}

pub(crate) fn reborrow_etc<'a, 'm>(
    etc: &'a mut Option<&mut (dyn MountFs + 'm)>,
) -> Option<&'a mut (dyn MountFs + 'm)> {
    match etc {
        Some(fs) => Some(*fs),
        None => None,
    }
}

impl<T> PipelineRun<T> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll_step<'m, H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        dev: &mut DevContext<'_, H>,
        pipes: &PipePool,
        env_table: &mut EnvTable,
        console_out: &mut dyn OutputSink,
        jobs_snapshot: &[Option<JobSummary>; MAX_JOBS],
        kill_request: &mut Option<u8>,
        cx: &mut Context<'_>,
    ) -> Option<u8>
    where
        T: StageTask<H>,
    {
        let total = usize::from(self.stage_count);
        let mut all_done = true;

        for (idx, slot) in self.stages.iter_mut().enumerate() {
            let Some(entry) = slot.as_mut() else {
                continue;
            };
            if entry.done {
                continue;
            }
            let poll_res = {
                let mut exec_env = ExecEnv {
                    vfs,
                    etc: reborrow_etc(&mut etc),
                    dev,
                    pipes,
                    env: env_table,
                    console_out,
                    jobs_snapshot,
                    kill_request,
                };
                entry.task.poll_step(&mut entry.io, &mut exec_env, cx)
            };
            match poll_res {
                core::task::Poll::Ready(code) => {
                    entry.done = true;
                    entry.io.close_handles(vfs, pipes);
                    if idx + 1 == total {
                        self.last_exit = code;
                    }
                }
                core::task::Poll::Pending => {
                    all_done = false;
                }
            }
        }

        if all_done {
            Some(self.last_exit)
        } else {
            None
        }
    }

    pub(crate) fn cancel_all<H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        pipes: &PipePool,
        timers: &TimerQueue,
    ) where
        T: StageTask<H>,
    {
        for slot in &mut self.stages {
            if let Some(mut entry) = slot.take() {
                if !entry.done {
                    entry.task.on_cancel(vfs, timers);
                }
                entry.io.close_handles(vfs, pipes);
            }
        }
        self.stage_count = 0;
        self.last_exit = 0;
    }
}

pub(crate) struct JobPollOutcome {
    pub(crate) foreground_exit: Option<u8>,
    pub(crate) foreground_active: bool,
}

struct JobSlot<T> {
    occupied: bool,
    id: u8,
    background: bool,
    summary: JobSummary,
    run: PipelineRun<T>,
}

/// Fixed 6-slot foreground/background shell job table.
pub struct JobTable<T> {
    slots: [JobSlot<T>; MAX_JOBS],
}

impl<T> Default for JobTable<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> JobTable<T> {
    /// Creates an empty 6-slot job table.
    pub const fn new() -> Self {
        Self {
            slots: [const {
                JobSlot {
                    occupied: false,
                    id: 0,
                    background: false,
                    summary: JobSummary {
                        id: 0,
                        background: false,
                        stage_count: 0,
                        label: [0; crate::io::MAX_JOB_CMD_LEN],
                        label_len: 0,
                    },
                    run: PipelineRun {
                        stages: [const { None }; MAX_PIPELINE_STAGES],
                        stage_count: 0,
                        last_exit: 0,
                    },
                }
            }; MAX_JOBS],
        }
    }

    /// Returns the number of currently active foreground/background jobs.
    pub fn active_count(&self) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if slot.occupied {
                count += 1;
            }
        }
        count
    }

    /// Returns true if a non-background job is currently running.
    pub fn has_foreground(&self) -> bool {
        for slot in &self.slots {
            if slot.occupied && !slot.background {
                return true;
            }
        }
        false
    }

    /// Returns a snapshot of active job summaries suitable for `jobs` and `kill`.
    pub fn snapshots(&self) -> [Option<JobSummary>; MAX_JOBS] {
        let mut out = [None; MAX_JOBS];
        for (dst, slot) in out.iter_mut().zip(self.slots.iter()) {
            if slot.occupied {
                *dst = Some(slot.summary);
            }
        }
        out
    }

    pub(crate) fn spawn(
        &mut self,
        background: bool,
        label: &str,
        run: PipelineRun<T>,
    ) -> Result<u8, ShellError> {
        let stage_count = run.stage_count;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if !slot.occupied {
                let job_id = (idx + 1) as u8;
                slot.occupied = true;
                slot.id = job_id;
                slot.background = background;
                slot.summary = JobSummary::from_raw(job_id, background, stage_count, label);
                slot.run = run;
                return Ok(job_id);
            }
        }
        Err(ShellError::JobTableFull)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll_all<'m, H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        dev: &mut DevContext<'_, H>,
        pipes: &PipePool,
        env_table: &mut EnvTable,
        console_out: &mut dyn OutputSink,
        cx: &mut Context<'_>,
    ) -> JobPollOutcome
    where
        T: StageTask<H>,
    {
        let snapshots = self.snapshots();
        let mut kill_request: Option<u8> = None;
        let mut foreground_exit: Option<u8> = None;
        let mut foreground_active = false;

        for slot in &mut self.slots {
            if !slot.occupied {
                continue;
            }
            if let Some(code) = slot.run.poll_step(
                vfs,
                reborrow_etc(&mut etc),
                dev,
                pipes,
                env_table,
                console_out,
                &snapshots,
                &mut kill_request,
                cx,
            ) {
                let is_bg = slot.background;
                slot.run.cancel_all(vfs, pipes, dev.timers);
                slot.occupied = false;
                if !is_bg {
                    foreground_exit = Some(code);
                }
            } else if !slot.background {
                foreground_active = true;
            }
        }

        if let Some(target_id) = kill_request {
            let _ = self.cancel_job(target_id, vfs, pipes, dev.timers);
        }

        JobPollOutcome {
            foreground_exit,
            foreground_active,
        }
    }

    /// Cancels only the active foreground job, leaving all `&` background jobs intact.
    pub fn cancel_foreground<H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        pipes: &PipePool,
        timers: &TimerQueue,
    ) -> bool
    where
        T: StageTask<H>,
    {
        for slot in &mut self.slots {
            if slot.occupied && !slot.background {
                slot.run.cancel_all(vfs, pipes, timers);
                slot.occupied = false;
                return true;
            }
        }
        false
    }

    /// Cancels a specific job by 1-based job `id`, returning `true` if found and cancelled.
    pub fn cancel_job<H: HalBundle>(
        &mut self,
        id: u8,
        vfs: &mut Vfs,
        pipes: &PipePool,
        timers: &TimerQueue,
    ) -> bool
    where
        T: StageTask<H>,
    {
        for slot in &mut self.slots {
            if slot.occupied && slot.id == id {
                slot.run.cancel_all(vfs, pipes, timers);
                slot.occupied = false;
                return true;
            }
        }
        false
    }
}
