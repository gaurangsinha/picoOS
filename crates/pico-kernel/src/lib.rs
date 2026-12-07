#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod tty;

use core::future::poll_fn;
use core::pin::pin;
use core::task::{Context, Poll};

use pico_exec::{Executor, TimerQueue};
use pico_hal_traits::{Clock, ConsoleIo, FlashDevice, HalBundle, SysControl, FLASH_SECTOR_SIZE};
use pico_pipe::PipePool;
use pico_shell::{JobSummary, ParseError, Shell, ShellError, ShellPoll, MAX_JOBS, MAX_LINE_LEN};
use pico_tools::{BuiltinFactory, ToolTask, TOOL_NAMES};
use pico_vfs::{DevContext, MountFs, NodeKind, TextBuf, Vfs};

pub use tty::{TtyEvent, VirtualTty, HISTORY_CAP, PROMPT, TX_RING_CAP};

/// Result returned by a single [`PicoKernel::poll_once`] or [`PicoKernel::run_until_idle`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KernelStep {
    pub rounds: usize,
    pub timers_fired: usize,
    pub next_deadline_us: Option<u64>,
    pub shell_busy: bool,
    pub eof_received: bool,
}

/// Top-level `picoOS` kernel assembling executor timers, VFS, pipes, shell, tools, and VT100 TTY.
pub struct PicoKernel<H: HalBundle> {
    hal: H,
    vfs: Vfs,
    pipes: PipePool,
    timers: TimerQueue,
    shell: Shell<ToolTask>,
    tty: VirtualTty,
    eof: bool,
}

impl<H: HalBundle> PicoKernel<H> {
    /// Creates a kernel instance mounting `/bin` tools, `/etc` flashfs (when flash has >= 2 sectors), and USB-CDC TTY.
    pub fn new(hal: H) -> Self {
        let mut kernel = Self {
            hal,
            vfs: Vfs::new(TOOL_NAMES),
            pipes: PipePool::new(),
            timers: TimerQueue::new(),
            shell: Shell::new(),
            tty: VirtualTty::new(),
            eof: false,
        };
        if kernel.hal.flash().total_size() >= FLASH_SECTOR_SIZE * 2 {
            let _ = kernel.vfs.mount_etc(kernel.hal.flash_mut());
        }
        kernel
    }

    /// Returns a shared reference to the underlying hardware bundle.
    pub fn hal(&self) -> &H {
        &self.hal
    }

    /// Returns a mutable reference to the underlying hardware bundle.
    pub fn hal_mut(&mut self) -> &mut H {
        &mut self.hal
    }

    /// Returns a shared reference to the unified VFS.
    pub fn vfs(&self) -> &Vfs {
        &self.vfs
    }

    /// Returns a mutable reference to the unified VFS.
    pub fn vfs_mut(&mut self) -> &mut Vfs {
        &mut self.vfs
    }

    /// Returns a shared reference to the shell evaluator and job table.
    pub fn shell(&self) -> &Shell<ToolTask> {
        &self.shell
    }

    /// Returns a shared reference to the VT100 TTY state.
    pub fn tty(&self) -> &VirtualTty {
        &self.tty
    }

    /// Returns true if the interactive console received `Ctrl-D` on an empty line.
    pub fn eof_received(&self) -> bool {
        self.eof
    }

    /// Returns the earliest armed microsecond timer deadline, if any.
    pub fn next_deadline_us(&mut self) -> Option<u64> {
        let now = self.hal.clock().now_us();
        let (_, next) = self.timers.fire_expired(now);
        next
    }

