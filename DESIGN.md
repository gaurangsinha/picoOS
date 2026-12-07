# picoOS System Design Specification (v1)

**picoOS** is a minimal, UNIX-philosophy operating system built from scratch in `#![no_std]` Rust for the **Raspberry Pi Pico W (RP2040 + CYW43439)**. It is purpose-built for small household hardware projects—such as a Wi-Fi "On Air" sign, physical desk buttons, PWM dimmers, and environmental sensors—where hardware primitives are exposed as UTF-8 files and composed with shell pipelines without reflashing firmware.

---

## 1. Goals & Explicit Non-Goals

### Goals
- **UNIX Philosophy ("Everything Is a File"):** Hardware pins, LEDs, PWM channels, ADC readings, timers, Wi-Fi state, and system controls live under `/dev/*` as uniform byte streams using simple UTF-8 newline-delimited text protocols.
- **Composable Single-Purpose Tools:** Small built-in commands (`cat`, `echo`, `tee`, `grep`, `debounce`, `toggle`, `watch`, `httpget`, etc.) connect via bounded async pipes (`|`).
- **Multiple Access Interfaces:** Usable over **USB-CDC serial**, password-protected **Telnet (`:23`)**, and a password-protected **HTTP/WebSocket WebUI (`:80`)**.
- **Self-Contained Provisioning & Persistence:** First-boot **SoftAP (`picoOS-XXXX`)** captive setup portal + **USB-CDC** rescue console, backed by a custom power-loss-safe wear-leveled flash filesystem mounted at `/etc`.
- **Zero Kernel Heap & Deterministic Memory:** All kernel tasks, pipes, file tables, and shell structures use static bounded pools so devices can run indefinitely without fragmentation.
- **100% Structural MC/DC Coverage:** All core `#![no_std]` OS crates compile and test on the host and must pass an automated 100% structural masking MC/DC gate (`cargo xtask mcdc`).
- **Standard UF2 Deployment:** Flashes cleanly via **USB BOOTSEL** (`.uf2`), plus `echo bootsel > /dev/sys/reboot`.

### Explicit Non-Goals (v1)
- **No Linux ABI or POSIX compatibility:** No `fork()`, `execve()`, `ioctl()`, `termios`, `mmap`, or dynamic ELF loading.
- **No SSH in v1:** Excluded to save ~26+ KB SRAM and avoid public-key handshake/crypto complexity in v1; network administration uses password-protected Telnet and HTTP/WebSocket Basic Auth (may be revisited later).
- **No I2C, SPI, or UART bus drivers in v1:** Deferred to v2 to keep v1 focused on core household I/O (GPIO, onboard LED, PWM, ADC, Timers, Wi-Fi).

---

## 2. Hardware Constraints & Static Resource Budgets

| Component | RP2040 / Pico W Specification | Architectural Implication |
|---|---|---|
| **CPU** | Dual ARM Cortex-M0+ @ 133 MHz, **no MMU**, no FPU | No virtual memory or per-process address isolation; stackless async tasks instead of multi-KB thread stacks; integer/fixed-point arithmetic |
| **SRAM** | **264 KB total** | Tightest bottleneck; **zero kernel heap (`alloc` forbidden in core)**; bounded static slabs and streaming I/O everywhere |
| **Flash** | **2 MB QSPI (XIP)** | ~240 KB reserved for CYW43 Wi-Fi + CLM firmware blobs; QSPI writes/erases stall XIP on **both** cores, requiring a RAM-resident dual-core pause shim |
| **Wireless** | Infineon **CYW43439** over PIO gSPI | Drives Wi-Fi STA/SoftAP **and** the Pico W onboard LED (`WL_GPIO0`); VFS hides this behind `/dev/gpio/wl0/val` |
| **Bootloader** | ROM USB **BOOTSEL** (UF2 mass storage) | `pico-w-bsp` targets `.uf2` images; software can jump directly to ROM USB boot |

### Static SRAM Budget (264 KB Total)

