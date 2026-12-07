# Phase 1 — Core Async Kernel, Pipes, VFS, Shell & Host Simulator

Goal: Build the custom stackless async executor, bounded async pipes, unified VFS with `/dev/*` and `/tmp`, pure pipeline shell, bootstrap UNIX tools, Virtual TTY, and an interactive macOS/Linux host simulator (`pico-sim`) — all at 100% MC/DC coverage.

- [x] **P1-01: HAL Traits (`pico-hal-traits`)**
  - **Dependencies:** P0-04
  - **Scope:** Define `#![no_std]`, zero-alloc async/non-blocking traits and error types in `crates/pico-hal-traits`: `Clock` (monotonic `now_us`), `GpioBank` (pins 0..28 + `wl0`, `GpioMode`, edge wait), `PwmBank`, `AdcBank` (channels 0..2 + die temp), `FlashDevice` (4 KB erase / 256 B write / read), `ConsoleIo` (byte stream RX/TX), `EntropySource`, `SysControl` (`reboot`, `bootsel`, `factory_reset`, `mem_stats`), and `NetControl` (Wi-Fi status/scan/ctl).
  - **Measurable Outcome:** `cargo xtask mcdc -p pico-hal-traits` exits `0` with `100.00%` line/region/function/branch coverage, and `cargo check --target thumbv6m-none-eabi -p pico-hal-traits` passes.

- [x] **P1-02: Custom Stackless Async Executor (`pico-exec`)**
  - **Dependencies:** P1-01
  - **Scope:** Implement a custom `#![no_std]` stackless async executor from scratch in `crates/pico-exec`: static fixed-size task slab (32 task slots), bitmap ready-queue + inline `RawWaker` vtable (zero `alloc`), timer/deadline wait queue using `Clock`, task cancellation (`TaskHandle::cancel()`), and deterministic `poll_once()` / `run_until_idle()` entrypoints for host testing.
  - **Measurable Outcome:** Unit tests verify spawning up to capacity (`32` tasks), `TaskFull` error on the 33rd, waker-triggered wakeup, timer expiration order, and cancellation cleanup; `cargo xtask mcdc -p pico-exec` passes at `100.00%`.

- [x] **P1-03: Bounded Async Pipe Engine (`pico-pipe`)**
  - **Dependencies:** P1-02
  - **Scope:** Implement a fixed pool of `8 × 512 B` SPSC async ring-buffer pipes in `crates/pico-pipe`: `PipeReader`/`PipeWriter` halves, `async read` (waits when empty, returns `Ok(0)` on writer close), `async write` (waits when full, returns `BrokenPipe` if reader dropped), non-overlapping wrap-around ring indexing, and clean slot reclamation on drop.
  - **Measurable Outcome:** Tests cover pool exhaustion (`9th` pipe fails gracefully), wrap-around multi-KB transfers over 512 B capacity, backpressure wakeups, writer EOF, reader-drop `BrokenPipe`, and full slot reuse; `cargo xtask mcdc -p pico-pipe` passes at `100.00%`.

- [x] **P1-04: VFS Core, Path Resolver & `/tmp` RamFS (`pico-vfs`)**
  - **Dependencies:** P1-03
  - **Scope:** Build the `pico-vfs` mount table, canonical path normalizer (`.` / `..` / trailing slashes, path traversal clamping), typed `VfsError` enum, unified async `VfsNode`/`OpenFile` traits, `/bin` virtual directory listing, and a bounded 16 KB `/tmp` RamFS supporting `create`, `truncate`, `append`, `read`, `list`, `stat`, `mkdir`, and `rm`.
  - **Measurable Outcome:** Tests verify path normalization edge cases, `/tmp` read/write/append/truncate/remove, directory listing, `NoSpace` at the 16 KB limit, and `NotFound`/`AlreadyExists`/`InvalidInput` errors; `cargo xtask mcdc -p pico-vfs` passes at `100.00%`.

- [ ] **P1-05: Core `/dev/*` VFS Device Nodes (`pico-vfs`)**
  - **Dependencies:** P1-04
  - **Scope:** Wire HAL traits into UTF-8 line-oriented `/dev/*` nodes: `/dev/gpio/0..28/{mode,val,edge}`, `/dev/gpio/wl0/val`, `/dev/pwm/0..7/{freq,duty,enable}`, `/dev/adc/{0..2,temp}`, `/dev/time/{uptime,wall,tick}`, `/dev/console/{usb0,null,zero}`, `/dev/net/wifi/{status,scan,ctl}`, and `/dev/sys/{mem,jobs,reboot}`.
  - **Measurable Outcome:** Using mock HAL implementations, tests read/write every `/dev/*` node (including blocking `edge` and `tick` streams, `null` EOF, `zero` infinite NULs, invalid mode/value rejection, and `mem` telemetry); `cargo xtask mcdc -p pico-vfs` passes at `100.00%`.