    /// Executes `/etc/init.sh` automatically if present, continuing cleanly if missing, broken, or hung.
    pub fn boot<'m>(
        &mut self,
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        max_rounds: usize,
    ) -> KernelStep {
        let has_init = match self.vfs.stat("/", "/etc/init.sh", etc.as_deref()) {
            Ok(stat) => stat.kind == NodeKind::File,
            Err(_) => false,
        };
        if has_init {
            let started = self
                .shell
                .start_script(
                    "/etc/init.sh",
                    &mut self.vfs,
                    etc.as_deref_mut(),
                    self.hal.flash_mut(),
                )
                .is_ok();
            if started {
                let step = self.run_until_idle(etc.as_deref_mut(), max_rounds);
                if self.shell.is_script_running() {
                    let _ = self
                        .shell
                        .handle_ctrl_c::<H>(&mut self.vfs, &self.pipes, &self.timers);
                    self.tty.write_str_crlf("init.sh: aborted\n");
                    self.tty.request_prompt();
                    return self.run_until_idle(etc, 8);
                }
                return step;
            }
        }
        self.run_until_idle(etc, max_rounds)
    }

    /// Executes one non-blocking kernel pass over timers, console RX/TX, and shell jobs.
    pub fn poll_once<'m>(
        &mut self,
        etc: Option<&mut (dyn MountFs + 'm)>,
        cx: &mut Context<'_>,
    ) -> KernelStep {
        let mut state = KernelParts {
            hal: &mut self.hal,
            vfs: &mut self.vfs,
            pipes: &self.pipes,
            timers: &self.timers,
            shell: &mut self.shell,
            tty: &mut self.tty,
            eof: &mut self.eof,
        };
        let (step, runnable) = state.poll_pass(etc, cx);
        if runnable {
            cx.waker().wake_by_ref();
        }
        step
    }

    /// Drives the kernel through a pinned [`pico_exec::Executor`] with a real waker until idle or `max_rounds`.
    pub fn run_until_idle<'m>(
        &mut self,
        etc: Option<&mut (dyn MountFs + 'm)>,
        max_rounds: usize,
    ) -> KernelStep {
        let mut last_step = KernelStep::default();
        let mut total_rounds = 0usize;
        let mut total_timers = 0usize;

        {
            let mut state = KernelParts {
                hal: &mut self.hal,
                vfs: &mut self.vfs,
                pipes: &self.pipes,
                timers: &self.timers,
                shell: &mut self.shell,
                tty: &mut self.tty,
                eof: &mut self.eof,
            };
            let null_clock = NullClock;
            let no_timers = TimerQueue::new();
            let mut exec = pin!(Executor::new());
            let mut cur_etc = etc;

            let _ = exec.as_mut().spawn(poll_fn(|cx| {
                let etc_arg = cur_etc.as_deref_mut();
                let (step, runnable) = state.poll_pass(etc_arg, cx);
                total_timers += step.timers_fired;
                total_rounds += 1;
                last_step = step;
                if runnable {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }));

            let _ = exec
                .as_mut()
                .run_until_idle(&null_clock, &no_timers, max_rounds);
        }

        last_step.rounds = total_rounds;
        last_step.timers_fired = total_timers;
        last_step
    }
}

struct NullClock;

impl Clock for NullClock {
    fn now_us(&self) -> u64 {
        0
    }

    fn wall_epoch_secs(&self) -> Option<u64> {
        None
    }

    fn set_wall_epoch_secs(&mut self, _epoch_secs: u64) {}
}

struct KernelParts<'a, H: HalBundle> {
    hal: &'a mut H,
    vfs: &'a mut Vfs,
    pipes: &'a PipePool,
    timers: &'a TimerQueue,
    shell: &'a mut Shell<ToolTask>,
    tty: &'a mut VirtualTty,
    eof: &'a mut bool,
}

impl<H: HalBundle> KernelParts<'_, H> {
    fn poll_pass<'m>(
        &mut self,
        etc: Option<&mut (dyn MountFs + 'm)>,
        cx: &mut Context<'_>,
    ) -> (KernelStep, bool) {
        self.hal.sys_mut().feed_watchdog();
        let now_us = self.hal.clock().now_us();
        let (timers_fired, next_deadline_us) = self.timers.fire_expired(now_us);
        let mut runnable = timers_fired > 0;

        let mut rx_buf = [0u8; 64];
        let rx_len = match self.hal.console_mut().poll_read(&mut rx_buf, cx) {
            Poll::Ready(Ok(n)) => n,
            Poll::Ready(Err(_)) | Poll::Pending => 0,
        };
        if rx_len > 0 {
            runnable = true;
            for &b in rx_buf.get(..rx_len).unwrap_or(&[]) {
                match self.tty.feed_byte(b, self.shell.is_busy()) {
                    TtyEvent::None => {}
                    TtyEvent::CtrlC => {
                        let _ = self
                            .shell
                            .handle_ctrl_c::<H>(self.vfs, self.pipes, self.timers);
                        self.tty.request_prompt();
                    }
                    TtyEvent::CtrlD => {
                        *self.eof = true;
                    }
                    TtyEvent::SubmitLine => {
                        let mut line_buf = [0u8; MAX_LINE_LEN];
                        let line_len = self.tty.take_submitted_line(&mut line_buf);
                        let line = core::str::from_utf8(line_buf.get(..line_len).unwrap_or(&[]))
                            .unwrap_or("");
                        match self.shell.start_line(line) {
                            Ok(()) => {}
                            Err(ShellError::Parse(ParseError::EmptyInput)) => {
                                self.tty.request_prompt();
                            }
                            Err(err) => {
                                self.tty.write_str_crlf("error: ");
                                self.tty.write_str_crlf(err.as_str());
                                self.tty.write_str_crlf("\n");
                                self.tty.request_prompt();
                            }
                        }
                    }
                }
            }
        }

        let jobs_text_buf = format_jobs_snapshot(&self.shell.jobs().snapshots());
        let mut dev = DevContext {
            hal: self.hal,
            timers: self.timers,
            jobs_text: jobs_text_buf.as_str(),
        };
        let factory = BuiltinFactory;
        match self
            .shell
            .poll(&factory, self.vfs, etc, &mut dev, self.pipes, self.tty, cx)
        {
            Ok(ShellPoll::Completed(_)) => {
                self.tty.request_prompt();
                runnable = true;
            }
            Ok(ShellPoll::Pending) => {
                if self.tty.tx_pending() > 0 {
                    runnable = true;
                }
            }
            Ok(ShellPoll::Idle) => {}
            Err(err) => {
                self.tty.write_str_crlf("error: ");
                self.tty.write_str_crlf(err.as_str());
                self.tty.write_str_crlf("\n");
                self.tty.request_prompt();
                runnable = true;
            }
        }

        if !self.shell.is_busy() && !*self.eof {
            self.tty.emit_pending_prompt();
        }
        let (flushed, blocked) = self.tty.flush_to_console(self.hal.console_mut(), cx);
        let has_tx = flushed > 0 || self.tty.tx_pending() > 0;
        if has_tx && !blocked {
            runnable = true;
        }

        let step = KernelStep {
            rounds: 1,
            timers_fired,
            next_deadline_us,
            shell_busy: self.shell.is_busy(),
            eof_received: *self.eof,
        };
        (step, runnable)
    }
}