| Subsystem | Budget | Notes |
|---|---:|---|
| Core 0 + Core 1 Stacks & Vector Table | 16 KB | 8 KB stack per core |
| CYW43439 Driver & PIO DMA (Core 1) | 24 KB | Frame TX/RX buffers + gSPI DMA state |
| `smoltcp` TCP/UDP Stack (Core 1) | 28 KB | Fixed socket pool (HTTP, WS, Telnet, DHCP, DNS, mDNS, NTP, outbound HTTP) |
| Core 0 ↔ Core 1 Lock-Free SPSC IPC Rings | 8 KB | Net RX/TX streams, Wi-Fi control/status, `wl0` LED state |
| HTTP/WS + Telnet + Virtual TTYs + USB-CDC | 26 KB | Streaming parsers, line buffers, history rings |
| VFS + Pipe Pool (8 × 512 B) + Shell/Jobs (6 jobs) | 28 KB | Static AST arena, open file table, async pipe slabs |
| `pico-flashfs` Cache + `/tmp` RamFS | 24 KB | 8 KB FS cache/scratch + 16 KB `/tmp` in-RAM FS |
| **Total Statically Allocated** | **154 KB** | |
| **Free Headroom** | **110 KB** | **~42% safety margin** |

### QSPI Flash Budget (2 MB Total)

| Region | Budget | Notes |
|---|---:|---|
| Kernel, Tools, Shell, Net Services & BSP | ~350 KB | Executable XIP code |
| CYW43439 Firmware + CLM Blobs | ~240 KB | Read-only blobs linked into `.rodata` |
| Built-in Vanilla WebUI Bundle (gzipped) | ≤35 KB | Served directly from XIP with `Content-Encoding: gzip` |
| Persistent `/etc` (`pico-flashfs`) | 1,024 KB | 256 × 4 KB erase sectors (including 1 spare GC sector) |
| **Free Flash Headroom** | **~399 KB** | Available for growth without shrinking `/etc` |

---

## 3. Dual-Core Architecture & Execution Model

```text
  ┌────────────────────────── Core 1 (Embassy Async Net) ───────────────────────────────┐
  │  CYW43439 (STA + SoftAP + WL_GPIO0) ──▶ smoltcp (TCP/UDP) ──▶ Socket Multiplexer    │
  │   Telnet :23 | HTTP/WS :80 | SoftAP DHCP/DNS | mDNS | NTP | Outbound HTTP Client    │
  └───────────────────────────────────────┬─────────────────────────────────────────────┘
                                          │ Lock-Free SPSC Rings + RP2040 SIO Doorbells
                                          │ (+ PAUSE_FOR_FLASH / ACK / RESUME handshake)
  ┌───────────────────────────────────────▼─────────────────────────────────────────────┐
  │                Core 0 (Custom Scratch Async Executor — 100% MC/DC)                  │
  │                                                                                     │
  │  [pico-net-svc]  HTTP/1.1 + WS + Route Table + Telnet IAC + Basic Auth + SoftAP UI  │
  │         │                              │                                            │
  │         │ (TTY stream)                 │ (/api/fs/*, /api/exec, /www/*, routes)     │
  │         ▼                              │                                            │
  │  [Session / Virtual TTY Manager] ◀─────┼── USB-CDC (/dev/console/usb0, no login)    │
  │         │                              │                                            │
  │         ▼                              │                                            │
  │  [pico-shell + pico-pipe + pico-tools] │                                            │
  │   Lexer/Parser, 6-Job Table,           │                                            │
  │   8×512 B Pipes, Stream Applets        │                                            │
  │         │                              │                                            │
  │         ▼                              ▼                                            │
  │  [pico-vfs] Unified Namespace: /dev/*  │  /etc/* (pico-flashfs)  │  /tmp/*  │ /bin  │
  └───────────────────────────────────────┬─────────────────────────────────────────────┘
                                          ▼
  ┌─────────────────────── HAL Trait Boundary (pico-hal-traits) ────────────────────────┐
  │  firmware/pico-w-bsp (RP2040 HW glue)   │   crates/pico-sim (macOS/Linux Host Sim)  │
  └─────────────────────────────────────────┴───────────────────────────────────────────┘
```

### Core 0: Custom Stackless Async Executor (`pico-exec`)
- Written from scratch in `#![no_std]` Rust with **zero heap allocation**.
- Fixed static task table (e.g., 32 task slots) storing pinned `Future` state machines inline in bounded static storage.
- Timer wheel / deadline queue driven by a monotonic microsecond `Clock` HAL trait.
- Exposes a deterministic `poll_once()` / `advance_time()` API so host unit tests and `pico-sim` can step pipelines, debouncers, and timers deterministically with zero flakiness.
- Feeds the RP2040 hardware watchdog on every outer run loop pass.