- [ ] **P1-06: Pure Pipeline Shell Lexer & Parser (`pico-shell`)**
  - **Dependencies:** P0-04
  - **Scope:** Implement a zero-heap, static-arena lexer and parser for the pure pipeline grammar: pipelines (`|`), redirections (`>`, `>>`, `<`), chaining (`;`, `&&`, `||`), backgrounding (`&`), variable assignments (`NAME=val`), `$VAR`/`${VAR}`, command substitution `$(...)`, `'...'`/`"..."` quoting, `\` escapes, `#` comments, and bounded capacity diagnostics.
  - **Measurable Outcome:** Unit tests assert exact AST output on complex nested pipelines, quotes, comments, `$VAR`, `$(...)`, and deterministic syntax/overflow errors for malformed inputs (unclosed quotes, empty pipeline segments, arena overflow); `cargo xtask mcdc -p pico-shell` passes at `100.00%`.

- [ ] **P1-07: Shell Evaluator, Env Store, `$(...)` & Job Table (`pico-shell`)**
  - **Dependencies:** P1-04, P1-06
  - **Scope:** Implement shell variable storage (`$?`, `$VAR`, assignments), bounded `$(...)` stdout capture, multi-stage concurrent pipeline wiring over `pico-pipe`, `>`, `>>`, `<` VFS redirections, `&&`/`||`/`;` short-circuiting, 6-slot background job table (`&`), and `Ctrl-C` foreground job cancellation.
  - **Measurable Outcome:** Integration tests verify multi-stage pipelines (`echo 1 | tee /tmp/a > /tmp/b`), `&&`/`||` exit-code branching, `$?` and `$(...)` substitution, background job tracking, and foreground `Ctrl-C` leaving `&` jobs alive; `cargo xtask mcdc -p pico-shell` passes at `100.00%`.

- [ ] **P1-08: Bootstrap Core UNIX Tools (`pico-tools`)**
  - **Dependencies:** P1-05, P1-07
  - **Scope:** Implement initial single-purpose tools against VFS + `pico-pipe`: `ls`, `cat`, `echo`, `tee`, `head`, `tail`, `cp`, `rm`, `mkdir`, `stat`, `jobs`, `kill`, `sleep`, `uptime`, `free`, `reboot`, and `help` (and wire their names into `/bin`).
  - **Measurable Outcome:** Every tool has positive, edge-case, bad-flag, and missing-file unit tests; `ls /bin` enumerates all 17 tools; `cargo xtask mcdc -p pico-tools` passes at `100.00%`.

- [ ] **P1-09: Virtual TTY, VT100 Line Discipline & `PicoKernel` Wiring (`pico-kernel`)**
  - **Dependencies:** P1-05, P1-07, P1-08
  - **Scope:** Implement `VirtualTty` (VT100 line editing, backspace, arrow-key command history ring, `Ctrl-C` interrupt dispatch, `Ctrl-D` EOF) and assemble `PicoKernel<H: HalBundle>` in `crates/pico-kernel` connecting `pico-exec`, `pico-pipe`, `pico-vfs`, `pico-shell`, `pico-tools`, and `/dev/console/usb0`.
  - **Measurable Outcome:** Automated end-to-end kernel tests boot `PicoKernel` over a virtual console stream, edit a command with backspace/history, run `echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val`, read `/dev/sys/mem`, and trigger `Ctrl-C` on a sleeping job; `cargo xtask mcdc -p pico-kernel` passes at `100.00%`.

- [ ] **P1-10: Interactive Host Simulator (`pico-sim`)**
  - **Dependencies:** P1-09
  - **Scope:** Build `crates/pico-sim` binary implementing `HalBundle` for macOS/Linux: raw terminal stdin/stdout mapped to `/dev/console/usb0`, in-memory virtual GPIOs/PWM/ADC/LEDs with live state dump command, monotonic clock, and graceful exit on `reboot`.
  - **Measurable Outcome:** Running `cargo run -p pico-sim` boots to a `pico>` prompt and passes an automated expect-style PTY smoke test executing `ls /dev`, `echo out > /dev/gpio/22/mode`, `echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val`, `cat /dev/gpio/22/val`, and `free`.
