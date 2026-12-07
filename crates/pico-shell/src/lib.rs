#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod ast;
pub mod env;
pub mod eval;
pub mod io;
pub mod jobs;
mod lexer;
pub mod parser;
mod script;

pub use ast::{
    AssignSpec, CommandSpec, Connector, ListItem, ParseError, ParsedLine, PipelineSpec, RedirOut,
    TextSpan, WordPart, WordPartKind, WordRef, MAX_ARGS, MAX_ASSIGNS, MAX_COMMANDS, MAX_LINE_LEN,
    MAX_LIST_ITEMS, MAX_PIPELINE_STAGES, MAX_TOKENS, MAX_WORD_BUF, MAX_WORD_PARTS,
};
pub use env::{EnvTable, MAX_ENV_NAME, MAX_ENV_VALUE, MAX_ENV_VARS};
pub use eval::{Shell, ShellPoll};
pub use io::{
    CaptureSink, CommandFactory, ExecEnv, ExpandedCommand, JobSummary, OutputSink, ShellError,
    StageInput, StageIo, StageOutput, StageTask, MAX_CAPTURE_BYTES, MAX_EXPANDED_BUF, MAX_JOBS,
    MAX_JOB_CMD_LEN, MAX_SUBST_DEPTH,
};
pub use jobs::JobTable;
pub use parser::parse_line;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn parse_error_labels_cover_all_variants() {
        let cases = [
            (ParseError::EmptyInput, "empty input"),
            (ParseError::UnterminatedQuote, "unterminated quote"),
            (ParseError::UnterminatedSubst, "unterminated substitution"),
            (ParseError::UnexpectedToken, "unexpected token"),
            (
                ParseError::MissingRedirectTarget,
                "missing redirection target",
            ),
            (ParseError::EmptyPipelineStage, "empty pipeline stage"),
            (ParseError::CapacityExceeded, "shell line capacity exceeded"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
        }
    }

    #[test]
    fn pipeline_redirections_connectors_and_background() {
        let line = parse_line(
            "echo 1 | tee /tmp/a > /tmp/b && cat < /tmp/a >> /tmp/c || echo err; sleep 10 & # tail comment\n",
        )
        .unwrap();

        let items = line.items();
        assert_eq!(items.len(), 4);

        // Item 0: echo 1 | tee /tmp/a > /tmp/b &&
        assert_eq!(items[0].connector, Connector::And);
        assert!(!items[0].background);
        let p0 = line.pipeline_commands(items[0].pipeline);
        assert_eq!(p0.len(), 2);
        assert_eq!(p0[0].argv().len(), 2);
        assert_eq!(
            line.span_str(line.word_parts(p0[0].argv()[0])[0].span),
            "echo"
        );
        assert_eq!(line.span_str(line.word_parts(p0[0].argv()[1])[0].span), "1");
        assert_eq!(
            line.span_str(line.word_parts(p0[1].argv()[0])[0].span),
            "tee"
        );
        let redir0 = p0[1].stdout.unwrap();
        assert!(!redir0.append);
        assert_eq!(
            line.span_str(line.word_parts(redir0.target)[0].span),
            "/tmp/b"
        );

        // Item 1: cat < /tmp/a >> /tmp/c ||
        assert_eq!(items[1].connector, Connector::Or);
        let p1 = line.pipeline_commands(items[1].pipeline);
        assert_eq!(
            line.span_str(line.word_parts(p1[0].stdin.unwrap())[0].span),
            "/tmp/a"
        );
        assert!(p1[0].stdout.unwrap().append);

        // Item 2: echo err ;
        assert_eq!(items[2].connector, Connector::Semi);
        assert!(!items[2].background);

        // Item 3: sleep 10 &
        assert_eq!(items[3].connector, Connector::None);
        assert!(items[3].background);

        // Also cover & followed by another command + trailing ;
        let line2 = parse_line("a & b;").unwrap();
        assert_eq!(line2.items().len(), 2);
        assert!(line2.items()[0].background);
        assert_eq!(line2.items()[0].connector, Connector::Semi);
        assert_eq!(line2.items()[1].connector, Connector::None);
    }

    #[test]
    fn quotes_escapes_vars_assignments_and_command_substitution() {
        let line = parse_line(
            r#"FOO=hi${X} 123=not_assign echo 'a $b' "c \"\\\$d $FOO ${?} $(echo $(cat /dev/adc/temp)) \n" $ $? \$ $$"#,
        )
        .unwrap();

        let cmd = &line.pipeline_commands(line.items()[0].pipeline)[0];
        assert_eq!(cmd.assigns().len(), 1);
        assert_eq!(line.span_str(cmd.assigns()[0].name), "FOO");
        let val_parts = line.word_parts(cmd.assigns()[0].value);
        assert_eq!(val_parts[0].kind, WordPartKind::Literal);
        assert_eq!(line.span_str(val_parts[0].span), "hi");
        assert_eq!(val_parts[1].kind, WordPartKind::Var);
        assert_eq!(line.span_str(val_parts[1].span), "X");

        // argv[0] is "123=not_assign" because 123 is not a valid identifier!
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[0])[0].span),
            "123=not_assign"
        );
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[1])[0].span),
            "echo"
        );
        // Single-quoted arg preserves $b literally
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[2])[0].span),
            "a $b"
        );
        // Double-quoted arg checks escapes, $FOO, ${?}, nested $(echo $(cat ...)), and \n
        let dq = line.word_parts(cmd.argv()[3]);
        assert_eq!(dq[0].kind, WordPartKind::Literal);
        assert_eq!(line.span_str(dq[0].span), "c \"\\$d ");
        assert_eq!(dq[1].kind, WordPartKind::Var);
        assert_eq!(line.span_str(dq[1].span), "FOO");
        assert_eq!(dq[3].kind, WordPartKind::Var);
        assert_eq!(line.span_str(dq[3].span), "?");
        assert_eq!(dq[5].kind, WordPartKind::CmdSubst);
        assert_eq!(line.span_str(dq[5].span), "echo $(cat /dev/adc/temp)");
        assert_eq!(line.span_str(dq[6].span), " \\n");

        // Bare `$`, `$?`, `\$`, `$$`, empty quotes `''` & `""`, trailing `\`
        let line2 = parse_line("echo '' \"\" $ ? $(echo 'x)' \"y)\\\"\") \\").unwrap();
        let cmd2 = &line2.pipeline_commands(line2.items()[0].pipeline)[0];
        assert_eq!(cmd2.argv().len(), 7);
        assert_eq!(line2.span_str(line2.word_parts(cmd2.argv()[1])[0].span), "");
        assert_eq!(line2.span_str(line2.word_parts(cmd2.argv()[2])[0].span), "");
        assert_eq!(
            line2.span_str(line2.word_parts(cmd2.argv()[3])[0].span),
            "$"
        );
        let subst2 = line2.word_parts(cmd2.argv()[5])[0];
        assert_eq!(subst2.kind, WordPartKind::CmdSubst);
        assert_eq!(line2.span_str(subst2.span), "echo 'x)' \"y)\\\"\"");
        assert_eq!(
            line2.span_str(line2.word_parts(cmd2.argv()[6])[0].span),
            "\\"
        );

        // Dollar at end of line, $=not_var, tight unspaced operators, \r whitespace, standalone assignment, non-literal cmd word
        let line3 = parse_line("echo $=x $").unwrap();
        let cmd3 = &line3.pipeline_commands(line3.items()[0].pipeline)[0];
        assert_eq!(cmd3.argv().len(), 3);

        let unspaced = parse_line(
            "FOO=bar;a=1;b-c=2;$CMD a|cat>/tmp/x&&cat</tmp/x>>/tmp/y;sleep 1&\r\n# comment at eof",
        )
        .unwrap();
        assert_eq!(unspaced.items().len(), 6);
        let c0 = &unspaced.pipeline_commands(unspaced.items()[0].pipeline)[0];
        assert_eq!(c0.assigns().len(), 1);
        assert_eq!(c0.argv().len(), 0);
        let c2 = &unspaced.pipeline_commands(unspaced.items()[2].pipeline)[0];
        assert_eq!(c2.assigns().len(), 0);
        assert_eq!(c2.argv().len(), 1);
        let c3 = &unspaced.pipeline_commands(unspaced.items()[3].pipeline)[0];
        assert_eq!(c3.assigns().len(), 0);
        assert_eq!(c3.argv().len(), 2);

        // Assignment starting with empty name `=val`
        let eq_only = parse_line("=val").unwrap();
        let c_eq = &eq_only.pipeline_commands(eq_only.items()[0].pipeline)[0];
        assert_eq!(c_eq.assigns().len(), 0);
        assert_eq!(c_eq.argv().len(), 1);
    }

    #[test]
    fn parse_errors_and_capacity_limits() {
        assert_eq!(parse_line(""), Err(ParseError::EmptyInput));
        assert_eq!(
            parse_line("   # just a comment\n"),
            Err(ParseError::EmptyInput)
        );
        assert_eq!(
            parse_line("echo 'unterminated"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo \"unterminated"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo \"abc\\"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo $(cat /tmp/a"),
            Err(ParseError::UnterminatedSubst)
        );
        assert_eq!(parse_line("echo ${FOO"), Err(ParseError::UnterminatedSubst));
        assert_eq!(
            parse_line("echo \"${UNTERM\""),
            Err(ParseError::UnterminatedSubst)
        );
        assert_eq!(parse_line("echo ${?x}"), Err(ParseError::UnterminatedSubst));
        assert_eq!(parse_line("echo ${}"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ${1bad}"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ${a-b}"), Err(ParseError::UnexpectedToken));

        assert_eq!(parse_line("| echo"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(parse_line("echo |"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(
            parse_line("echo | | cat"),
            Err(ParseError::EmptyPipelineStage)
        );
        assert_eq!(parse_line("> /tmp/a"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(parse_line("; echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("& echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("&& echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("|| echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo &&"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ||"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo >"), Err(ParseError::MissingRedirectTarget));
        assert_eq!(
            parse_line("echo < | cat"),
            Err(ParseError::MissingRedirectTarget)
        );

        // Capacity checks: > MAX_LINE_LEN, > MAX_TOKENS, > MAX_ARGS, > MAX_ASSIGNS, > MAX_PIPELINE_STAGES, > MAX_COMMANDS, > MAX_LIST_ITEMS.
        let long_line = "a".repeat(MAX_LINE_LEN + 1);
        assert_eq!(parse_line(&long_line), Err(ParseError::CapacityExceeded));

        let many_args = "echo 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16";
        assert_eq!(parse_line(many_args), Err(ParseError::CapacityExceeded));

        let many_assigns = "A=1 B=2 C=3 D=4 E=5 echo";
        assert_eq!(parse_line(many_assigns), Err(ParseError::CapacityExceeded));

        let many_stages = "a | b | c | d | e | f | g";
        assert_eq!(parse_line(many_stages), Err(ParseError::CapacityExceeded));

        let many_items = "a; b; c; d; e; f; g";
        assert_eq!(parse_line(many_items), Err(ParseError::CapacityExceeded));

        let many_cmds = "a | b | c | d | e | f; g | h | i | j | k | l; m";
        assert_eq!(parse_line(many_cmds), Err(ParseError::CapacityExceeded));

        // Hit MAX_TOKENS (64) on both word and operator tokens within 256 bytes
        let many_tokens = "a;".repeat(33);
        assert_eq!(parse_line(&many_tokens), Err(ParseError::CapacityExceeded));
        let many_ops = ";".repeat(65);
        assert_eq!(parse_line(&many_ops), Err(ParseError::CapacityExceeded));

        // Hit MAX_WORD_PARTS (64) within 256 bytes in lexer and in assignment split
        let many_parts = "$a".repeat(65);
        assert_eq!(parse_line(&many_parts), Err(ParseError::CapacityExceeded));
        let assign_overflow = std::format!("A={}", "$a".repeat(63));
        assert_eq!(
            parse_line(&assign_overflow),
            Err(ParseError::CapacityExceeded)
        );
    }

    // ---- P1-07 Evaluator, Env, Substitution & JobTable Tests ----

    use core::task::{Context, Poll, Waker};
    use pico_exec::TimerQueue;
    use pico_hal_traits::{
        AdcBank, AdcChannel, Clock, ConsoleIo, EntropySource, FlashDevice, GpioBank, GpioEdge,
        GpioLevel, GpioMode, GpioPin, HalBundle, HalError, MemStats, NetControl, PwmBank,
        RebootMode, SysControl, WifiCommand, WifiState,
    };
    use pico_pipe::{PipeError, PipePool};
    use pico_vfs::{DevContext, MountFs, OpenFlags, RamFs, Vfs, VfsError};
    use std::cell::Cell;
    use std::vec::Vec;

    struct DummyHal {
        clock: DummyClock,
        gpio: DummyGpio,
        pwm: DummyPwm,
        adc: DummyAdc,
        flash: DummyFlash,
        console: DummyConsole,
        entropy: DummyEntropy,
        sys: DummySys,
        net: DummyNet,
    }

    impl DummyHal {
        fn new() -> Self {
            Self {
                clock: DummyClock { us: Cell::new(0) },
                gpio: DummyGpio,
                pwm: DummyPwm,
                adc: DummyAdc,
                flash: DummyFlash,
                console: DummyConsole {
                    rx: std::collections::VecDeque::new(),
                    read_pending: false,
                    read_err: false,
                },
                entropy: DummyEntropy,
                sys: DummySys,
                net: DummyNet,
            }
        }
    }

    struct DummyClock {
        us: Cell<u64>,
    }
    impl Clock for DummyClock {
        fn now_us(&self) -> u64 {
            self.us.get()
        }
        fn wall_epoch_secs(&self) -> Option<u64> {
            None
        }
        fn set_wall_epoch_secs(&mut self, _epoch_secs: u64) {}
    }

    struct DummyGpio;
    impl GpioBank for DummyGpio {
        fn set_mode(&mut self, _pin: GpioPin, _mode: GpioMode) -> Result<(), HalError> {
            Ok(())
        }
        fn mode(&self, _pin: GpioPin) -> Result<GpioMode, HalError> {
            Ok(GpioMode::Input)
        }
        fn read(&self, _pin: GpioPin) -> Result<GpioLevel, HalError> {
            Ok(GpioLevel::Low)
        }
        fn write(&mut self, _pin: GpioPin, _level: GpioLevel) -> Result<(), HalError> {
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

    struct DummyPwm;
    impl PwmBank for DummyPwm {
        fn set_freq_hz(&mut self, _ch: u8, _hz: u32) -> Result<(), HalError> {
            Ok(())
        }
        fn freq_hz(&self, _ch: u8) -> Result<u32, HalError> {
            Ok(1000)
        }
        fn set_duty(&mut self, _ch: u8, _duty: u16) -> Result<(), HalError> {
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

    struct DummyAdc;
    impl AdcBank for DummyAdc {
        fn read_millivolts(&mut self, _ch: AdcChannel) -> Result<u16, HalError> {
            Ok(0)
        }
        fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
            Ok(250)
        }
    }

    struct DummyFlash;
    impl FlashDevice for DummyFlash {
        fn total_size(&self) -> usize {
            0
        }
        fn read(&self, _offset: usize, _buf: &mut [u8]) -> Result<(), HalError> {
            Err(HalError::NotSupported)
        }
        fn program_page(&mut self, _offset: usize, _data: &[u8]) -> Result<(), HalError> {
            Err(HalError::NotSupported)
        }
        fn erase_sector(&mut self, _offset: usize) -> Result<(), HalError> {
            Err(HalError::NotSupported)
        }
    }

    struct DummyConsole {
        rx: std::collections::VecDeque<u8>,
        read_pending: bool,
        read_err: bool,
    }
    impl ConsoleIo for DummyConsole {
        fn poll_read(
            &mut self,
            buf: &mut [u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            if self.read_pending {
                self.read_pending = false;
                return Poll::Pending;
            }
            if self.read_err {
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
            Poll::Ready(Ok(n))
        }
        fn poll_write(
            &mut self,
            data: &[u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
            Poll::Ready(Ok(()))
        }
    }

    struct DummyEntropy;
    impl EntropySource for DummyEntropy {
        fn fill_bytes(&mut self, _out: &mut [u8]) -> Result<(), HalError> {
            Ok(())
        }
    }

    struct DummySys;
    impl SysControl for DummySys {
        fn request_reboot(&mut self, _mode: RebootMode) -> Result<(), HalError> {
            Ok(())
        }
        fn feed_watchdog(&mut self) {}
        fn mem_stats(&self) -> MemStats {
            MemStats::default()
        }
    }

    struct DummyNet;
    impl NetControl for DummyNet {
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

    impl HalBundle for DummyHal {
        type Clock = DummyClock;
        type Gpio = DummyGpio;
        type Pwm = DummyPwm;
        type Adc = DummyAdc;
        type Flash = DummyFlash;
        type Console = DummyConsole;
        type Entropy = DummyEntropy;
        type Sys = DummySys;
        type Net = DummyNet;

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

    struct VecSink {
        bytes: Vec<u8>,
        pending_once: bool,
        fail_write: bool,
    }

    impl VecSink {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                pending_once: false,
                fail_write: false,
            }
        }
        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.bytes).unwrap()
        }
    }

    impl OutputSink for VecSink {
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

    enum MockTask {
        Echo {
            text: Vec<u8>,
            pos: usize,
            wrote_assign: bool,
            assign_msg: Vec<u8>,
        },
        Cat {
            file_handle: Option<pico_vfs::FileHandle>,
            path: Option<Vec<u8>>,
            buf: [u8; 64],
            buf_pos: usize,
            buf_len: usize,
            eof: bool,
        },
        Tee {
            file_handle: Option<pico_vfs::FileHandle>,
            path: Vec<u8>,
            buf: [u8; 64],
            buf_pos: usize,
            buf_len: usize,
            eof: bool,
        },
        Exit(u8),
        TickSleep {
            ticks_left: u8,
            cancelled: std::rc::Rc<Cell<bool>>,
        },
        KillJob(u8),
        ReportJobs,
    }

    impl StageTask<DummyHal> for MockTask {
        fn poll_step(
            &mut self,
            io: &mut StageIo,
            env: &mut ExecEnv<'_, '_, '_, DummyHal>,
            cx: &mut Context<'_>,
        ) -> Poll<u8> {
            match self {
                Self::Echo {
                    text,
                    pos,
                    wrote_assign,
                    assign_msg,
                } => {
                    if !*wrote_assign && !assign_msg.is_empty() {
                        io.write_err(env, assign_msg, cx);
                        *wrote_assign = true;
                    }
                    while *pos < text.len() {
                        match io.poll_write(env, &text[*pos..], cx) {
                            Poll::Ready(Ok(n)) => *pos += n,
                            Poll::Ready(Err(_)) => return Poll::Ready(1),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    Poll::Ready(0)
                }
                Self::Cat {
                    file_handle,
                    path,
                    buf,
                    buf_pos,
                    buf_len,
                    eof,
                } => {
                    if file_handle.is_none() {
                        if let Some(p) = path.as_ref() {
                            let s = core::str::from_utf8(p).unwrap();
                            match env.vfs.open(
                                env.env.cwd(),
                                s,
                                OpenFlags::Read,
                                env.etc.as_deref_mut(),
                            ) {
                                Ok(fh) => *file_handle = Some(fh),
                                Err(_) => return Poll::Ready(1),
                            }
                        }
                    }
                    loop {
                        if *buf_pos < *buf_len {
                            match io.poll_write(env, &buf[*buf_pos..*buf_len], cx) {
                                Poll::Ready(Ok(n)) => *buf_pos += n,
                                Poll::Ready(Err(_)) => {
                                    if let Some(fh) = file_handle.take() {
                                        let _ = env.vfs.close(fh);
                                    }
                                    return Poll::Ready(1);
                                }
                                Poll::Pending => return Poll::Pending,
                            }
                            continue;
                        }
                        if *eof {
                            if let Some(fh) = file_handle.take() {
                                let _ = env.vfs.close(fh);
                            }
                            return Poll::Ready(0);
                        }
                        let rd = if let Some(fh) = *file_handle {
                            match env.vfs.poll_read(fh, buf, env.etc.as_deref(), env.dev, cx) {
                                Poll::Ready(r) => Poll::Ready(r.map_err(ShellError::Vfs)),
                                Poll::Pending => Poll::Pending,
                            }
                        } else {
                            io.poll_read(env, buf, cx)
                        };
                        match rd {
                            Poll::Ready(Ok(0)) => *eof = true,
                            Poll::Ready(Ok(n)) => {
                                *buf_pos = 0;
                                *buf_len = n;
                            }
                            Poll::Ready(Err(_)) => {
                                if let Some(fh) = file_handle.take() {
                                    let _ = env.vfs.close(fh);
                                }
                                return Poll::Ready(1);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                }
                Self::Tee {
                    file_handle,
                    path,
                    buf,
                    buf_pos,
                    buf_len,
                    eof,
                } => {
                    if file_handle.is_none() {
                        let s = core::str::from_utf8(path).unwrap();
                        match env.vfs.open(
                            env.env.cwd(),
                            s,
                            OpenFlags::WriteTruncate,
                            env.etc.as_deref_mut(),
                        ) {
                            Ok(fh) => *file_handle = Some(fh),
                            Err(_) => return Poll::Ready(1),
                        }
                    }
                    loop {
                        if *buf_pos < *buf_len {
                            let slice = &buf[*buf_pos..*buf_len];
                            match io.poll_write(env, slice, cx) {
                                Poll::Ready(Ok(n)) => {
                                    let fh = file_handle.unwrap();
                                    let _ = env.vfs.poll_write(
                                        fh,
                                        &slice[..n],
                                        env.etc.as_deref_mut(),
                                        env.dev,
                                        cx,
                                    );
                                    *buf_pos += n;
                                }
                                Poll::Ready(Err(_)) => return Poll::Ready(1),
                                Poll::Pending => return Poll::Pending,
                            }
                            continue;
                        }
                        if *eof {
                            if let Some(fh) = file_handle.take() {
                                let _ = env.vfs.close(fh);
                            }
                            return Poll::Ready(0);
                        }
                        match io.poll_read(env, buf, cx) {
                            Poll::Ready(Ok(0)) => *eof = true,
                            Poll::Ready(Ok(n)) => {
                                *buf_pos = 0;
                                *buf_len = n;
                            }
                            Poll::Ready(Err(_)) => return Poll::Ready(1),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                }
                Self::Exit(code) => Poll::Ready(*code),
                Self::TickSleep { ticks_left, .. } => {
                    if *ticks_left == 0 {
                        Poll::Ready(0)
                    } else {
                        *ticks_left -= 1;
                        Poll::Pending
                    }
                }
                Self::KillJob(id) => {
                    *env.kill_request = Some(*id);
                    Poll::Ready(0)
                }
                Self::ReportJobs => {
                    for slot in env.jobs_snapshot.iter().flatten() {
                        let line = std::format!(
                            "[{}] {} bg={}\n",
                            slot.id,
                            slot.label_str(),
                            slot.background
                        );
                        let _ = io.poll_write(env, line.as_bytes(), cx);
                    }
                    Poll::Ready(0)
                }
            }
        }

        fn on_cancel(&mut self, vfs: &mut Vfs, _timers: &TimerQueue) {
            match self {
                Self::Cat { file_handle, .. } | Self::Tee { file_handle, .. } => {
                    if let Some(fh) = file_handle.take() {
                        let _ = vfs.close(fh);
                    }
                }
                Self::TickSleep { cancelled, .. } => {
                    cancelled.set(true);
                }
                _ => {}
            }
        }
    }

    struct MockFactory {
        sleep_cancel_flag: std::rc::Rc<Cell<bool>>,
    }

    impl MockFactory {
        fn new() -> Self {
            Self {
                sleep_cancel_flag: std::rc::Rc::new(Cell::new(false)),
            }
        }
    }

    impl CommandFactory<DummyHal> for MockFactory {
        type Task = MockTask;

        fn create(&self, cmd: &ExpandedCommand) -> Result<Self::Task, ShellError> {
            let Some(name) = cmd.name() else {
                return Err(ShellError::CommandNotFound);
            };
            match name {
                "echo" => {
                    let mut text = Vec::new();
                    for i in 1..cmd.argc() {
                        if i > 1 {
                            text.push(b' ');
                        }
                        text.extend_from_slice(cmd.arg(i).unwrap().as_bytes());
                    }
                    text.push(b'\n');
                    let mut assign_msg = Vec::new();
                    for i in 0..cmd.assign_count() {
                        let (k, v) = cmd.assign(i).unwrap();
                        assign_msg.extend_from_slice(std::format!("{}={};", k, v).as_bytes());
                    }
                    Ok(MockTask::Echo {
                        text,
                        pos: 0,
                        wrote_assign: false,
                        assign_msg,
                    })
                }
                "cat" => Ok(MockTask::Cat {
                    file_handle: None,
                    path: cmd.arg(1).map(|s| s.as_bytes().to_vec()),
                    buf: [0; 64],
                    buf_pos: 0,
                    buf_len: 0,
                    eof: false,
                }),
                "tee" => {
                    let path = cmd.arg(1).unwrap_or("/tmp/tee").as_bytes().to_vec();
                    Ok(MockTask::Tee {
                        file_handle: None,
                        path,
                        buf: [0; 64],
                        buf_pos: 0,
                        buf_len: 0,
                        eof: false,
                    })
                }
                "true" => Ok(MockTask::Exit(0)),
                "false" => Ok(MockTask::Exit(1)),
                "sleep" => {
                    let ticks: u8 = cmd.arg(1).and_then(|s| s.parse().ok()).unwrap_or(3);
                    Ok(MockTask::TickSleep {
                        ticks_left: ticks,
                        cancelled: self.sleep_cancel_flag.clone(),
                    })
                }
                "kill" => {
                    let id: u8 = cmd.arg(1).and_then(|s| s.parse().ok()).unwrap_or(1);
                    Ok(MockTask::KillJob(id))
                }
                "jobs" => Ok(MockTask::ReportJobs),
                _ => Err(ShellError::CommandNotFound),
            }
        }
    }

    fn run_shell_line(
        shell: &mut Shell<MockTask>,
        factory: &MockFactory,
        vfs: &mut Vfs,
        hal: &mut DummyHal,
        timers: &TimerQueue,
        pipes: &PipePool,
        line: &str,
    ) -> Result<(u8, std::string::String), ShellError> {
        run_shell_line_with_etc(shell, factory, vfs, None, hal, timers, pipes, line)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_shell_line_with_etc<'m>(
        shell: &mut Shell<MockTask>,
        factory: &MockFactory,
        vfs: &mut Vfs,
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        hal: &mut DummyHal,
        timers: &TimerQueue,
        pipes: &PipePool,
        line: &str,
    ) -> Result<(u8, std::string::String), ShellError> {
        shell.start_line(line)?;
        let mut sink = VecSink::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        for _ in 0..64 {
            let mut dev = DevContext {
                hal,
                timers,
                jobs_text: "",
            };
            let etc_arg = etc.as_deref_mut();
            match shell.poll(factory, vfs, etc_arg, &mut dev, pipes, &mut sink, &mut cx)? {
                ShellPoll::Completed(code) => {
                    return Ok((code, std::string::String::from(sink.as_str())));
                }
                ShellPoll::Pending => continue,
                ShellPoll::Idle => break,
            }
        }
        Ok((
            shell.env().last_status(),
            std::string::String::from(sink.as_str()),
        ))
    }

    #[test]
    fn env_table_and_io_helpers_cover_all_paths() {
        let cases = [
            (ShellError::Parse(ParseError::EmptyInput), "empty input"),
            (ShellError::Vfs(VfsError::NotFound), "not found"),
            (
                ShellError::Pipe(PipeError::PoolExhausted),
                "pipe pool exhausted",
            ),
            (ShellError::Pipe(PipeError::BrokenPipe), "broken pipe"),
            (ShellError::CommandNotFound, "command not found"),
            (ShellError::JobTableFull, "job table full"),
            (ShellError::EnvFull, "environment table full"),
            (
                ShellError::SubstDepthExceeded,
                "command substitution depth exceeded",
            ),
            (ShellError::CapacityExceeded, "shell capacity exceeded"),
            (ShellError::Interrupted, "interrupted"),
        ];
        for (err, label) in cases {
            assert_eq!(err.as_str(), label);
        }
        assert_eq!(
            ShellError::from(ParseError::EmptyInput),
            ShellError::Parse(ParseError::EmptyInput)
        );
        assert_eq!(
            ShellError::from(VfsError::NotFound),
            ShellError::Vfs(VfsError::NotFound)
        );
        assert_eq!(
            ShellError::from(PipeError::BrokenPipe),
            ShellError::Pipe(PipeError::BrokenPipe)
        );

        let mut env = EnvTable::default();
        assert_eq!(env.cwd(), "/");
        assert_eq!(env.count(), 0);
        assert!(env.set_cwd("/tmp").is_ok());
        assert_eq!(env.cwd(), "/tmp");
        assert!(env.set_cwd("").is_err());

        assert_eq!(env.set("", "x"), Err(ShellError::CapacityExceeded));
        assert_eq!(
            env.set(&"a".repeat(MAX_ENV_NAME + 1), "x"),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            env.set("K", &"v".repeat(MAX_ENV_VALUE + 1)),
            Err(ShellError::CapacityExceeded)
        );

        for i in 0..MAX_ENV_VARS {
            let name = std::format!("V{i}");
            env.set(&name, "1").unwrap();
        }
        assert_eq!(env.count(), MAX_ENV_VARS);
        // Overwriting existing key works even when full
        env.set("V3", "updated").unwrap();
        assert_eq!(env.get("V3"), Some("updated"));
        // Inserting a new key returns EnvFull
        assert_eq!(env.set("EXTRA", "1"), Err(ShellError::EnvFull));
        assert!(env.unset("V3"));
        assert!(!env.unset("V3"));
        assert_eq!(env.get("V3"), None);

        // CaptureSink truncation + ExpandedCommand capacity checks
        let mut cap = CaptureSink::default();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let big = [b'x'; MAX_CAPTURE_BYTES + 10];
        let _ = cap.poll_write(&big, &mut cx);
        assert!(cap.is_truncated());
        assert_eq!(cap.trimmed_str().len(), MAX_CAPTURE_BYTES);

        let mut exp = ExpandedCommand::default();
        assert_eq!(exp.arg(0), None);
        assert_eq!(exp.assign(0), None);
        assert_eq!(exp.stdin(), None);
        assert_eq!(exp.stdout(), None);
        let s_in = exp.push_bytes(b"/tmp/in").unwrap();
        let s_out = exp.push_bytes(b"/tmp/out").unwrap();
        exp.set_stdin(s_in);
        exp.set_stdout(s_out, true);
        assert_eq!(exp.stdin(), Some("/tmp/in"));
        assert_eq!(exp.stdout(), Some(("/tmp/out", true)));
        assert_eq!(
            exp.push_bytes(&[b'a'; MAX_EXPANDED_BUF + 1]),
            Err(ShellError::CapacityExceeded)
        );
        let _ = JobTable::<MockTask>::default();

        // StageIo Null, Pipe, Console pending & close_handles coverage
        let pipes = PipePool::new();
        let mut vfs = Vfs::new(&[]);
        let mut hal = DummyHal::new();
        let timers = TimerQueue::new();
        let (re, we) = pipes.allocate_ends().unwrap();
        let fh_w = vfs
            .open("/", "/tmp/io_test", OpenFlags::WriteTruncate, None)
            .unwrap();
        let fh_r = vfs
            .open("/", "/tmp/io_test", OpenFlags::Read, None)
            .unwrap();
        let mut sink = VecSink::new();
        sink.pending_once = true;
        let snaps = [None; MAX_JOBS];
        let mut kill_req = None;
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "",
        };
        let mut ex_env = ExecEnv {
            vfs: &mut vfs,
            etc: None,
            dev: &mut dev,
            pipes: &pipes,
            env: &mut env,
            console_out: &mut sink,
            jobs_snapshot: &snaps,
            kill_request: &mut kill_req,
        };
        let mut null_io = StageIo::new(StageInput::Null, StageOutput::Null);
        let mut tmp = [0u8; 8];
        assert!(matches!(
            null_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Ready(Ok(0))
        ));
        assert!(matches!(
            null_io.poll_write(&mut ex_env, b"abc", &mut cx),
            Poll::Ready(Ok(3))
        ));

        let mut pipe_io = StageIo::new(StageInput::Pipe(re), StageOutput::Pipe(we));
        assert!(matches!(
            pipe_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            pipe_io.poll_write(&mut ex_env, b"hi", &mut cx),
            Poll::Ready(Ok(2))
        ));
        // Fill pipe buffer completely to hit Poll::Pending on PipeWriteEnd
        let full = [b'z'; pico_pipe::PIPE_CAPACITY];
        let _ = pipe_io.poll_write(&mut ex_env, &full, &mut cx);
        assert!(matches!(
            pipe_io.poll_write(&mut ex_env, b"!", &mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            pipe_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Ready(Ok(8))
        ));

        let mut file_io = StageIo::new(StageInput::File(fh_r), StageOutput::File(fh_w));
        assert!(matches!(
            file_io.poll_write(&mut ex_env, b"12", &mut cx),
            Poll::Ready(Ok(2))
        ));
        // Write to fh_w failed read on fh_r -> Wait, reopen fh_r to read 2 bytes
        file_io.close_handles(ex_env.vfs, ex_env.pipes);
        null_io.close_handles(ex_env.vfs, ex_env.pipes);
        pipe_io.close_handles(ex_env.vfs, ex_env.pipes);

        // Cover File poll_read Ok/Err and File poll_write Err
        let fh_r2 = ex_env
            .vfs
            .open("/", "/tmp/io_test", OpenFlags::Read, None)
            .unwrap();
        let mut bad_file_io = StageIo::new(StageInput::File(fh_r2), StageOutput::File(fh_r2));
        assert!(matches!(
            bad_file_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Ready(Ok(2))
        ));
        assert!(matches!(
            bad_file_io.poll_write(&mut ex_env, b"x", &mut cx),
            Poll::Ready(Err(ShellError::Vfs(_)))
        ));
        bad_file_io.close_handles(ex_env.vfs, ex_env.pipes);
        let fh_w2 = ex_env
            .vfs
            .open("/", "/tmp/io_test", OpenFlags::WriteAppend, None)
            .unwrap();
        let mut ro_err_io = StageIo::new(StageInput::File(fh_w2), StageOutput::Console);
        assert!(matches!(
            ro_err_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Ready(Err(ShellError::Vfs(_)))
        ));
        assert!(matches!(
            ro_err_io.poll_write(&mut ex_env, b"x", &mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            ro_err_io.poll_write(&mut ex_env, b"x", &mut cx),
            Poll::Ready(Ok(1))
        ));
        ro_err_io.close_handles(ex_env.vfs, ex_env.pipes);

        // Also cover VFS File Poll::Pending path via /dev/gpio/15/edge in StageIo::poll_read
        let edge_fh = ex_env
            .vfs
            .open("/", "/dev/gpio/15/edge", OpenFlags::Read, None)
            .unwrap();
        let mut edge_io = StageIo::new(StageInput::File(edge_fh), StageOutput::Null);
        assert!(matches!(
            edge_io.poll_read(&mut ex_env, &mut tmp, &mut cx),
            Poll::Pending
        ));
        edge_io.close_handles(ex_env.vfs, ex_env.pipes);
    }

    #[test]
    fn pipelines_redirections_branching_and_substitutions() {
        let mut shell = Shell::<MockTask>::default();
        let factory = MockFactory::new();
        let mut vfs = Vfs::new(&[]);
        let mut hal = DummyHal::new();
        let timers = TimerQueue::new();
        let pipes = PipePool::new();

        // Pipeline + tee + > + < + >>
        let (c1, _) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo 1 | tee /tmp/a > /tmp/b",
        )
        .unwrap();
        assert_eq!(c1, 0);
        let (_, b_out) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "cat < /tmp/a >> /tmp/b && cat /tmp/b",
        )
        .unwrap();
        assert_eq!(b_out, "1\n1\n");

        // Chained && / || / ; branching + $? + nested $(...) + empty $(   ) + standalone assignments + prefix assigns
        let (_, out2) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "X=hello; A=hi B=there echo ${X} $(echo $(cat /tmp/a)) $(   ) $UNDEF; false && echo skipped || echo $?",
        )
        .unwrap();
        assert_eq!(out2, "A=hi;B=there;hello 1  \n1\n");
        let (c_or, out_or) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "true; echo $?; true || echo no",
        )
        .unwrap();
        assert_eq!(c_or, 0);
        assert_eq!(out_or, "0\n");

        // Subshell sleep completing after Pending (`Poll::Pending` -> `Poll::Ready`), + empty/invalid inside depth-1 $(...)
        let (_, wake_out) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo $(sleep 2 && echo woke) $(echo $(   ))",
        )
        .unwrap();
        assert_eq!(wake_out, "woke \n");
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(echo $(cat |))"
            ),
            Err(ShellError::Parse(ParseError::EmptyPipelineStage))
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(no_such_cmd)"
            ),
            Err(ShellError::CommandNotFound)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(echo $(no_such_cmd))"
            ),
            Err(ShellError::CommandNotFound)
        );

        // Standalone assignment inside nested subshell (depth > 0) + status propagation inside $(false; echo $?)
        let (_, out3) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo $(Z=inner; false; echo $? $Z)",
        )
        .unwrap();
        assert_eq!(out3, "1 inner\n");
        assert_eq!(shell.env().get("Z"), Some("inner"));
        // Also change cwd via env_mut coverage check
        shell.env_mut().set_cwd("/tmp").unwrap();
        let (_, out4) = run_shell_line(
            &mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, "cat a",
        )
        .unwrap();
        assert_eq!(out4, "1\n");

        // Exercise etc MountFs reborrowing (`Some` branch in reborrow_etc)
        let mut etc_fs = RamFs::new();
        let (_, etc_out) = run_shell_line_with_etc(
            &mut shell,
            &factory,
            &mut vfs,
            Some(&mut etc_fs),
            &mut hal,
            &timers,
            &pipes,
            "echo persisted > /etc/conf && cat < /etc/conf",
        )
        .unwrap();
        assert_eq!(etc_out, "persisted\n");
        assert_eq!(pipes.active_count(), 0);
    }

    #[test]
    fn background_jobs_kill_ctrl_c_and_error_rollbacks() {
        let mut shell = Shell::<MockTask>::new();
        let factory = MockFactory::new();
        let mut vfs = Vfs::new(&[]);
        let mut hal = DummyHal::new();
        let timers = TimerQueue::new();
        let pipes = PipePool::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut sink = VecSink::new();

        // Spawn 6 background sleeping jobs
        for _ in 0..MAX_JOBS {
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "sleep 10 &",
            )
            .unwrap();
        }
        assert_eq!(shell.jobs().active_count(), MAX_JOBS);
        assert!(!shell.is_busy());

        // Attempting 7th job returns JobTableFull
        let err7 = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo nope",
        )
        .unwrap_err();
        assert_eq!(err7, ShellError::JobTableFull);

        // Cancel one background job via cancel_job (test false for nonexistent ID too)
        assert!(!shell.jobs().has_foreground());
        // Spawn a foreground sleep, wait one poll (Pending), then Ctrl-C leaves all 6 & jobs alive
        // First free 1 slot via handle or wait — actually free slot 6 first by terminating one via poll? Let's cancel slot 6 directly!
        shell.start_line("sleep 5").unwrap();
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            // Fails to spawn because 6 jobs already active, cleanly returns JobTableFull
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
                Err(ShellError::JobTableFull)
            );
        }
        // Clear 6th job by ticking until finished? Wait ticks=10 -> tick 10 times:
        for _ in 0..12 {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            let _ = shell.poll(
                &factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx,
            );
        }
        assert_eq!(shell.jobs().active_count(), 0);

        // Spawn 1 long bg job (ticks=20), 1 bg multi-stage pipe job, then check `jobs` & `kill`
        run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "sleep 20 &",
        )
        .unwrap();
        let (_, jobs_out) = run_shell_line(
            &mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, "jobs",
        )
        .unwrap();
        assert!(jobs_out.contains("[1] sleep 20 bg=true"));

        // Poll foreground `echo 1 | sleep 3` 3 times (spawn -> stage 0 finishes -> stage 0 skipped via entry.done=true)
        shell
            .start_line("echo 1 | sleep 3; echo after_ctrl_c")
            .unwrap();
        assert_eq!(shell.start_line("echo busy"), Err(ShellError::JobTableFull));
        for _ in 0..3 {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
                Ok(ShellPoll::Pending)
            );
        }
        assert!(shell.jobs().has_foreground());
        assert!(shell.is_busy());
        factory.sleep_cancel_flag.set(false);
        assert!(shell.handle_ctrl_c(&mut vfs, &pipes, &timers));
        assert!(factory.sleep_cancel_flag.get());
        assert_eq!(shell.env().last_status(), 130);
        // Ctrl-C again when idle returns false; killing nonexistent job ID exercises cancel_job -> false
        assert!(!shell.handle_ctrl_c(&mut vfs, &pipes, &timers));
        run_shell_line(
            &mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, "kill 99",
        )
        .unwrap();
        // Background job 1 is STILL alive!
        assert_eq!(shell.jobs().active_count(), 1);
        assert_eq!(
            shell.start_line(""),
            Err(ShellError::Parse(ParseError::EmptyInput))
        );

        // Kill job 1 using `kill 1` command
        run_shell_line(
            &mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, "kill 1",
        )
        .unwrap();
        assert_eq!(shell.jobs().active_count(), 0);

        // Test Ctrl-C while a nested $(sleep) is Pending + cancellation of unstarted tasks
        factory.sleep_cancel_flag.set(false);
        shell.start_line("echo $(sleep 4) | cat").unwrap();
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
                Ok(ShellPoll::Pending)
            );
        }
        assert!(shell.handle_ctrl_c(&mut vfs, &pipes, &timers));
        assert!(factory.sleep_cancel_flag.get());

        // Ctrl-C cancelling stage 1 while stage 0 was already built (`echo hi | echo $(sleep 4)`)
        factory.sleep_cancel_flag.set(false);
        shell.start_line("echo hi | echo $(sleep 4)").unwrap();
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
                Ok(ShellPoll::Pending)
            );
        }
        assert!(shell.handle_ctrl_c(&mut vfs, &pipes, &timers));

        // Ctrl-C cancelling depth-2 $(echo $(sleep 4))
        shell.start_line("echo $(echo $(sleep 4))").unwrap();
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
                Ok(ShellPoll::Pending)
            );
        }
        assert!(shell.handle_ctrl_c(&mut vfs, &pipes, &timers));

        // 3-level nested substitution fails with SubstDepthExceeded
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(echo $(echo $(echo nope)))"
            ),
            Err(ShellError::SubstDepthExceeded)
        );
        // Malformed $(...) inside evaluation
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(cat |)"
            ),
            Err(ShellError::Parse(ParseError::EmptyPipelineStage))
        );
        // Unknown command
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "no_such_cmd"
            ),
            Err(ShellError::CommandNotFound)
        );
        // Redirect error rollbacks (stage 0 opens file or pipe, stage 1 fails < missing)
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo 1 | cat < /tmp/does_not_exist"
            ),
            Err(ShellError::Vfs(VfsError::NotFound))
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo 1 > /missing_dir/out"
            ),
            Err(ShellError::Vfs(VfsError::NotFound))
        );
        // Stage 0 writes to /tmp/c | stage 1 cat (hits next_has_stdin false but stage 0 stdout Some; also pipe between stage 0 and stage 1 overridden by stage 1 `<`)
        let (_, _) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "echo x > /tmp/a && echo y | cat < /tmp/a",
        )
        .unwrap();
        // Standalone assign inside PipePool exhaustion check
        let mut held = Vec::new();
        for _ in 0..pico_pipe::PIPE_POOL_SIZE {
            held.push(pipes.allocate_ends().unwrap());
        }
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo 1 | cat"
            ),
            Err(ShellError::Pipe(PipeError::PoolExhausted))
        );
        for (re, we) in held {
            pipes.close_read_end(re);
            pipes.close_write_end(we);
        }

        // Expanded word capacity exceeded & long redir paths
        let long_path = std::format!("/tmp/{}", "p".repeat(130));
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                &std::format!("cat < {long_path}")
            ),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                &std::format!("echo x > {long_path}")
            ),
            Err(ShellError::CapacityExceeded)
        );

        let long_val = "v".repeat(200);
        assert!(shell.env_mut().set("BIG", &long_val).is_err());
        shell.env_mut().set("B90", &"v".repeat(90)).unwrap();
        // Expanding $B90 five times in one word overflows MAX_EXPANDED_BUF (384)
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$B90$B90$B90"
            ),
            Err(ShellError::CapacityExceeded)
        );
        // Assign name overflow inside MAX_EXPANDED_BUF after value fits
        shell.env_mut().set("V84", &"v".repeat(84)).unwrap();
        shell.env_mut().set("V30", &"x".repeat(30)).unwrap();
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $V84$V84$V84$V84 $V84$V84"
            ),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$B90${V84}literal_overflow_tail_1234567890"
            ),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$B90$V84$V30$?"
            ),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "AAAAAAAA10=$V84 BBBBBBBB10=$V84 CCCCCCCC10=$V84 DDDDDDDDDDDDDDDDDDDD10=$V84 echo"
            ),
            Err(ShellError::CapacityExceeded)
        );
        // Command substitution concatenation overflowing MAX_EXPANDED_BUF inside root and inside sub1
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $B90$B90$(echo $B90$B90$B90)"
            ),
            Err(ShellError::CapacityExceeded)
        );
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "echo $(echo $B90$B90$(echo $B90$B90$B90))"
            ),
            Err(ShellError::CapacityExceeded)
        );
        // Very long env error propagation in standalone assignment inside EnvFull
        for i in 0..16 {
            let _ = shell.env_mut().set(&std::format!("FILL{i}"), "1");
        }
        assert_eq!(
            run_shell_line(
                &mut shell,
                &factory,
                &mut vfs,
                &mut hal,
                &timers,
                &pipes,
                "NEW_OVERFLOW=1"
            ),
            Err(ShellError::EnvFull)
        );
        // Very long pipeline label (> MAX_JOB_CMD_LEN) truncation coverage + idle poll
        assert!(run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            &std::format!("echo {}", "w".repeat(80))
        )
        .is_ok());

        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "",
        };
        assert_eq!(
            shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut sink, &mut cx),
            Ok(ShellPoll::Idle)
        );
        assert_eq!(pipes.active_count(), 0);
    }

    #[test]
    fn sh_script_runner_comments_vars_errors_overflow_and_cancel() {
        let mut shell = Shell::<MockTask>::new();
        let factory = MockFactory::new();
        let mut vfs = Vfs::new(&[
            "echo", "cat", "tee", "sleep", "true", "false", "kill", "jobs",
        ]);
        let mut hal = DummyHal::new();
        let timers = TimerQueue::new();
        let pipes = PipePool::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        let write_tmp = |vfs: &mut Vfs, path: &str, data: &[u8]| {
            let mut h = DummyHal::new();
            let fh = vfs.open("/", path, OpenFlags::WriteTruncate, None).unwrap();
            let mut dev = DevContext {
                hal: &mut h,
                timers: &timers,
                jobs_text: "",
            };
            let w = Waker::noop();
            let mut local_cx = Context::from_waker(w);
            let _ = vfs.poll_write(fh, data, None, &mut dev, &mut local_cx);
            vfs.close(fh).unwrap();
        };

        // 1. Happy path: comments, blank lines, variable propagation, pipeline, bg job, unterminated last line
        write_tmp(
            &mut vfs,
            "/tmp/ok.sh",
            b"# leading comment\n\nVAR=world\necho hello $VAR\nsleep 20 &\necho tail_no_nl",
        );
        let (code, out) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "sh /tmp/ok.sh",
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, "hello world\ntail_no_nl\n");
        assert_eq!(shell.env().get("VAR"), Some("world"));
        assert_eq!(shell.jobs().active_count(), 1);
        let _ = run_shell_line(
            &mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, "kill 1",
        );

        // 2. Non-zero exit from failing command mid-script when later line exits 0 (had_error && last_status == 0)
        // Plus parse error, runtime unknown cmd, nested sh rejected, and oversized > MAX_LINE_LEN line
        let mut long_line = Vec::from(b"echo ".as_slice());
        long_line.extend(core::iter::repeat_n(b'a', 300));
        long_line.extend_from_slice(b"\nfalse\necho '\nnope_cmd\nsh /tmp/ok.sh\n");
        // Final line succeeds cleanly (exit 0) -> overall script MUST still exit 1 due to had_error
        long_line.extend_from_slice(b"sleep 2\necho after\n");
        write_tmp(&mut vfs, "/tmp/err.sh", &long_line);
        let (code, out) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "sh /tmp/err.sh",
        )
        .unwrap();
        assert_eq!(code, 1);
        assert!(out.contains("sh: line 1:"), "out={out}");
        assert!(out.contains("sh: line 3:"), "out={out}");
        assert!(out.contains("sh: line 4:"), "out={out}");
        assert!(out.contains("sh: line 5:"), "out={out}");
        assert!(out.contains("after\n"), "out={out}");

        // 3. Final line itself fails with non-zero status (!last_status == 0)
        write_tmp(&mut vfs, "/tmp/fail_last.sh", b"false\n");
        let (code, _) = run_shell_line(
            &mut shell,
            &factory,
            &mut vfs,
            &mut hal,
            &timers,
            &pipes,
            "sh /tmp/fail_last.sh",
        )
        .unwrap();
        assert_eq!(code, 1);

        // 4. `sh` invocation error cases & start_script while busy
        for (bad_cmd, expected_err) in [
            ("sh", ShellError::Vfs(pico_vfs::VfsError::InvalidInput)),
            ("sh -c", ShellError::Vfs(pico_vfs::VfsError::InvalidInput)),
            (
                "sh /tmp/a /tmp/b",
                ShellError::Vfs(pico_vfs::VfsError::InvalidInput),
            ),
            (
                "sh /tmp/ok.sh | cat",
                ShellError::Vfs(pico_vfs::VfsError::InvalidInput),
            ),
            (
                "sh /tmp/ok.sh &",
                ShellError::Vfs(pico_vfs::VfsError::InvalidInput),
            ),
            (
                "echo $(sh /tmp/ok.sh)",
                ShellError::Vfs(pico_vfs::VfsError::InvalidInput),
            ),
            (
                "sh /tmp/missing.sh",
                ShellError::Vfs(pico_vfs::VfsError::NotFound),
            ),
        ] {
            assert_eq!(
                run_shell_line(&mut shell, &factory, &mut vfs, &mut hal, &timers, &pipes, bad_cmd),
                Err(expected_err),
                "cmd={bad_cmd}"
            );
        }

        // 5. Console-backed script: missing start_script, read Pending, Ctrl-C cancel mid-script, read Err, and diag Pending/Err
        assert_eq!(
            shell.start_script("/tmp/missing.sh", &mut vfs, None, hal.flash_mut()),
            Err(ShellError::Vfs(pico_vfs::VfsError::NotFound))
        );
        hal.console.read_pending = true;
        hal.console.rx.extend(b"sleep 5\n");
        shell
            .start_script("/dev/console/usb0", &mut vfs, None, hal.flash_mut())
            .unwrap();
        assert_eq!(
            shell.start_script("/tmp/ok.sh", &mut vfs, None, hal.flash_mut()),
            Err(ShellError::JobTableFull)
        );
        let mut csink = VecSink::new();
        for _ in 0..4 {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            let _ = shell.poll(
                &factory, &mut vfs, None, &mut dev, &pipes, &mut csink, &mut cx,
            );
        }
        assert!(shell.is_script_running());
        assert!(shell.handle_ctrl_c::<DummyHal>(&mut vfs, &pipes, &timers));
        assert!(!shell.is_script_running());

        hal.console.read_err = true;
        shell
            .start_script("/dev/console/usb0", &mut vfs, None, hal.flash_mut())
            .unwrap();
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "",
        };
        assert_eq!(
            shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut csink, &mut cx),
            Err(ShellError::Vfs(pico_vfs::VfsError::IoError))
        );
        hal.console.read_err = false;

        // Diagnostic output Pending then BrokenPipe while draining script error line
        write_tmp(&mut vfs, "/tmp/diag.sh", b"unknown_bad\necho x\n");
        let mut dsink = VecSink::new();
        dsink.pending_once = true;
        shell
            .start_script("/tmp/diag.sh", &mut vfs, None, hal.flash_mut())
            .unwrap();
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut dsink, &mut cx),
                Ok(ShellPoll::Pending)
            );
        }
        dsink.fail_write = true;
        {
            let mut dev = DevContext {
                hal: &mut hal,
                timers: &timers,
                jobs_text: "",
            };
            assert_eq!(
                shell.poll(&factory, &mut vfs, None, &mut dev, &pipes, &mut dsink, &mut cx),
                Err(ShellError::Pipe(PipeError::BrokenPipe))
            );
        }
        assert_eq!(pipes.active_count(), 0);
    }
}