### Core 1: Embassy Network Runner (`cyw43` + `smoltcp`)
- Runs `embassy-executor` dedicated solely to the CYW43439 PIO gSPI driver, Wi-Fi state machine (STA/SoftAP/Scan), `wl0` LED updates, and `smoltcp` TCP/UDP sockets.
- Communicates with Core 0 exclusively via fixed lock-free SPSC ring buffers and RP2040 SIO doorbells — **no shared mutable OS state** crosses the core boundary.

### Dual-Core QSPI Flash-Write Safety Protocol
Because erasing (4 KB) or programming (256 B) RP2040 QSPI flash disables XIP across the entire chip:
1. Core 0 initiates a flash operation and sends `PAUSE_FOR_FLASH` over the SIO FIFO to Core 1.
2. Core 1 acknowledges (`ACK`) and enters a small RAM-resident (`#[link_section = ".data"]`) spin loop with interrupts masked, touching zero flash addresses.
3. Core 0 executes its RAM-resident flash erase/program routine (~5–45 ms), re-enables XIP cache, and sends `RESUME` to Core 1.

---

## 4. Unified VFS & `/dev/*` Device Tree (`pico-vfs`)

Every file and device implements one unified `#![no_std]` async stream model (`open`, `read`, `write`, `list`, `stat`, `remove`) over `&[u8]` buffers. Device nodes avoid binary `ioctl` structs in favor of human-readable UTF-8 newline-delimited lines.

```text
/
├── dev/
│   ├── gpio/
│   │   ├── 0..28/
│   │   │   ├── mode        # r/w: "in" | "out" | "in_up" | "in_down" | "pwm"
│   │   │   ├── val         # r/w: "0" | "1"
│   │   │   └── edge        # read-only blocking stream: emits "rising\n" | "falling\n" on IRQ
│   │   └── wl0/
│   │       └── val         # r/w: "0" | "1" (CYW43439 onboard LED bridged via Core 0↔1 IPC)
│   ├── pwm/
│   │   └── 0..7/
│   │       ├── freq        # r/w: integer Hz (e.g. "1000\n")
│   │       ├── duty        # r/w: 0..10000 (0.01% duty cycle resolution)
│   │       └── enable      # r/w: "0" | "1"
│   ├── adc/
│   │   ├── 0..2            # read: millivolts "0".."3300\n"
│   │   └── temp            # read: RP2040 die temperature in 0.1°C (e.g. "24.3\n")
│   ├── time/
│   │   ├── uptime          # read: monotonic milliseconds since boot
│   │   ├── wall            # r/w: UNIX epoch seconds (synced via SNTP when online)
│   │   └── tick            # r/w: write period (e.g. "500ms"); read blocks and emits tick count
│   ├── net/
│   │   └── wifi/
│   │       ├── status      # read: "down" | "ap <ip>" | "up <ip> rssi=<dbm>"
│   │       ├── scan        # read: lines "<rssi> <sec> <ssid>"
│   │       └── ctl         # write: "connect" | "disconnect" | "ap"
│   ├── console/
│   │   ├── usb0            # USB-CDC ACM serial stream
│   │   ├── null            # writes discarded; reads immediate EOF
│   │   └── zero            # reads infinite '\0' stream; writes discarded
│   └── sys/
│       ├── mem             # read: static pool utilization (tasks, pipes, VFS handles, flashfs)
│       ├── jobs            # read: active background pipelines/tasks
│       └── reboot          # write: "now" | "bootsel" | "factory-reset"
├── etc/                    # Persistent wear-leveled Flash FS (pico-flashfs, 1 MB)
│   ├── hostname            # e.g. "onair" -> advertised on LAN as onair.local
│   ├── wifi.conf           # SSID and passphrase (key=value lines)
│   ├── auth.conf           # username, random salt, SHA-256(salt || password) hex
│   ├── init.sh             # Startup script run automatically once core OS mounts /etc
│   ├── http.routes         # Declarative custom HTTP route table
│   └── www/                # User-uploaded static HTML/JS/CSS served at /www/*
├── tmp/                    # Bounded 16 KB in-RAM scratch filesystem (lost on reboot)
└── bin/                    # Read-only virtual directory listing all built-in tools
```

### Error Semantics
All VFS operations return typed, panic-free `VfsError` variants (`NotFound`, `PermissionDenied`, `InvalidInput`, `AlreadyExists`, `NoSpace`, `Busy`, `BrokenPipe`, `IoError`).

---

## 5. Persistent Flash Filesystem (`pico-flashfs`)

`/etc` is backed by **pico-flashfs**, written from scratch in pure `#![no_std]` Rust (~500 LOC) tailored to RP2040 QSPI flash geometry (4 KB erase sectors, 256 B program pages, `0xFF` erased state).

