use std::error::Error;
use std::io::Write;
use std::process::{Command, Stdio};

const PTY_DRIVER: &str = r#"
import os, pty, select, subprocess, sys, time

bin_path = sys.argv[1]
master, slave = pty.openpty()
proc = subprocess.Popen(
    [bin_path],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)

buf = bytearray()

def read_until(needle: bytes, start: int, timeout: float = 8.0) -> bytes:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start)
        if idx != -1:
            return bytes(buf[start:idx + len(needle)])
        r, _, _ = select.select([master], [], [], 0.1)
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r}; saw: {bytes(buf[start:])!r}")

def send_and_wait_prompt(cmd: bytes) -> bytes:
    start = len(buf)
    os.write(master, cmd)
    return read_until(b"pico> ", start)

try:
    boot = read_until(b"pico> ", 0)
    assert b"pico> " in boot, boot

    out_ls = send_and_wait_prompt(b"ls /dev\r")
    for name in (b"gpio", b"sys", b"console"):
        assert name in out_ls, out_ls

    _ = send_and_wait_prompt(b"echo out > /dev/gpio/22/mode\r")
    _ = send_and_wait_prompt(b"echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val\r")

    out_22 = send_and_wait_prompt(b"cat /dev/gpio/22/val\r")
    assert b"\r\n1\r\n" in out_22 or b"\n1\n" in out_22, out_22

    out_wl0 = send_and_wait_prompt(b"cat /dev/gpio/wl0/val\r")
    assert b"\r\n1\r\n" in out_wl0 or b"\n1\n" in out_wl0, out_wl0

    out_free = send_and_wait_prompt(b"free\r")
    for tok in (b"tasks:", b"pipes:", b"tmp:", b"flash:"):
        assert tok in out_free, out_free

    start_dump = len(buf)
    os.write(master, b"\x1d")
    out_dump = read_until(b"pico> ", start_dump)
    assert b"--- pico-sim hardware state ---" in out_dump, out_dump
    assert b"wl0=1" in out_dump, out_dump
    assert b"gpio22: mode=out val=1" in out_dump, out_dump

    start_reboot = len(buf)
    os.write(master, b"reboot\r")
    tail = read_until(b"reboot=now", start_reboot)
    assert b"reboot=now" in tail, tail

    rc = proc.wait(timeout=8.0)
    assert rc == 0, f"unexpected exit status {rc}"
finally:
    if proc.poll() is None:
        proc.kill()
        proc.wait(timeout=2.0)
    try:
        os.close(master)
    except OSError:
        pass
"#;

#[test]
fn interactive_pty_smoke_test() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pico-sim");
    let output = Command::new("python3")
        .arg("-c")
        .arg(PTY_DRIVER)
        .arg(bin)
        .output()?;
    assert!(
        output.status.success(),
        "PTY smoke driver failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn piped_stdin_with_dump_state_exits_cleanly() -> Result<(), Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pico-sim");
    let mut child = Command::new(bin)
        .arg("--dump-state")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(b"echo sim_ok\n")?;
    }
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("sim_ok"), "stdout was: {stdout}");
    assert!(
        stdout.contains("--- pico-sim hardware state ---"),
        "stdout was: {stdout}"
    );
    Ok(())
}
