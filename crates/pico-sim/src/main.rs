mod hal;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use pico_hal_traits::{Clock, GpioEdge, HalBundle};
use pico_kernel::PicoKernel;

use hal::{SimFlash, SimHal};

const DEFAULT_FLASH_PATH: &str = ".pico-sim-flash.bin";

struct ScheduledEdge {
    delay_us: u64,
    pin: u8,
    edge: GpioEdge,
    fired: bool,
}

struct CliConfig {
    flash_path: PathBuf,
    dump_on_exit: bool,
    scheduled_edges: Vec<ScheduledEdge>,
    show_help: bool,
}

fn parse_edge_dir(s: &str) -> Result<GpioEdge, String> {
    match s {
        "rising" => Ok(GpioEdge::Rising),
        "falling" => Ok(GpioEdge::Falling),
        _ => Err(format!(
            "invalid edge direction '{s}', expected rising|falling"
        )),
    }
}

fn parse_scheduled_edge(spec: &str) -> Result<ScheduledEdge, String> {
    let (pin_str, rest) = spec.split_once(':').ok_or_else(|| {
        format!("invalid --edge '{spec}', expected <pin>:<rising|falling>[@<ms>]")
    })?;
    let pin: u8 = pin_str
        .parse()
        .map_err(|_| format!("invalid GPIO pin '{pin_str}'"))?;
    if pin > 28 {
        return Err(format!("GPIO pin {pin} out of range (0..=28)"));
    }
    let (dir_str, delay_ms) = if let Some((dir, ms_str)) = rest.split_once('@') {
        let ms: u64 = ms_str
            .parse()
            .map_err(|_| format!("invalid edge delay '{ms_str}'"))?;
        (dir, ms)
    } else {
        (rest, 0)
    };
    let edge = parse_edge_dir(dir_str)?;
    Ok(ScheduledEdge {
        delay_us: delay_ms.saturating_mul(1_000),
        pin,
        edge,
        fired: false,
    })
}

fn parse_cli_args() -> Result<CliConfig, String> {
    let mut cfg = CliConfig {
        flash_path: PathBuf::from(DEFAULT_FLASH_PATH),
        dump_on_exit: false,
        scheduled_edges: Vec::new(),
        show_help: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => cfg.show_help = true,
            "--dump-state" => cfg.dump_on_exit = true,
            "--flash" => {
                let path = args
                    .next()
                    .ok_or_else(|| "--flash requires a file path".to_owned())?;
                cfg.flash_path = PathBuf::from(path);
            }
            "--edge" => {
                let spec = args
                    .next()
                    .ok_or_else(|| "--edge requires <pin>:<rising|falling>[@<ms>]".to_owned())?;
                cfg.scheduled_edges.push(parse_scheduled_edge(&spec)?);
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(cfg)
}

fn apply_sim_cmd(kernel: &mut PicoKernel<SimHal>, cmd_line: &str) {
    let mut parts = cmd_line.split_whitespace();
    match parts.next() {
        Some("edge") => {
            if let (Some(pin_s), Some(dir_s), None) = (parts.next(), parts.next(), parts.next()) {
                if let (Ok(pin), Ok(edge)) = (pin_s.parse::<u8>(), parse_edge_dir(dir_s)) {
                    let _ = kernel.hal_mut().gpio_mut().inject_edge(pin, edge);
                }
            }
        }
        Some("dump") => {
            let dump = kernel.hal().format_state_dump();
            write_crlf("\n");
            write_crlf(&dump);
            if !kernel.shell().is_busy() {
                write_crlf("pico> ");
            }
        }
        _ => {}
    }
}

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

fn main() -> ExitCode {
    let cfg = match parse_cli_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("pico-sim: {msg}");
            return ExitCode::from(2);
        }
    };
    if cfg.show_help {
        println!(
            "usage: pico-sim [--flash <path>] [--dump-state] [--edge <pin>:<rising|falling>[@<ms>]]"
        );
        return ExitCode::SUCCESS;
    }

    let flash = match SimFlash::open_or_create(cfg.flash_path.clone()) {
        Ok(f) => f,
        Err(err) => {
            eprintln!(
                "pico-sim: failed to open flash '{}': {err}",
                cfg.flash_path.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let mut scheduled_edges = cfg.scheduled_edges;
    let had_cli_edges = !scheduled_edges.is_empty();
    let _term_guard = RawTermGuard::enter();
    let mut kernel = PicoKernel::new(SimHal::with_flash(flash));
    let _ = kernel.boot(None, 256);

    loop {
        let now_us = kernel.hal().clock().now_us();
        for ev in &mut scheduled_edges {
            if !ev.fired && now_us >= ev.delay_us {
                ev.fired = true;
                let _ = kernel.hal_mut().gpio_mut().inject_edge(ev.pin, ev.edge);
            }
        }

        let sim_cmds = kernel.hal_mut().console_mut().take_sim_cmds();
        for cmd_line in sim_cmds {
            apply_sim_cmd(&mut kernel, &cmd_line);
        }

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
            if cfg.dump_on_exit {
                let dump = kernel.hal().format_state_dump();
                write_crlf(&dump);
            }
            write_crlf(&format!("\n[pico-sim exiting: reboot={}]\n", mode.as_str()));
            break;
        }

        let pending_cli_edges = scheduled_edges.iter().any(|ev| !ev.fired);
        let waiting_edge_timers = had_cli_edges && step.next_deadline_us.is_some();
        let stdin_done = kernel.hal_mut().console_mut().is_stdin_done();
        let can_exit_on_eof = stdin_done
            && !step.shell_busy
            && kernel.tty().tx_pending() == 0
            && !pending_cli_edges
            && !waiting_edge_timers;
        if kernel.eof_received() || can_exit_on_eof {
            if cfg.dump_on_exit {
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

    ExitCode::SUCCESS
}