- **Region Layout:** 256 × 4 KB sectors (1 MB total). One sector is always held empty as the reserved garbage-collection (GC) target.
- **Sector Header (16 bytes):** `[magic: u32, erase_gen: u32, sector_seq: u32, header_crc32: u32]`.
- **Page-Aligned Log Records:** Each mutation appends a record padded to a 256 B flash page boundary:
  `[magic: u32 | seq: u32 | kind: u8 (Write/Delete/Mkdir) | path_len: u16 | data_len: u32 | path_utf8 | data | crc32: u32]`.
- **Power-Loss Safe Mount:** On boot, `pico-flashfs` scans valid sectors ordered by `seq`, verifies each record's CRC32, populates a fixed-capacity in-RAM path index (path hash + active `(sector, offset, len)`), and cleanly ignores any partially written or corrupted tail record left by a mid-write power loss.
- **Wear-Leveling GC:** Before space runs out, live records from the oldest non-empty sector are copied into the current head/spare sector with newer `seq` numbers, verified, and only then is the old sector erased.
- **Factory Reset:** Erases all 256 sectors cleanly and leaves an unprovisioned `/etc` ready for SoftAP `/setup` or USB-CDC provisioning.
- **Verification:** Host test suite injects simulated power cuts at **every byte and page boundary** across writes, deletes, overwrites, and GC cycles.

---

## 6. Pipes, Pure Pipeline Shell & Built-In Toolbox

### Bounded Async Pipes (`pico-pipe`)
- Pool of 8 × 512 B single-producer, single-consumer (SPSC) async ring buffers.
- Supports `async read` (suspends when empty until data or writer-close EOF) and `async write` (suspends when full until reader drains or returns `BrokenPipe` on reader drop).
- Guarantees O(1) RAM consumption even on infinite streams (e.g., `cat /dev/gpio/15/edge | grep rising | ...`).

### Pure Pipeline Shell (`pico-shell`, ~600 LOC)
A clean, non-POSIX, strongly typed pipeline grammar designed for unambiguous parsing and full MC/DC coverage:
- **Supported Constructs:**
  - Pipelines: `cmd1 | cmd2 | cmd3`
  - Redirections: `> file` (truncate/create), `>> file` (append), `< file` (stdin)
  - Chaining & Concurrency: `;` (sequence), `&&` (on exit `0`), `||` (on non-zero exit), `&` (background job)
  - Variables & Substitution: `NAME=val`, `$NAME`, `${NAME}`, `$(cmd ...)` (bounded capture buffer)
  - Quoting & Comments: `'single'`, `"double"`, `\escape`, `# line comments`
- **No Heap, Bounded Arenas:** Static token buffer, AST command array, environment table, and **6 concurrent job slots**.
- **Cancellation:** `Ctrl-C` on an interactive TTY cancels the foreground job's tasks and closes its pipes cleanly without affecting background `&` jobs.

### v1 Built-In Tools (`pico-tools`)

| Category | Tools |
|---|---|
| **Files & Directories** | `ls`, `cat`, `echo`, `tee`, `head`, `tail`, `cp`, `rm`, `mkdir`, `stat` |
| **Text & Stream Filters** | `grep`, `cut`, `tr`, `wc` |
| **Embedded Stream Primitives** | `cmp` (`-gt\|-lt\|-eq\|-ne`), `changed` (suppress duplicate consecutive lines), `debounce <ms>`, `toggle [file]`, `watch <ms> <cmd>` |
| **System, Scripting & Net** | `jobs`, `kill`, `sleep`, `uptime`, `free`, `wifi`, `passwd`, `reboot`, `sh`, `httpget`, `httppost`, `help` |

---

## 7. Networking, SoftAP Provisioning, Auth & WebUI (`pico-net-svc`)

### Boot & Provisioning State Machine
1. Boot initializes Core 0 executor, `/dev/*`, and mounts `/etc` (`pico-flashfs`).
2. **USB-CDC (`/dev/console/usb0`)** starts immediately with **no login** as the physical rescue/provisioning console.
3. **Configuration Check:** If `/etc/auth.conf` **or** `/etc/wifi.conf` is missing (or STA connection fails past retry timeout):
   - Core 1 launches open **SoftAP `picoOS-XXXX`** (`192.168.4.1/24`, suffix from RP2040 unique flash ID).
   - Minimal **DHCPv4 server** leases `192.168.4.2..16`; minimal **wildcard DNS responder** answers all A-record queries with `192.168.4.1`.
   - HTTP server enters **Setup-Only Lockout**: only `GET /setup`, `POST /setup`, and captive-portal redirect endpoints are active. Normal `/`, `/api/*`, `/www/*`, `/etc/http.routes`, and Telnet `:23` remain **locked** until a valid Wi-Fi SSID/PSK and admin password are saved.
