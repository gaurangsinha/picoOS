mod hal;

use std::io::{IsTerminal, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use pico_hal_traits::{Clock, HalBundle};
use pico_kernel::PicoKernel;

use hal::SimHal;

struct RawTermGuard {
    saved_mode: Option<String>,
}

impl RawTermGuard {
    fn enter() -> Self {
        if !std::io::stdin().is_terminal() {
            return Self { saved_mode: None };
        }
        let Ok(out) = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
        else {
            return Self { saved_mode: None };
        };
        if !out.status.success() {
            return Self { saved_mode: None };
        }
        let Ok(raw_mode) = String::from_utf8(out.stdout) else {
            return Self { saved_mode: None };
        };
        let saved = raw_mode.trim().to_owned();
        if saved.is_empty() {
            return Self { saved_mode: None };
        }
        let Ok(status) = Command::new("stty")
            .args(["raw", "-echo"])
            .stdin(Stdio::inherit())
            .status()
        else {
            return Self { saved_mode: None };
        };
        if status.success() {
            Self {
                saved_mode: Some(saved),
            }
        } else {
            Self { saved_mode: None }
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if let Some(saved) = self.saved_mode.take() {
            let _ = Command::new("stty")
                .arg(saved)
                .stdin(Stdio::inherit())
                .status();
        }
    }
}

fn write_crlf(text: &str) {
    let mut stdout = std::io::stdout().lock();
    for &b in text.as_bytes() {
        if b == b'\n' {
            let _ = stdout.write_all(b"\r\n");
        } else {
            let _ = stdout.write_all(&[b]);
        }
    }
    let _ = stdout.flush();
}

fn main() {
    let dump_on_exit = std::env::args().skip(1).any(|arg| arg == "--dump-state");
    let _term_guard = RawTermGuard::enter();
    let mut kernel = PicoKernel::new(SimHal::new());

    loop {
        let step = kernel.run_until_idle(None, 32);

        if kernel.hal_mut().console_mut().take_dump_requested() {
            let dump = kernel.hal().format_state_dump();
            write_crlf("\n");
            write_crlf(&dump);
            if !step.shell_busy {
                write_crlf("pico> ");
            }
        }

        if let Some(mode) = kernel.hal().sys().reboot_requested() {
            let _ = kernel.run_until_idle(None, 4);
            if dump_on_exit {
                let dump = kernel.hal().format_state_dump();
                write_crlf(&dump);
            }
            write_crlf(&format!("\n[pico-sim exiting: reboot={}]\n", mode.as_str()));
            break;
        }

        let stdin_done = kernel.hal_mut().console_mut().is_stdin_done();
        let can_exit_on_eof = stdin_done && !step.shell_busy && kernel.tty().tx_pending() == 0;
        if kernel.eof_received() || can_exit_on_eof {
            if dump_on_exit {
                let dump = kernel.hal().format_state_dump();
                write_crlf(&dump);
            }
            break;
        }

        if let Some(deadline_us) = step.next_deadline_us {
            let now_us = kernel.hal().clock().now_us();
            let wait_us = deadline_us.saturating_sub(now_us).clamp(50, 2_000);
            std::thread::sleep(Duration::from_micros(wait_us));
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
