#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

mod common;
mod fs_tools;
mod stream_tools;
mod sys_tools;

use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::HalBundle;
use pico_shell::{CommandFactory, ExecEnv, ExpandedCommand, ShellError, StageIo, StageTask};
use pico_vfs::Vfs;

use common::fail_msg;
use fs_tools::{build_cp, build_ls, build_simple_fs, CpTask, LsTask, SimpleFsOp, SimpleFsTask};
use stream_tools::{
    build_cat, build_echo, build_head, build_tail, build_tee, CatTask, EchoTask, HeadTask,
    TailTask, TeeTask,
};
use sys_tools::{
    build_free, build_help, build_jobs, build_kill, build_reboot, build_sleep, build_uptime,
    HelpTask, JobsTask, KillTask, SleepTask, SysTask,
};

/// Sorted list of all 17 built-in UNIX tools registered in `/bin`.
pub const TOOL_NAMES: &[&str] = &[
    "cat", "cp", "echo", "free", "head", "help", "jobs", "kill", "ls", "mkdir", "reboot", "rm",
    "sleep", "stat", "tail", "tee", "uptime",
];

/// Concrete compact task state machine for any built-in `pico-tools` command.
pub struct ToolTask(ToolKind);

enum ToolKind {
    Fail(&'static str),
    Echo(EchoTask),
    Cat(CatTask),
    Tee(TeeTask),
    Head(HeadTask),
    Tail(TailTask),
    Ls(LsTask),
    Cp(CpTask),
    SimpleFs(SimpleFsTask),
    Jobs(JobsTask),
    Kill(KillTask),
    Sleep(SleepTask),
    Sys(SysTask),
    Help(HelpTask),
}

fn wrap_build<T, F>(res: Result<T, &'static str>, map: F) -> ToolTask
where
    F: FnOnce(T) -> ToolKind,
{
    match res {
        Ok(task) => ToolTask(map(task)),
        Err(msg) => ToolTask(ToolKind::Fail(msg)),
    }
}

impl<H: HalBundle> StageTask<H> for ToolTask {
    fn poll_step(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        match &mut self.0 {
            ToolKind::Fail(msg) => fail_msg(io, env, cx, msg.as_bytes()),
            ToolKind::Echo(t) => t.poll_step(io, env, cx),
            ToolKind::Cat(t) => t.poll_step(io, env, cx),
            ToolKind::Tee(t) => t.poll_step(io, env, cx),
            ToolKind::Head(t) => t.poll_step(io, env, cx),
            ToolKind::Tail(t) => t.poll_step(io, env, cx),
            ToolKind::Ls(t) => t.poll_step(io, env, cx),
            ToolKind::Cp(t) => t.poll_step(io, env, cx),
            ToolKind::SimpleFs(t) => t.poll_step(io, env, cx),
            ToolKind::Jobs(t) => t.poll_step(io, env, cx),
            ToolKind::Kill(t) => t.poll_step(io, env, cx),
            ToolKind::Sleep(t) => t.poll_step(env, cx),
            ToolKind::Sys(t) => t.poll_step(io, env, cx),
            ToolKind::Help(t) => t.poll_step(io, env, cx),
        }
    }

    fn on_cancel(&mut self, vfs: &mut Vfs, timers: &TimerQueue) {
        match &mut self.0 {
            ToolKind::Cat(t) => t.on_cancel(vfs),
            ToolKind::Tee(t) => t.on_cancel(vfs),
            ToolKind::Head(t) => t.on_cancel(vfs),
            ToolKind::Tail(t) => t.on_cancel(vfs),
            ToolKind::Cp(t) => t.on_cancel(vfs),
            ToolKind::Sleep(t) => t.on_cancel(timers),
            ToolKind::Fail(_)
            | ToolKind::Echo(_)
            | ToolKind::Ls(_)
            | ToolKind::SimpleFs(_)
            | ToolKind::Jobs(_)
            | ToolKind::Kill(_)
            | ToolKind::Sys(_)
            | ToolKind::Help(_) => {}
        }
    }
}

/// Command factory instantiating [`ToolTask`] instances for [`crate::TOOL_NAMES`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BuiltinFactory;

impl<H: HalBundle> CommandFactory<H> for BuiltinFactory {
    type Task = ToolTask;

    fn create(&self, cmd: &ExpandedCommand) -> Result<Self::Task, ShellError> {
        let Some(name) = cmd.name() else {
            return Err(ShellError::CommandNotFound);
        };
        let task = match name {
            "echo" => wrap_build(build_echo(cmd), ToolKind::Echo),
            "cat" => wrap_build(build_cat(cmd), ToolKind::Cat),
            "tee" => wrap_build(build_tee(cmd), ToolKind::Tee),
            "head" => wrap_build(build_head(cmd), ToolKind::Head),
            "tail" => wrap_build(build_tail(cmd), ToolKind::Tail),
            "ls" => wrap_build(build_ls(cmd), ToolKind::Ls),
            "cp" => wrap_build(build_cp(cmd), ToolKind::Cp),
            "mkdir" => wrap_build(
                build_simple_fs(SimpleFsOp::Mkdir, cmd, "usage: mkdir <path>\n"),
                ToolKind::SimpleFs,
            ),
            "rm" => wrap_build(
                build_simple_fs(SimpleFsOp::Rm, cmd, "usage: rm <path>\n"),
                ToolKind::SimpleFs,
            ),
            "stat" => wrap_build(
                build_simple_fs(SimpleFsOp::Stat, cmd, "usage: stat <path>\n"),
                ToolKind::SimpleFs,
            ),
            "jobs" => wrap_build(build_jobs(cmd), ToolKind::Jobs),
            "kill" => wrap_build(build_kill(cmd), ToolKind::Kill),
            "sleep" => wrap_build(build_sleep(cmd), ToolKind::Sleep),
            "uptime" => wrap_build(build_uptime(cmd), ToolKind::Sys),
            "free" => wrap_build(build_free(cmd), ToolKind::Sys),
            "reboot" => wrap_build(build_reboot(cmd), ToolKind::Sys),
            "help" => wrap_build(build_help(cmd), ToolKind::Help),
            _ => return Err(ShellError::CommandNotFound),
        };
        Ok(task)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use core::cell::Cell;
    use core::task::{Context, Poll, Waker};
    use std::string::String;
    use std::vec::Vec;

    use pico_exec::TimerQueue;
    use pico_hal_traits::{
        AdcBank, AdcChannel, Clock, ConsoleIo, EntropySource, FlashDevice, GpioBank, GpioEdge,
        GpioLevel, GpioMode, GpioPin, HalBundle, HalError, MemStats, NetControl, PwmBank,
        RebootMode, SysControl, WifiCommand, WifiState,
    };
    use pico_pipe::{PipeError, PipePool};
    use pico_shell::{OutputSink, Shell, ShellError, ShellPoll};
    use pico_vfs::{DevContext, Vfs};

    use super::*;

    struct MockClock {
        us: Cell<u64>,
    }
    impl Clock for MockClock {
        fn now_us(&self) -> u64 {
            self.us.get()
        }
        fn wall_epoch_secs(&self) -> Option<u64> {
            None
        }
        fn set_wall_epoch_secs(&mut self, _epoch_secs: u64) {}
    }

    struct MockGpio {
        wl0: GpioLevel,
        p22_mode: GpioMode,
        p22_level: GpioLevel,
    }
    impl GpioBank for MockGpio {
        fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError> {
            if pin == GpioPin::User(22) {
                self.p22_mode = mode;
            }
            Ok(())
        }
        fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError> {
            if pin == GpioPin::User(22) {
                Ok(self.p22_mode)
            } else {
                Ok(GpioMode::Output)
            }
        }
        fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError> {
            match pin {
                GpioPin::WlLed => Ok(self.wl0),
                GpioPin::User(22) => Ok(self.p22_level),
                GpioPin::User(_) => Ok(GpioLevel::Low),
            }
        }
        fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
            match pin {
                GpioPin::WlLed => self.wl0 = level,
                GpioPin::User(22) => self.p22_level = level,
                GpioPin::User(_) => {}
            }
            Ok(())
        }
        fn poll_edge(
            &mut self,
            _pin: GpioPin,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<GpioEdge, HalError>> {
            Poll::Pending
        }
    }

    struct MockPwm;
    impl PwmBank for MockPwm {
        fn set_freq_hz(&mut self, _ch: u8, _hz: u32) -> Result<(), HalError> {
            Ok(())
        }
        fn freq_hz(&self, _ch: u8) -> Result<u32, HalError> {
            Ok(1000)
        }
        fn set_duty(&mut self, _ch: u8, _d: u16) -> Result<(), HalError> {
            Ok(())
        }
        fn duty(&self, _ch: u8) -> Result<u16, HalError> {
            Ok(0)
        }
        fn set_enabled(&mut self, _ch: u8, _en: bool) -> Result<(), HalError> {
            Ok(())
        }
        fn is_enabled(&self, _ch: u8) -> Result<bool, HalError> {
            Ok(false)
        }
    }

    struct MockAdc;
    impl AdcBank for MockAdc {
        fn read_millivolts(&mut self, _ch: AdcChannel) -> Result<u16, HalError> {
            Ok(0)
        }
        fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
            Ok(250)
        }
    }

    struct MockFlash {
        data: Vec<u8>,
        fail_erase: bool,
    }
    impl MockFlash {
        fn empty() -> Self {
            Self {
                data: Vec::new(),
                fail_erase: false,
            }
        }
    }
    impl FlashDevice for MockFlash {
        fn total_size(&self) -> usize {
            self.data.len()
        }
        fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
            pico_hal_traits::validate_flash_read(offset, buf.len(), self.data.len())?;
            buf.copy_from_slice(&self.data[offset..offset + buf.len()]);
            Ok(())
        }
        fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
            pico_hal_traits::validate_flash_program(offset, data.len(), self.data.len())?;
            for (d, &s) in self.data[offset..offset + data.len()]
                .iter_mut()
                .zip(data.iter())
            {
                *d &= s;
            }
            Ok(())
        }
        fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
            if self.fail_erase {
                return Err(HalError::IoError);
            }
            pico_hal_traits::validate_flash_erase(offset, self.data.len())?;
            self.data[offset..offset + pico_hal_traits::FLASH_SECTOR_SIZE]
                .fill(pico_hal_traits::FLASH_ERASED_BYTE);
            Ok(())
        }
    }

    struct MockConsole {
        read_pending: bool,
        read_err: bool,
        read_byte: Option<u8>,
        write_pending: bool,
        write_err: bool,
    }
    impl ConsoleIo for MockConsole {
        fn poll_read(
            &mut self,
            b: &mut [u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            if self.read_pending {
                self.read_pending = false;
                return Poll::Pending;
            }
            if self.read_err {
                return Poll::Ready(Err(HalError::IoError));
            }
            if let Some(byte) = self.read_byte.take() {
                if let Some(first) = b.first_mut() {
                    *first = byte;
                    return Poll::Ready(Ok(1));
                }
            }
            Poll::Ready(Ok(0))
        }
        fn poll_write(&mut self, d: &[u8], _cx: &mut Context<'_>) -> Poll<Result<usize, HalError>> {
            if self.write_pending {
                self.write_pending = false;
                return Poll::Pending;
            }
            if self.write_err {
                return Poll::Ready(Err(HalError::IoError));
            }
            Poll::Ready(Ok(d.len()))
        }
        fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
            Poll::Ready(Ok(()))
        }
    }

    struct MockEntropy;
    impl EntropySource for MockEntropy {
        fn fill_bytes(&mut self, _out: &mut [u8]) -> Result<(), HalError> {
            Ok(())
        }
    }

    struct MockSys {
        reboot_mode: Option<RebootMode>,
        fail_reboot: bool,
    }
    impl SysControl for MockSys {
        fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError> {
            if self.fail_reboot {
                return Err(HalError::Busy);
            }
            self.reboot_mode = Some(mode);
            Ok(())
        }
        fn feed_watchdog(&mut self) {}
        fn mem_stats(&self) -> MemStats {
            MemStats {
                tasks_used: 2,
                tasks_cap: 32,
                pipes_used: 0,
                pipes_cap: 8,
                tmp_bytes_used: 0,
                tmp_bytes_cap: 16384,
                flash_sectors_used: 4,
                flash_sectors_cap: 256,
            }
        }
    }

    struct MockNet;
    impl NetControl for MockNet {
        fn wifi_state(&self) -> WifiState {
            WifiState::Down
        }
        fn write_scan_report(&mut self, _out: &mut [u8]) -> Result<usize, HalError> {
            Ok(0)
        }
        fn wifi_ctl(&mut self, _cmd: WifiCommand) -> Result<(), HalError> {
            Ok(())
        }
    }

    struct MockHal {
        clock: MockClock,
        gpio: MockGpio,
        pwm: MockPwm,
        adc: MockAdc,
        flash: MockFlash,
        console: MockConsole,
        entropy: MockEntropy,
        sys: MockSys,
        net: MockNet,
    }

    impl MockHal {
        fn new() -> Self {
            Self {
                clock: MockClock { us: Cell::new(0) },
                gpio: MockGpio {
                    wl0: GpioLevel::Low,
                    p22_mode: GpioMode::Input,
                    p22_level: GpioLevel::Low,
                },
                pwm: MockPwm,
                adc: MockAdc,
                flash: MockFlash::empty(),
                console: MockConsole {
                    read_pending: false,
                    read_err: false,
                    read_byte: None,
                    write_pending: false,
                    write_err: false,
                },
                entropy: MockEntropy,
                sys: MockSys {
                    reboot_mode: None,
                    fail_reboot: false,
                },
                net: MockNet,
            }
        }
    }

    impl HalBundle for MockHal {
        type Clock = MockClock;
        type Gpio = MockGpio;
        type Pwm = MockPwm;
        type Adc = MockAdc;
        type Flash = MockFlash;
        type Console = MockConsole;
        type Entropy = MockEntropy;
        type Sys = MockSys;
        type Net = MockNet;
        fn clock(&self) -> &Self::Clock {
            &self.clock
        }
        fn clock_mut(&mut self) -> &mut Self::Clock {
            &mut self.clock
        }
        fn gpio(&self) -> &Self::Gpio {
            &self.gpio
        }
        fn gpio_mut(&mut self) -> &mut Self::Gpio {
            &mut self.gpio
        }
        fn pwm(&self) -> &Self::Pwm {
            &self.pwm
        }
        fn pwm_mut(&mut self) -> &mut Self::Pwm {
            &mut self.pwm
        }
        fn adc_mut(&mut self) -> &mut Self::Adc {
            &mut self.adc
        }
        fn flash(&self) -> &Self::Flash {
            &self.flash
        }
        fn flash_mut(&mut self) -> &mut Self::Flash {
            &mut self.flash
        }
        fn console_mut(&mut self) -> &mut Self::Console {
            &mut self.console
        }
        fn entropy_mut(&mut self) -> &mut Self::Entropy {
            &mut self.entropy
        }
        fn sys(&self) -> &Self::Sys {
            &self.sys
        }
        fn sys_mut(&mut self) -> &mut Self::Sys {
            &mut self.sys
        }
        fn net(&self) -> &Self::Net {
            &self.net
        }
        fn net_mut(&mut self) -> &mut Self::Net {
            &mut self.net
        }
    }

    struct CaptureOut {
        bytes: Vec<u8>,
        pending_once: bool,
        fail_write: bool,
    }
    impl CaptureOut {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                pending_once: false,
                fail_write: false,
            }
        }
        fn str(&self) -> &str {
            core::str::from_utf8(&self.bytes).unwrap()
        }
    }
    impl OutputSink for CaptureOut {
        fn poll_write(
            &mut self,
            data: &[u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, ShellError>> {
            if self.pending_once {
                self.pending_once = false;
                return Poll::Pending;
            }
            if self.fail_write {
                return Poll::Ready(Err(ShellError::Pipe(PipeError::BrokenPipe)));
            }
            self.bytes.extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }
    }

    fn run_cmd_with_sink(
        shell: &mut Shell<ToolTask>,
        vfs: &mut Vfs,
        hal: &mut MockHal,
        timers: &TimerQueue,
        pipes: &PipePool,
        line: &str,
        out: &mut CaptureOut,
    ) -> Result<u8, ShellError> {
        shell.start_line(line)?;
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        for _ in 0..128 {
            let mut dev = DevContext {
                hal,
                timers,
                jobs_text: "",
            };
            match shell.poll(&BuiltinFactory, vfs, None, &mut dev, pipes, out, &mut cx)? {
                ShellPoll::Completed(code) => return Ok(code),
                ShellPoll::Pending => continue,
                ShellPoll::Idle => break,
            }
        }
        Ok(shell.env().last_status())
    }

    fn run_cmd(
        shell: &mut Shell<ToolTask>,
        vfs: &mut Vfs,
        hal: &mut MockHal,
        timers: &TimerQueue,
        pipes: &PipePool,
        line: &str,
    ) -> Result<(u8, String), ShellError> {
        shell.start_line(line)?;
        let mut out = CaptureOut::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        for _ in 0..128 {
            let mut dev = DevContext {
                hal,
                timers,
                jobs_text: "",
            };
            match shell.poll(
                &BuiltinFactory,
                vfs,
                None,
                &mut dev,
                pipes,
                &mut out,
                &mut cx,
            )? {
                ShellPoll::Completed(code) => return Ok((code, String::from(out.str()))),
                ShellPoll::Pending => continue,
                ShellPoll::Idle => break,
            }
        }
        Ok((shell.env().last_status(), String::from(out.str())))
    }

    #[test]
    fn task_size_and_stream_tools_cover_positive_edge_bad_flag_and_missing() {
        assert!(core::mem::size_of::<ToolTask>() <= 320);
        assert_eq!(TOOL_NAMES.len(), 17);

        let mut shell = Shell::<ToolTask>::new();
        let mut vfs = Vfs::new(TOOL_NAMES);
        let mut hal = MockHal::new();
        let timers = TimerQueue::new();
        let pipes = PipePool::new();

        // echo + -n + overflow
        let (c, out) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "echo a b").unwrap();
        assert_eq!((c, out.as_str()), (0, "a b\n"));
        let (c, out) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "echo -n x").unwrap();
        assert_eq!((c, out.as_str()), (0, "x"));
        shell.env_mut().set("B90", &"v".repeat(90)).unwrap();
        let (c, out) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo $B90 $B90 $B90",
        )
        .unwrap();
        assert_eq!(c, 1);
        assert!(out.contains("too long"));

        // tee & tee -a & cat (stdin + multi-file + bad flag + missing file)
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo 1 | tee /tmp/a > /tmp/b"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo 2 | tee -a /tmp/a > /tmp/null"
            )
            .unwrap()
            .0,
            0
        );
        let (c, out) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "cat /tmp/a /tmp/b",
        )
        .unwrap();
        assert_eq!((c, out.as_str()), (0, "1\n2\n1\n"));
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo hi | cat"
            )
            .unwrap(),
            (0, String::from("hi\n"))
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "cat -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat /tmp/missing"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "tee")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tee -x /tmp/a"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "tee -a -y")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo x | tee /no_dir/file"
            )
            .unwrap()
            .0,
            1
        );

        // head & tail: positive (-n N, default, stdin/file), N=0, ring wrap (>240 B), bad flags, missing file
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo l1 > /tmp/lines && echo l2 >> /tmp/lines && echo l3 >> /tmp/lines"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head -n 2 /tmp/lines"
            )
            .unwrap(),
            (0, String::from("l1\nl2\n"))
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo x | head -n 0"
            )
            .unwrap(),
            (0, String::new())
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat /tmp/lines | head"
            )
            .unwrap(),
            (0, String::from("l1\nl2\nl3\n"))
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "head -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "head -n")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head -n bad"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "head a b")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head /tmp/missing"
            )
            .unwrap()
            .0,
            1
        );

        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail -n 2 /tmp/lines"
            )
            .unwrap(),
            (0, String::from("l2\nl3\n"))
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo hi | tail -n 0"
            )
            .unwrap(),
            (0, String::new())
        );
        // Echo empty, overflow on space, overflow on newline
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "echo").unwrap(),
            (0, String::from("\n"))
        );
        shell.env_mut().set("V76", &"z".repeat(76)).unwrap();
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$V76 x"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$V76"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "cat \"\"")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat $B90 $B90 $B90"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "tee -a")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head -n 2 -x"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail -n 2 a b"
            )
            .unwrap()
            .0,
            1
        );
        // Write > 240 B across multiple lines to force tail ring wraparound, plus <N lines & empty file
        run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo $B90 > /tmp/big && echo $B90 >> /tmp/big && echo $B90 >> /tmp/big && echo tail1 >> /tmp/big && echo tail2 >> /tmp/big && echo -n > /tmp/empty",
        )
        .unwrap();
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat /tmp/big | tail -n 2"
            )
            .unwrap(),
            (0, String::from("tail1\ntail2\n"))
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail -n 10 /tmp/lines"
            )
            .unwrap(),
            (0, String::from("l1\nl2\nl3\n"))
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail /tmp/empty"
            )
            .unwrap(),
            (0, String::new())
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "tail -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail /tmp/missing"
            )
            .unwrap()
            .0,
            1
        );
    }

    #[test]
    fn fs_and_sys_tools_cover_all_17_tools_and_error_cases() {
        let mut shell = Shell::<ToolTask>::new();
        let mut vfs = Vfs::new(TOOL_NAMES);
        let mut hal = MockHal::new();
        let timers = TimerQueue::new();
        let pipes = PipePool::new();

        // ls /bin must enumerate all 17 exact tools
        let (c, bin_list) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls /bin").unwrap();
        assert_eq!(c, 0);
        let listed: Vec<&str> = bin_list.lines().collect();
        assert_eq!(listed, TOOL_NAMES);

        // ls / , ls /dev , ls file , ls bad , mkdir , cp , stat , rm
        assert!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls /")
                .unwrap()
                .1
                .contains("dev/")
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls a b")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "ls /missing"
            )
            .unwrap()
            .0,
            1
        );

        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "mkdir /tmp/sub"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "mkdir /tmp/sub"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "mkdir")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "mkdir -x")
                .unwrap()
                .0,
            1
        );

        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo hi > /tmp/sub/f"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "ls /tmp/sub/f"
            )
            .unwrap(),
            (0, String::from("f\n"))
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/sub/f /tmp/sub/f2"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat /tmp/sub/f2"
            )
            .unwrap(),
            (0, String::from("hi\n"))
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "cp")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp -x /tmp/sub/f /tmp/z"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/sub/f"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/missing /tmp/z"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/sub/f /missing/z"
            )
            .unwrap()
            .0,
            1
        );

        let (c, st_f) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "stat /tmp/sub/f",
        )
        .unwrap();
        assert_eq!((c, st_f.as_str()), (0, "kind=file size=3 mode=rw\n"));
        let (_, st_dir) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "stat /bin").unwrap();
        assert!(st_dir.contains("kind=dir") && st_dir.contains("mode=r-"));
        let (_, st_dev) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "stat /dev/gpio/22/val",
        )
        .unwrap();
        assert!(st_dev.contains("kind=dev") && st_dev.contains("mode=rw"));
        let (_, st_ro_wo) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "stat /dev/sys/reboot",
        )
        .unwrap();
        assert!(st_ro_wo.contains("mode=-w"));
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "stat /missing"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "stat -x")
                .unwrap()
                .0,
            1
        );

        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "rm /tmp/sub/f2"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "rm /tmp/sub/f2"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "rm")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "rm /tmp/sub/f"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "rm /tmp/sub"
            )
            .unwrap()
            .0,
            0
        );

        // uptime + free + help + reboot
        hal.clock.us.set(1_005_000);
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "uptime").unwrap(),
            (0, String::from("1.005s\n"))
        );
        hal.clock.us.set(2_120_000);
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "uptime").unwrap(),
            (0, String::from("2.120s\n"))
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "uptime -x")
                .unwrap()
                .0,
            1
        );

        let (c, free_out) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "free").unwrap();
        assert_eq!(c, 0);
        assert!(free_out.contains("tasks: 2/32"));
        assert!(free_out.contains("pipes: 0/8"));
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "free -x")
                .unwrap()
                .0,
            1
        );

        let (c, help_out) =
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "help").unwrap();
        assert_eq!(c, 0);
        assert!(help_out.contains("ls [path]") && help_out.contains("reboot [mode]"));
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "help -x")
                .unwrap()
                .0,
            1
        );

        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "reboot")
                .unwrap()
                .0,
            0
        );
        assert_eq!(hal.sys.reboot_mode, Some(RebootMode::Now));
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "reboot bootsel"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(hal.sys.reboot_mode, Some(RebootMode::Bootsel));
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "reboot bad"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "reboot a b"
            )
            .unwrap()
            .0,
            1
        );
        hal.sys.fail_reboot = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "reboot now"
            )
            .unwrap()
            .0,
            1
        );
        hal.sys.fail_reboot = false;

        // Mounted flashfs: `free` reports live flash sectors and `reboot factory-reset` wipes /etc
        let mut fl_hal = MockHal::new();
        fl_hal.flash.data =
            std::vec![pico_hal_traits::FLASH_ERASED_BYTE; pico_hal_traits::FLASH_SECTOR_SIZE * 4];
        let mut fl_vfs = Vfs::new(TOOL_NAMES);
        fl_vfs.mount_etc(&mut fl_hal.flash).unwrap();
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut fl_vfs,
                &mut fl_hal,
                &timers,
                &pipes,
                "echo hi > /etc/keep"
            )
            .unwrap()
            .0,
            0
        );
        let (fc, fout) = run_cmd(
            &mut shell,
            &mut fl_vfs,
            &mut fl_hal,
            &timers,
            &pipes,
            "free",
        )
        .unwrap();
        assert_eq!(fc, 0);
        assert!(fout.contains("flash: 1/4 sectors"), "fout={fout}");
        fl_hal.flash.fail_erase = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut fl_vfs,
                &mut fl_hal,
                &timers,
                &pipes,
                "reboot factory-reset"
            )
            .unwrap()
            .0,
            1
        );
        fl_hal.flash.fail_erase = false;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut fl_vfs,
                &mut fl_hal,
                &timers,
                &pipes,
                "reboot factory-reset"
            )
            .unwrap()
            .0,
            0
        );
        assert_eq!(fl_hal.sys.reboot_mode, Some(RebootMode::FactoryReset));
        assert!(fl_vfs.stat("/", "/etc/keep", None).is_err());

        // sleep + jobs + kill + Ctrl-C on_cancel
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep 0")
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep 0ms")
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep -1")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep badms"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep 1s &"
            )
            .unwrap()
            .0,
            0
        );
        let (_, jout) = run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "jobs").unwrap();
        assert!(jout.contains("[1] bg sleep 1s"));
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "jobs -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill 0")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill bad")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill 9")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill %1")
                .unwrap()
                .0,
            0
        );
        assert_eq!(shell.jobs().active_count(), 0);

        // Exercise sleep completion across Pending -> advance clock -> Ready(0)
        shell.start_line("sleep 10ms").unwrap();
        let mut sink = CaptureOut::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        for _ in 0..2 {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            let _ = shell.poll(
                &BuiltinFactory,
                &mut vfs,
                None,
                &mut dev,
                &pipes,
                &mut sink,
                &mut cx,
            );
        }
        hal.clock.us.set(hal.clock.now_us() + 20_000);
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "",
        };
        assert_eq!(
            shell.poll(
                &BuiltinFactory,
                &mut vfs,
                None,
                &mut dev,
                &pipes,
                &mut sink,
                &mut cx
            ),
            Ok(ShellPoll::Completed(0))
        );

        // Check ShellCommandNotFound + CommandFactory with no command name
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "unknown_tool"
            ),
            Err(ShellError::CommandNotFound)
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "FOO=1 | cat"
            ),
            Err(ShellError::CommandNotFound)
        );

        // Additional flag/path errors: bare ls, cp bad second arg, cp long path, mkdir "", mkdir extra, rm -x, kill -x/extra, sleep extra/overflow/xms/xs, fg job in `jobs`
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls")
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "ls \"\"")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "mkdir \"\""
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "mkdir /tmp/a /tmp/b"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "rm -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/lines -x"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/lines /tmp/c extra"
            )
            .unwrap()
            .0,
            1
        );
        shell.env_mut().set("B90", &"v".repeat(90)).unwrap();
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp $B90$B90 /tmp/c"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/lines $B90$B90"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tee /tmp/a /tmp/b"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tee $B90$B90"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head $B90$B90"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail $B90$B90"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill -x")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "kill 1 2")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep 1 2")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep abc")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep xms")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, "sleep xs")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep 999999999999999999ms"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep 9999999999999999s"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep 999999999999999999"
            )
            .unwrap()
            .0,
            1
        );

        // Foreground job inside pipeline shows `fg ` in `jobs`
        let (_, fg_jobs) = run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "sleep 0 | jobs",
        )
        .unwrap();
        assert!(fg_jobs.contains("[1] fg "));

        // Pending + Err paths on ConsoleIo via /dev/console/usb0 for cp, tee, cat, head, tail
        run_cmd(
            &mut shell,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo data > /tmp/src_d",
        )
        .unwrap();
        hal.console.write_pending = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/src_d /dev/console/usb0"
            )
            .unwrap()
            .0,
            0
        );
        hal.console.write_err = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /tmp/src_d /dev/console/usb0"
            )
            .unwrap()
            .0,
            1
        );
        hal.console.write_err = false;

        hal.console.read_pending = true;
        hal.console.read_byte = Some(b'Z');
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /dev/console/usb0 /tmp/dst_d"
            )
            .unwrap()
            .0,
            0
        );
        hal.console.read_err = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cp /dev/console/usb0 /tmp/dst_d"
            )
            .unwrap()
            .0,
            1
        );
        hal.console.read_err = false;

        hal.console.write_pending = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo x | tee /dev/console/usb0"
            )
            .unwrap()
            .0,
            0
        );
        hal.console.write_err = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo x | tee /dev/console/usb0"
            )
            .unwrap()
            .0,
            1
        );
        hal.console.write_err = false;

        hal.console.read_err = true;
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "cat /dev/console/usb0"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "head /dev/console/usb0"
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(
            run_cmd(
                &mut shell,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "tail /dev/console/usb0"
            )
            .unwrap()
            .0,
            1
        );
        hal.console.read_err = false;

        // OutputSink PendingOnce + BrokenPipe Err on tools
        let mut sink_p = CaptureOut::new();
        for cmd_line in [
            "echo a",
            "cat /tmp/src_d",
            "echo a | tee /tmp/tp",
            "head /tmp/src_d",
            "tail /tmp/src_d",
            "ls /bin",
            "stat /tmp/src_d",
            "jobs",
            "uptime",
            "free",
            "help",
        ] {
            sink_p.pending_once = true;
            assert_eq!(
                run_cmd_with_sink(
                    &mut shell,
                    &mut vfs,
                    &mut hal,
                    &timers,
                    &pipes,
                    cmd_line,
                    &mut sink_p
                )
                .unwrap(),
                0
            );
        }
        for err_cmd in [
            "echo a",
            "cat /tmp/src_d",
            "echo a | tee /tmp/tp2",
            "head /tmp/src_d",
            "tail /tmp/src_d",
            "ls /bin",
            "stat /tmp/src_d",
            "help",
        ] {
            let mut fail_sink = CaptureOut::new();
            fail_sink.fail_write = true;
            assert_eq!(
                run_cmd_with_sink(
                    &mut shell,
                    &mut vfs,
                    &mut hal,
                    &timers,
                    &pipes,
                    err_cmd,
                    &mut fail_sink
                )
                .unwrap(),
                1
            );
        }

        // Ctrl-C cancelling open file/stream handles AND unpolled Open/Help stages via ToolTask::on_cancel
        for cancel_cmd in [
            "cat /dev/gpio/15/edge",
            "head /dev/gpio/15/edge",
            "tail /dev/gpio/15/edge",
            "cat /dev/gpio/15/edge | tee /tmp/c_tee",
            "cp /dev/gpio/15/edge /tmp/c_cp",
            "cp /tmp/src_d /tmp/cu | tee /tmp/cv | tail /tmp/src_d | help | echo $(sleep 1s)",
        ] {
            shell.start_line(cancel_cmd).unwrap();
            let mut csink = CaptureOut::new();
            for _ in 0..2 {
                let mut dev = DevContext {
                    hal: &mut hal,
                    timers: &timers,
                    jobs_text: "",
                };
                let _ = shell.poll(
                    &BuiltinFactory,
                    &mut vfs,
                    None,
                    &mut dev,
                    &pipes,
                    &mut csink,
                    &mut cx,
                );
            }
            assert!(shell.handle_ctrl_c::<MockHal>(&mut vfs, &pipes, &timers));
        }

        // Stdin redirection `< /dev/console/usb0` exercising io.poll_read Pending & Err on tee, head, tail, cat
        for cmd_in in [
            "cat < /dev/console/usb0",
            "head < /dev/console/usb0",
            "tail < /dev/console/usb0",
            "tee /tmp/rd_p < /dev/console/usb0",
        ] {
            hal.console.read_pending = true;
            hal.console.read_byte = Some(b'A');
            assert_eq!(
                run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, cmd_in)
                    .unwrap()
                    .0,
                0
            );
            hal.console.read_err = true;
            assert_eq!(
                run_cmd(&mut shell, &mut vfs, &mut hal, &timers, &pipes, cmd_in)
                    .unwrap()
                    .0,
                1
            );
            hal.console.read_err = false;
        }

        assert_eq!(pipes.active_count(), 0);
    }
}