4. **Normal Online Mode:**
   - Core 1 joins the configured Wi-Fi network (STA mode + DHCPv4), starts **mDNS** (`<hostname>.local`), and queries **SNTP** to populate `/dev/time/wall`.
   - Core 0 runs `/etc/init.sh` (if present).
   - Telnet (`:23`) and HTTP/WebSocket (`:80`) begin accepting authenticated connections.

### Security Model
- **Password Storage (`/etc/auth.conf`):** Stores `username`, random 16-byte salt (from RP2040 ROSC/ring-oscillator whitened entropy), and `SHA-256(salt || password)` hex digest; verified with **constant-time byte comparison**.
- **Telnet (`:23`):** RFC 854 IAC negotiation/filtering followed by `Username:` / `Password:` prompt (with input echo suppressed) before attaching the session to the Virtual TTY shell.
- **HTTP & WebUI (`:80`):** **HTTP Basic Auth** verified against `/etc/auth.conf` on every protected endpoint (`/` WebUI, `WS /ws/tty`, `/api/fs/*`, `/api/exec`, `/www/*`). Unauthenticated requests receive `401 Unauthorized` with `WWW-Authenticate: Basic realm="picoOS"`.
- **Declarative Route Opt-In (`public`):** Routes in `/etc/http.routes` require HTTP Basic Auth by default unless explicitly marked `public` for trusted home LAN widgets/triggers.
- **Factory Reset:** Triggered either via USB-CDC (`echo factory-reset > /dev/sys/reboot` or `passwd` reset) or by holding a designated hardware reset GPIO pin low (or BOOTSEL) during the boot window.

### HTTP Endpoints & Vanilla WebUI
- **`GET /`** — Single gzipped vanilla HTML/CSS/JS bundle (≤35 KB in Flash XIP):
  1. **Web Terminal:** Interactive VT100 terminal connected to `WS /ws/tty`.
  2. **VFS & GPIO Dashboard:** Live view and direct toggle/slider controls for GPIOs, `wl0`, PWM, ADC/temp, and Wi-Fi status.
  3. **File Editor:** Browse, create, edit, and save `/etc/init.sh`, `/etc/http.routes`, `/etc/www/*`, and `/tmp/*`.
- **`GET | PUT | DELETE /api/fs/<path>`** — Direct REST access to VFS files and directory listings.
- **`POST /api/exec`** — Run a shell command/pipeline and stream stdout in the HTTP response.
- **`GET /www/*`** — Serve custom project pages from `/etc/www/*` (Basic Auth required by default).
- **Declarative `/etc/http.routes`:**
  ```text
  # <METHOD> <PATH> [auth|public] <PIPELINE...>
  GET /light/on   public echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
  GET /light/off  public echo 0 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
  GET /temp       auth   cat /dev/adc/temp
  ```
- **Outbound HTTP (`httpget` / `httppost`):** Minimal streaming HTTP/1.1 client over Core 1 `smoltcp` TCP sockets so sensor/button pipelines can trigger LAN webhooks or Home Assistant endpoints.

---

## 8. End-to-End Example: `OnAir` on picoOS