fn format_jobs_snapshot(snapshots: &[Option<JobSummary>; MAX_JOBS]) -> TextBuf<256> {
    let mut tb = TextBuf::<256>::new();
    for slot in snapshots.iter().flatten() {
        let _ = tb.push_byte(b'[');
        let _ = tb.push_u64(u64::from(slot.id));
        let _ = tb.push_str("] ");
        let kind = if slot.background { "bg " } else { "fg " };
        let _ = tb.push_str(kind);
        let _ = tb.push_str(slot.label_str());
        let _ = tb.push_byte(b'\n');
    }
    tb
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use core::cell::Cell;
    use core::task::{Context, Poll, Waker};
    use std::borrow::ToOwned;
    use std::collections::VecDeque;
    use std::string::String;
    use std::vec::Vec;

    use pico_hal_traits::{
        AdcBank, AdcChannel, Clock, ConsoleIo, EntropySource, FlashDevice, GpioBank, GpioEdge,
        GpioLevel, GpioMode, GpioPin, HalBundle, HalError, MemStats, NetControl, PwmBank,
        RebootMode, SysControl, WifiCommand, WifiState,
    };
    use pico_shell::OutputSink;

    use super::*;

    struct TestClock {
        us: Cell<u64>,
    }
    impl Clock for TestClock {
        fn now_us(&self) -> u64 {
            self.us.get()
        }
        fn wall_epoch_secs(&self) -> Option<u64> {
            None
        }
        fn set_wall_epoch_secs(&mut self, _epoch_secs: u64) {}
    }

    struct TestGpio {
        p22_mode: GpioMode,
        p22_level: GpioLevel,
        wl0: GpioLevel,
        edges15: VecDeque<GpioEdge>,
    }
    impl GpioBank for TestGpio {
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
                GpioPin::User(22) => Ok(self.p22_level),
                GpioPin::WlLed => Ok(self.wl0),
                GpioPin::User(_) => Ok(GpioLevel::Low),
            }
        }
        fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
            match pin {
                GpioPin::User(22) => self.p22_level = level,
                GpioPin::WlLed => self.wl0 = level,
                GpioPin::User(_) => {}
            }
            Ok(())
        }
        fn poll_edge(
            &mut self,
            pin: GpioPin,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<GpioEdge, HalError>> {
            if pin == GpioPin::User(15) {
                if let Some(edge) = self.edges15.pop_front() {
                    return Poll::Ready(Ok(edge));
                }
            }
            Poll::Pending
        }
    }

    struct TestPwm;
    impl PwmBank for TestPwm {
        fn set_freq_hz(&mut self, _c: u8, _hz: u32) -> Result<(), HalError> {
            Ok(())
        }
        fn freq_hz(&self, _c: u8) -> Result<u32, HalError> {
            Ok(1000)
        }
        fn set_duty(&mut self, _c: u8, _d: u16) -> Result<(), HalError> {
            Ok(())
        }
        fn duty(&self, _c: u8) -> Result<u16, HalError> {
            Ok(0)
        }
        fn set_enabled(&mut self, _c: u8, _e: bool) -> Result<(), HalError> {
            Ok(())
        }
        fn is_enabled(&self, _c: u8) -> Result<bool, HalError> {
            Ok(false)
        }
    }

    struct TestAdc;
    impl AdcBank for TestAdc {
        fn read_millivolts(&mut self, _ch: AdcChannel) -> Result<u16, HalError> {
            Ok(0)
        }
        fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
            Ok(245)
        }
    }

    struct TestFlash {
        data: Vec<u8>,
    }
    impl TestFlash {
        fn empty() -> Self {
            Self { data: Vec::new() }
        }
    }
    impl FlashDevice for TestFlash {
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
            pico_hal_traits::validate_flash_erase(offset, self.data.len())?;
            self.data[offset..offset + FLASH_SECTOR_SIZE].fill(pico_hal_traits::FLASH_ERASED_BYTE);
            Ok(())
        }
    }

    struct TestConsole {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
        read_err: bool,
        write_pending_once: bool,
        write_err: bool,
    }
    impl TestConsole {
        fn new() -> Self {
            Self {
                rx: VecDeque::new(),
                tx: Vec::new(),
                read_err: false,
                write_pending_once: false,
                write_err: false,
            }
        }
        fn push_input(&mut self, data: &[u8]) {
            self.rx.extend(data.iter().copied());
        }
        fn take_tx(&mut self) -> String {
            let s = core::str::from_utf8(&self.tx).unwrap().to_owned();
            self.tx.clear();
            s
        }
    }
    impl ConsoleIo for TestConsole {
        fn poll_read(
            &mut self,
            buf: &mut [u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            if self.read_err {
                self.read_err = false;
                return Poll::Ready(Err(HalError::IoError));
            }
            let mut n = 0usize;
            for dst in buf.iter_mut() {
                let Some(b) = self.rx.pop_front() else {
                    break;
                };
                *dst = b;
                n += 1;
            }
            if n == 0 {
                Poll::Pending
            } else {
                Poll::Ready(Ok(n))
            }
        }
        fn poll_write(
            &mut self,
            data: &[u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            if self.write_pending_once {
                self.write_pending_once = false;
                return Poll::Pending;
            }
            if self.write_err {
                return Poll::Ready(Err(HalError::IoError));
            }
            self.tx.extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
            Poll::Ready(Ok(()))
        }
    }

    struct TestEntropy;
    impl EntropySource for TestEntropy {
        fn fill_bytes(&mut self, _o: &mut [u8]) -> Result<(), HalError> {
            Ok(())
        }
    }

    struct TestSys {
        watchdog_feeds: usize,
        last_reboot: Option<RebootMode>,
    }
    impl SysControl for TestSys {
        fn request_reboot(&mut self, m: RebootMode) -> Result<(), HalError> {
            self.last_reboot = Some(m);
            Ok(())
        }
        fn feed_watchdog(&mut self) {
            self.watchdog_feeds += 1;
        }
        fn mem_stats(&self) -> MemStats {
            MemStats {
                tasks_used: 1,
                tasks_cap: 32,
                pipes_used: 0,
                pipes_cap: 8,
                tmp_bytes_used: 0,
                tmp_bytes_cap: 16384,
                flash_sectors_used: 2,
                flash_sectors_cap: 256,
            }
        }
    }

    struct TestNet;
    impl NetControl for TestNet {
        fn wifi_state(&self) -> WifiState {
            WifiState::Down
        }
        fn write_scan_report(&mut self, _o: &mut [u8]) -> Result<usize, HalError> {
            Ok(0)
        }
        fn wifi_ctl(&mut self, _c: WifiCommand) -> Result<(), HalError> {
            Ok(())
        }
    }

    struct TestHal {
        clock: TestClock,
        gpio: TestGpio,
        pwm: TestPwm,
        adc: TestAdc,
        flash: TestFlash,
        console: TestConsole,
        entropy: TestEntropy,
        sys: TestSys,
        net: TestNet,
    }
    impl TestHal {
        fn new() -> Self {
            Self::with_flash(Vec::new())
        }
        fn with_flash(data: Vec<u8>) -> Self {
            Self {
                clock: TestClock { us: Cell::new(0) },
                gpio: TestGpio {
                    p22_mode: GpioMode::Input,
                    p22_level: GpioLevel::Low,
                    wl0: GpioLevel::Low,
                    edges15: VecDeque::new(),
                },
                pwm: TestPwm,
                adc: TestAdc,
                flash: TestFlash { data },
                console: TestConsole::new(),
                entropy: TestEntropy,
                sys: TestSys {
                    watchdog_feeds: 0,
                    last_reboot: None,
                },
                net: TestNet,
            }
        }
    }
    impl HalBundle for TestHal {
        type Clock = TestClock;
        type Gpio = TestGpio;
        type Pwm = TestPwm;
        type Adc = TestAdc;
        type Flash = TestFlash;
        type Console = TestConsole;
        type Entropy = TestEntropy;
        type Sys = TestSys;
        type Net = TestNet;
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

    #[test]
    fn tty_line_editing_history_escape_tx_ring_and_backpressure() {
        let mut tty = VirtualTty::default();
        let mut con = TestConsole::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        tty.emit_pending_prompt();
        assert_eq!(tty.flush_to_console(&mut con, &mut cx), (6, false));
        assert_eq!(con.take_tx(), "pico> ");

        // Empty Up returns None, Down without cursor returns None
        assert_eq!(tty.feed_byte(0x1B, false), TtyEvent::None);
        assert_eq!(tty.feed_byte(b'[', false), TtyEvent::None);
        assert_eq!(tty.feed_byte(b'A', false), TtyEvent::None);
        assert_eq!(tty.feed_byte(0x1B, false), TtyEvent::None);
        assert_eq!(tty.feed_byte(b'[', false), TtyEvent::None);
        assert_eq!(tty.feed_byte(b'B', false), TtyEvent::None);

        // Non-CSI ESC sequence ignored cleanly, unknown CSI ignored, non-printable ignored, Ctrl-D / Backspace
        tty.feed_byte(0x08, false);
        tty.feed_byte(0x01, false);
        tty.feed_byte(0x80, false);
        tty.feed_byte(0x1B, false);
        tty.feed_byte(b'X', false);
        tty.feed_byte(0x1B, false);
        tty.feed_byte(b'[', false);
        tty.feed_byte(b'C', false);
        for &b in b"ecoh\x7F\x08ho hi\r\n" {
            tty.feed_byte(b, false);
        }
        assert_eq!(tty.edit_str(), "echo hi");
        let mut buf = [0u8; MAX_LINE_LEN];
        let n = tty.take_submitted_line(&mut buf);
        assert_eq!(&buf[..n], b"echo hi");

        // Second & > HISTORY_CAP history entries + blank line ignored in history
        tty.feed_byte(b'\n', false);
        let _ = tty.take_submitted_line(&mut buf);
        for i in 0..HISTORY_CAP {
            let line = std::format!("cmd{i}");
            for &b in line.as_bytes() {
                tty.feed_byte(b, false);
            }
            assert_eq!(tty.feed_byte(b'\n', false), TtyEvent::SubmitLine);
            let _ = tty.take_submitted_line(&mut buf);
        }
        // Edit then Ctrl-D non-empty
        tty.feed_byte(b'x', false);
        assert_eq!(tty.feed_byte(0x04, false), TtyEvent::None);
        tty.feed_byte(0x08, false);
        assert_eq!(tty.feed_byte(0x04, false), TtyEvent::CtrlD);

        // Arrow Up/Down across history & clamping at oldest
        for _ in 0..=HISTORY_CAP {
            tty.feed_byte(0x1B, false);
            tty.feed_byte(b'[', false);
            tty.feed_byte(b'A', false);
        }
        assert_eq!(tty.edit_str(), "cmd0");
        tty.feed_byte(0x1B, false);
        tty.feed_byte(b'[', false);
        tty.feed_byte(b'B', false);
        assert_eq!(tty.edit_str(), "cmd1");
        for _ in 0..HISTORY_CAP {
            tty.feed_byte(0x1B, false);
            tty.feed_byte(b'[', false);
            tty.feed_byte(b'B', false);
        }
        assert_eq!(tty.edit_str(), "");

        // Max edit length saturation
        for _ in 0..(MAX_LINE_LEN + 5) {
            tty.feed_byte(b'z', false);
        }
        assert_eq!(tty.edit_str().len(), MAX_LINE_LEN);
        // Ctrl-C clears edit buffer
        assert_eq!(tty.feed_byte(0x03, false), TtyEvent::CtrlC);
        assert_eq!(tty.edit_str(), "");
        // Normal byte ignored when shell_busy == true
        assert_eq!(tty.feed_byte(b'a', true), TtyEvent::None);

        // TX ring OutputSink Poll::Pending when full, empty slice, wrap-around, console write pending/err
        let big_out = "x".repeat(TX_RING_CAP);
        assert!(matches!(tty.poll_write(&[], &mut cx), Poll::Ready(Ok(0))));
        let _ = tty.poll_write(big_out.as_bytes(), &mut cx);
        assert!(matches!(tty.poll_write(b"\n", &mut cx), Poll::Pending));
        tty.request_prompt();
        tty.emit_pending_prompt();
        tty.write_str_crlf("overflow\n");
        con.write_pending_once = true;
        assert!(tty.flush_to_console(&mut con, &mut cx).1);
        assert!(!tty.flush_to_console(&mut con, &mut cx).1);
        con.write_err = true;
        let _ = tty.poll_write(b"wrap\n", &mut cx);
        assert_eq!(tty.flush_to_console(&mut con, &mut cx), (0, false));
    }

    #[test]
    fn kernel_end_to_end_pipeline_dev_ctrl_c_and_eof() {
        let mut kernel = PicoKernel::new(TestHal::new());
        assert!(!kernel.eof_received());
        assert_eq!(kernel.next_deadline_us(), None);

        // Initial boot prints `pico> ` prompt cleanly via run_until_idle
        let s0 = kernel.run_until_idle(None, 16);
        assert!(!s0.shell_busy);
        assert!(kernel.hal_mut().console.take_tx().contains("pico> "));

        // Edit a command with backspace (\x7f and \x08) and replay it via Up-arrow history
        kernel.hal_mut().console.push_input(b"ecoh\x7F\x08ho ok\r");
        kernel.run_until_idle(None, 32);
        assert!(kernel.hal_mut().console.take_tx().contains("ok"));

        kernel.hal_mut().console.push_input(b"\x1B[A\r");
        kernel.run_until_idle(None, 32);
        assert!(kernel.hal_mut().console.take_tx().contains("ok"));

        // Configure GPIO 22 output and run `echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val`
        kernel
            .hal_mut()
            .console
            .push_input(b"echo out > /dev/gpio/22/mode\r\n");
        kernel.run_until_idle(None, 32);
        assert_eq!(
            kernel.hal().gpio().mode(GpioPin::User(22)).unwrap(),
            GpioMode::Output
        );

        kernel
            .hal_mut()
            .console
            .push_input(b"echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val\n");
        kernel.run_until_idle(None, 32);
        assert_eq!(
            kernel.hal().gpio().read(GpioPin::User(22)).unwrap(),
            GpioLevel::High
        );
        assert_eq!(
            kernel.hal().gpio().read(GpioPin::WlLed).unwrap(),
            GpioLevel::High
        );

        // Read `/dev/sys/mem` and run `free`
        kernel.hal_mut().console.push_input(b"cat /dev/sys/mem\r");
        kernel.run_until_idle(None, 32);
        let mem_out = kernel.hal_mut().console.take_tx();
        assert!(mem_out.contains("tasks="));

        kernel.hal_mut().console.push_input(b"free\r");
        kernel.run_until_idle(None, 32);
        let free_out = kernel.hal_mut().console.take_tx();
        assert!(free_out.contains("tasks:"));

        // Background job + /dev/sys/jobs inspection + foreground sleep interrupted by Ctrl-C
        kernel.hal_mut().console.push_input(b"sleep 50ms &\r");
        kernel.run_until_idle(None, 32);
        assert_eq!(kernel.shell().jobs().active_count(), 1);

        kernel.hal_mut().console.push_input(b"cat /dev/sys/jobs\r");
        kernel.run_until_idle(None, 32);
        assert!(kernel.hal_mut().console.take_tx().contains("sleep 50ms"));

        kernel.hal_mut().console.push_input(b"sleep 1s\r");
        let s1 = kernel.run_until_idle(None, 16);
        assert!(s1.shell_busy);
        assert!(kernel.next_deadline_us().is_some());

        // Advance past 50ms background sleep deadline first, confirm fg sleep still busy, then Ctrl-C
        kernel.hal_mut().clock.us.set(60_000);
        let s2 = kernel.run_until_idle(None, 16);
        assert!(s2.timers_fired >= 1);
        assert!(s2.shell_busy);

        kernel.hal_mut().console.push_input(&[0x03]);
        kernel.run_until_idle(None, 16);
        assert!(!kernel.shell().is_busy());
        assert_eq!(kernel.shell().env().last_status(), 130);
        assert!(kernel.hal_mut().console.take_tx().contains("^C"));

        // Blank Enter, syntax error, unknown command, MountFs `Some` branch, poll_once, console read_err, and Ctrl-D
        kernel
            .hal_mut()
            .console
            .push_input(b"\necho '\nunknown_cmd\n");
        kernel.run_until_idle(None, 32);
        let diag = kernel.hal_mut().console.take_tx();
        assert!(diag.contains("unterminated quote"));
        assert!(diag.contains("command not found"));

        let mut etc_fs = pico_vfs::RamFs::new();
        kernel
            .hal_mut()
            .console
            .push_input(b"echo cfg > /etc/test\r\n");
        kernel.run_until_idle(Some(&mut etc_fs), 32);
        assert!(kernel.vfs().stat("/", "/etc/test", Some(&etc_fs)).is_ok());
        kernel
            .vfs_mut()
            .remove("/", "/etc/test", Some(&mut etc_fs))
            .unwrap();

        // Exercise poll_once directly, console write backpressure, read_err, NullClock, and Ctrl-D EOF
        kernel.hal_mut().console.read_err = true;
        kernel.hal_mut().console.write_pending_once = true;
        kernel.hal_mut().console.push_input(b"echo bp\r");
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let _ = kernel.poll_once(None, &mut cx);
        let _ = kernel.poll_once(None, &mut cx);
        let _ = kernel.run_until_idle(None, 32);
        assert!(kernel.hal_mut().console.take_tx().contains("bp"));
        let mut nc = NullClock;
        nc.set_wall_epoch_secs(1);
        assert_eq!(nc.now_us(), 0);
        assert_eq!(nc.wall_epoch_secs(), None);

        kernel.hal_mut().console.push_input(&[0x04]);
        let s_eof = kernel.run_until_idle(None, 16);
        assert!(s_eof.eof_received);
        assert!(kernel.eof_received());
        assert_eq!(kernel.tty().edit_str(), "");
        let _ = TestFlash::empty();
    }

    #[test]
    fn kernel_mounts_persistent_etc_remounts_and_factory_resets() {
        let initial_flash = std::vec![pico_hal_traits::FLASH_ERASED_BYTE; FLASH_SECTOR_SIZE * 4];
        let mut k1 = PicoKernel::new(TestHal::with_flash(initial_flash));
        k1.run_until_idle(None, 16);
        let _ = k1.hal_mut().console.take_tx();

        k1.hal_mut().console.push_input(b"mkdir /etc/www\r");
        k1.run_until_idle(None, 32);
        k1.hal_mut()
            .console
            .push_input(b"echo hi > /etc/www/index.html\r");
        k1.run_until_idle(None, 32);
        k1.hal_mut().console.push_input(b"cat /dev/sys/mem\r");
        k1.run_until_idle(None, 32);
        let out1 = k1.hal_mut().console.take_tx();
        assert!(out1.contains("flash=1/4"), "out1={out1}");

        // Remount a fresh kernel over the same persisted flash image and verify /etc/www/index.html
        let flash_snapshot = k1.hal().flash.data.clone();
        let mut k2 = PicoKernel::new(TestHal::with_flash(flash_snapshot));
        k2.run_until_idle(None, 16);
        let _ = k2.hal_mut().console.take_tx();
        k2.hal_mut()
            .console
            .push_input(b"cat /etc/www/index.html\r");
        k2.run_until_idle(None, 32);
        let out2 = k2.hal_mut().console.take_tx();
        assert!(out2.contains("hi"), "out2={out2}");

        // Trigger factory reset via `/dev/sys/reboot` and verify fresh kernel boots with wiped `/etc`
        k2.hal_mut()
            .console
            .push_input(b"echo factory-reset > /dev/sys/reboot\r");
        k2.run_until_idle(None, 32);
        assert_eq!(k2.hal().sys.last_reboot, Some(RebootMode::FactoryReset));

        let wiped_flash = k2.hal().flash.data.clone();
        let mut k3 = PicoKernel::new(TestHal::with_flash(wiped_flash));
        k3.run_until_idle(None, 16);
        let _ = k3.hal_mut().console.take_tx();
        k3.hal_mut()
            .console
            .push_input(b"cat /etc/www/index.html\r");
        k3.run_until_idle(None, 32);
        let out3 = k3.hal_mut().console.take_tx();
        assert!(out3.contains("not found"), "out3={out3}");
    }

    #[test]
    fn kernel_boot_executes_init_sh_and_handles_missing_broken_or_hung() {
        // 1. Missing /etc/init.sh boots straight to prompt without errors
        let mut km = PicoKernel::new(TestHal::new());
        km.boot(None, 16);
        let m_out = km.hal_mut().console.take_tx();
        assert!(m_out.contains("pico> "), "m_out={m_out}");

        // 2. /etc/init.sh being a directory is ignored safely
        let mut dir_etc = pico_vfs::RamFs::new();
        dir_etc.mkdir("init.sh").unwrap();
        let mut kd = PicoKernel::new(TestHal::new());
        kd.boot(Some(&mut dir_etc), 16);
        assert!(kd.hal_mut().console.take_tx().contains("pico> "));

        // 3. Persistent OnAir /etc/init.sh mounts, configures GPIO 22, and spawns background edge debounce pipeline
        let flash = std::vec![pico_hal_traits::FLASH_ERASED_BYTE; FLASH_SECTOR_SIZE * 4];
        let mut k1 = PicoKernel::new(TestHal::with_flash(flash));
        k1.boot(None, 16);
        let _ = k1.hal_mut().console.take_tx();
        for cmd in [
            b"echo '# OnAir init' > /etc/init.sh\r".as_slice(),
            b"echo 'echo out > /dev/gpio/22/mode' >> /etc/init.sh\r".as_slice(),
            b"echo 'echo 0 | tee /dev/gpio/22/val > /dev/gpio/wl0/val' >> /etc/init.sh\r".as_slice(),
            b"echo 'cat /dev/gpio/15/edge | grep rising | debounce 50 | toggle /dev/gpio/22/val | tee /dev/gpio/wl0/val &' >> /etc/init.sh\r".as_slice(),
        ] {
            k1.hal_mut().console.push_input(cmd);
            k1.run_until_idle(None, 32);
        }

        let persisted = k1.hal().flash.data.clone();
        let mut k2 = PicoKernel::new(TestHal::with_flash(persisted));
        k2.boot(None, 64);
        assert_eq!(k2.hal().gpio.p22_mode, GpioMode::Output);
        assert_eq!(k2.hal().gpio.p22_level, GpioLevel::Low);
        assert_eq!(k2.shell().jobs().active_count(), 1);
        assert!(k2.hal_mut().console.take_tx().contains("pico> "));

        // Calling boot() while shell is busy falls back cleanly without panicking
        k2.hal_mut().console.push_input(b"sleep 1s\r");
        k2.run_until_idle(None, 8);
        assert!(k2.shell().is_busy());
        k2.boot(None, 4);
        k2.hal_mut().console.push_input(&[0x03]);
        k2.run_until_idle(None, 8);
        assert!(!k2.shell().is_busy());
        let _ = k2.hal_mut().console.take_tx();

        // Inject 10ms bounce burst on GPIO 15 and advance past 50ms debounce -> flips GPIO 22 & wl0 Low -> High
        k2.hal_mut().clock.us.set(0);
        k2.hal_mut().gpio.edges15.push_back(GpioEdge::Rising);
        k2.hal_mut().gpio.edges15.push_back(GpioEdge::Falling);
        k2.run_until_idle(None, 16);
        k2.hal_mut().clock.us.set(10_000);
        k2.hal_mut().gpio.edges15.push_back(GpioEdge::Rising);
        k2.run_until_idle(None, 16);
        assert_eq!(k2.hal().gpio.p22_level, GpioLevel::Low);

        k2.hal_mut().clock.us.set(65_000);
        k2.run_until_idle(None, 32);
        assert_eq!(k2.hal().gpio.p22_level, GpioLevel::High);
        assert_eq!(k2.hal().gpio.wl0, GpioLevel::High);

        // 4. Broken /etc/init.sh reports error lines but still runs subsequent lines and reaches prompt
        let mut kb = PicoKernel::new(TestHal::new());
        let mut bad_etc = pico_vfs::RamFs::new();
        {
            use pico_vfs::MountFs;
            bad_etc
                .write_at(
                    "init.sh",
                    0,
                    b"echo '\nunknown_cmd\necho ok > /tmp/recovered\n",
                    true,
                    false,
                )
                .unwrap();
        }
        kb.boot(Some(&mut bad_etc), 64);
        let b_out = kb.hal_mut().console.take_tx();
        assert!(b_out.contains("sh: line 1:"), "b_out={b_out}");
        assert!(b_out.contains("sh: line 2:"), "b_out={b_out}");
        assert!(b_out.contains("pico> "), "b_out={b_out}");
        assert!(kb.vfs().stat("/", "/tmp/recovered", None).is_ok());

        // 5. Hung foreground /etc/init.sh is aborted safely after max_rounds
        let mut kh = PicoKernel::new(TestHal::new());
        let mut hung_etc = pico_vfs::RamFs::new();
        {
            use pico_vfs::MountFs;
            hung_etc
                .write_at("init.sh", 0, b"cat /dev/gpio/15/edge\n", true, false)
                .unwrap();
        }
        kh.boot(Some(&mut hung_etc), 12);
        let h_out = kh.hal_mut().console.take_tx();
        assert!(h_out.contains("init.sh: aborted"), "h_out={h_out}");
        assert!(h_out.contains("pico> "), "h_out={h_out}");
        assert!(!kh.shell().is_script_running());
    }

    #[test]
    fn kernel_poll_once_wakes_only_when_runnable() {
        struct CountWake(core::sync::atomic::AtomicUsize);
        impl std::task::Wake for CountWake {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }

        let mut k = PicoKernel::new(TestHal::new());
        k.run_until_idle(None, 8);
        let _ = k.hal_mut().console.take_tx();

        let counter = std::sync::Arc::new(CountWake(core::sync::atomic::AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);

        let _ = k.poll_once(None, &mut cx);
        assert_eq!(counter.0.load(core::sync::atomic::Ordering::Relaxed), 0);

        k.hal_mut().console.push_input(b"echo hi\r");
        let _ = k.poll_once(None, &mut cx);
        assert_eq!(counter.0.load(core::sync::atomic::Ordering::Relaxed), 1);
    }
}