Recreating [gaurangsinha/OnAir](https://github.com/gaurangsinha/OnAir) on picoOS requires **zero Rust recompilation or reflashing** — only saving three files via the WebUI editor or USB-CDC:

1. **`/etc/init.sh`** (configure GPIO 22 output, default off, and bind an optional physical desk button on GPIO 15):
   ```sh
   echo out > /dev/gpio/22/mode
   echo 0 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
   cat /dev/gpio/15/edge | grep rising | debounce 50 | toggle /dev/gpio/22/val | tee /dev/gpio/wl0/val &
   ```
2. **`/etc/http.routes`** (expose simple endpoints for curl, Stream Deck, or custom page):
   ```text
   GET /light/on   public echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
   GET /light/off  public echo 0 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
   GET /light      public cat /dev/gpio/22/val
   ```
3. **`/etc/www/index.html`** (custom `ON AIR` UI calling `fetch('/light/on')` / `fetch('/light/off')` and reading `/light` or `/api/fs/dev/gpio/22/val`).

Once saved, the sign can be driven interchangeably from `http://onair.local/` (built-in WebUI), `http://onair.local/www/` (custom OnAir UI), `curl http://onair.local/light/on`, Telnet (`telnet onair.local`), USB-CDC, or the physical GPIO 15 button.

---

## 9. 100% MC/DC Verification Contract (`xtask mcdc`)

Mainline `rustc` removed its experimental `-Zcoverage-options=mcdc` flag in late 2025 while re-implementing native MC/DC under `rust-lang/goals#638`. To achieve **mathematically equivalent 100% masking MC/DC** in `#![no_std]` Rust today — and run seamlessly on developer machines without waiting on compiler rewrites — picoOS enforces a strict two-part automated gate across every core OS crate (`crates/pico-*`, excluding `pico-sim` binary entrypoint glue and `firmware/pico-w-bsp` hardware registers):

1. **AST Structural Rule (`cargo xtask mcdc` via `syn`):**
   - **Max 2 atomic conditions per boolean decision:** Every decision (`if`, `while`, `match` guard, or boolean assignment) may contain at most 2 atomic conditions (`a`, `a && b`, or `a || b`). Compound expressions with 3+ conditions must be decomposed into named boolean bindings or sequential early-return checks. Under short-circuit evaluation, 100% branch coverage on ≤2-condition decisions is **mathematically equivalent to 100% masking MC/DC**.
   - **Zero hidden panic branches:** Non-test code in core crates forbids `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unreachable!()`, unchecked slice indexing (`arr[i]`), and `#[coverage(off)]` / `#[no_coverage]`.
2. **100.00% Branch & Structural Coverage (`cargo +nightly llvm-cov --branch`):**
   - All core OS crates must reach **100.00% line, 100.00% region, 100.00% function, and 100.00% branch coverage** on the host test suite.
   - When native `--mcdc` lands in upstream `rustc`, `xtask mcdc` will enable `--mcdc` directly alongside the existing checks.
3. **Cross-Compilation & Host Simulator (`pico-sim`):**
   - Every commit must also verify `cargo check --target thumbv6m-none-eabi` across all `crates/pico-*` libraries and `firmware/pico-w-bsp`.
   - `crates/pico-sim` runs the full OS natively on macOS/Linux against virtual GPIOs/LEDs, file-backed `pico-flashfs`, `localhost:2323` Telnet, and `localhost:8080` HTTP/WebUI.

---

## 10. Workspace Layout & Phased Delivery Plan

```text
picoOS/
├── README.md                   # Simple plain-English project overview
├── DESIGN.md                   # This locked system specification
├── TASKS.md                    # Master task tracker index
├── tasks/                      # Detailed per-phase checklists with measurable outcomes
│   ├── phase-0.md
│   ├── phase-1.md
│   ├── phase-2.md
│   ├── phase-3.md
│   └── phase-4.md
├── crates/                     # 100% #![no_std], host-testable, 100% MC/DC gated
│   ├── pico-hal-traits/        # Gpio, Pwm, Adc, Clock, Flash, Net, Console, Sys traits
│   ├── pico-exec/              # Custom stackless async executor + timer wheel
│   ├── pico-pipe/              # Bounded async SPSC ring pipes
│   ├── pico-flashfs/           # CRC32 log-structured wear-leveled Flash FS
│   ├── pico-vfs/               # Unified VFS, /dev/*, /etc mount, /tmp ramfs, /bin
│   ├── pico-shell/             # Pure pipeline lexer, parser, evaluator & job runner
│   ├── pico-tools/             # Single-purpose UNIX & embedded stream applets
│   ├── pico-net-svc/           # HTTP/WS, WebUI, /etc/http.routes, Telnet, Auth, SoftAP, mDNS/NTP
│   ├── pico-kernel/            # Top-level OS wiring & Virtual TTY over HAL traits
│   └── pico-sim/               # Host simulator (virtual Pico W on macOS/Linux)
├── firmware/
│   └── pico-w-bsp/             # Thin RP2040 + Core 1 Embassy/CYW43/smoltcp + USB-CDC + UF2 build
├── examples/
│   └── onair/                  # Ready-to-use OnAir sample config & custom WebUI page
└── xtask/                      # `cargo xtask mcdc`, `check-env`, `uf2`, and HIL runners
```

See [TASKS.md](TASKS.md) for the complete breakdown of all 39 tasks across **Phases 0–4**, each with explicit dependencies, scope, and measurable completion tests.
