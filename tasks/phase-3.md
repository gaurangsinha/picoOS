# Phase 3 — RP2040 Bare-Metal Bring-Up & USB-CDC Console

Goal: Bring up `firmware/pico-w-bsp` on real Raspberry Pi Pico W hardware over USB BOOTSEL (`.uf2`), exposing the interactive USB-CDC serial rescue shell and real GPIO, PWM, ADC/temperature, timer, watchdog, and dual-core-safe flash storage.

- [x] **P3-01: RP2040 Memory Map, Boot2, Panic Handler & UF2 Packager (`firmware/pico-w-bsp`, `xtask uf2`)**
  - **Dependencies:** P2-06
  - **Scope:** Configure `memory.x` for RP2040 (2048 KB Flash split into firmware + 1024 KB `/etc` `pico-flashfs` partition at the top of flash, 264 KB SRAM), link `rp2040-boot2` W25Q080 stage-2 bootloader, add minimal `#[panic_handler]` (logging via reset scratch + watchdog reset), and implement `cargo xtask uf2` converting ELF -> `.uf2` (and optionally copying to mounted `/Volumes/RPI-RP2`).
  - **Measurable Outcome:** `cargo xtask uf2 --release` builds a valid RP2040 UF2 binary (`0x0A324655` magic, family ID `0xE48BFF56`), static `.data`+`.bss` SRAM fits well below the Phase 3 budget (`< 100 KB`), and a flashed Pico W boots blink-alive on hardware.

- [x] **P3-02: USB-CDC ACM Serial Console Driver (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-01
  - **Scope:** Implement non-blocking USB-CDC ACM driver (`embassy-rp` USB / `usb-device` + `usbd-serial`) bridged to Core 0's `ConsoleIo` trait (`/dev/console/usb0`), supporting hot-plugging/DTR reconnect without blocking kernel tasks when USB is disconnected.
  - **Measurable Outcome:** Plugging the Pico W into macOS enumerates `/dev/tty.usbmodem*`; connecting at `115200` displays the `pico>` prompt, runs pipelines (`ls /dev`, `echo hi > /tmp/x && cat /tmp/x`), and stays responsive after disconnecting and reconnecting the terminal.

- [ ] **P3-03: RP2040 Hardware Peripheral Drivers: GPIO, PWM, ADC/Temp, Timer & Watchdog (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-02
  - **Scope:** Implement `pico-hal-traits` for real RP2040 peripherals in `firmware/pico-w-bsp`: GPIO `0..28` (excluding internal CYW43 pins `23, 24, 25, 29`) with edge interrupts, PWM slices `0..7`, ADC channels `0..2` + internal temperature sensor (`temp` in `0.1°C`), `TIMER` microsecond clock, `ROSC` whitened `EntropySource`, and RP2040 `WATCHDOG` feeding inside the Core 0 executor loop.
  - **Measurable Outcome:** On real Pico W hardware over USB-CDC: toggling GPIO 22 lights a connected LED/multimeter (`3.3V`/`0V`), PWM dims an LED smoothly, `cat /dev/adc/temp` prints plausible room temperature (e.g., `20.0`–`35.0`), `cat /dev/time/uptime` increments monotonically, and a button on GPIO 15 fires `/dev/gpio/15/edge`.

- [ ] **P3-04: Software Reboot & Reboot-to-BOOTSEL (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-03
  - **Scope:** Implement `SysControl::reboot()` (watchdog reset) and `SysControl::bootsel()` (RP2040 ROM `reset_to_usb_boot(0, 0)`) wired to `/dev/sys/reboot` and the `reboot` command (`reboot`, `reboot --bootsel`).
  - **Measurable Outcome:** Running `echo now > /dev/sys/reboot` resets the Pico W and returns to `pico>` within `< 2s`; running `echo bootsel > /dev/sys/reboot` mounts the `RPI-RP2` USB mass-storage drive on macOS without pressing the physical BOOTSEL button.

- [ ] **P3-05: Core 1 Skeleton & SIO RAM-Resident Flash-Write Pause Protocol (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-03
  - **Scope:** Launch RP2040 Core 1 into its initial runner loop and implement the `#[link_section = ".data"]` RAM-resident QSPI flash erase/program shim with the SIO FIFO `PAUSE_FOR_FLASH` / `ACK` / `RESUME` dual-core handshake, wiring the top 1 MB flash partition to `pico-flashfs` (`/etc`).
  - **Measurable Outcome:** While Core 1 runs a continuous workload, writing `/etc/init.sh` and reading/editing files 100 times via USB-CDC succeeds with zero HardFaults, XIP bus faults, or watchdog resets, and files persist across hard power cycles.

- [ ] **P3-06: Hardware Factory-Reset Boot Trigger (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-05
  - **Scope:** Sample a designated recovery GPIO pin (e.g., GPIO 28 pulled low or BOOTSEL button state via `flash_cs` sense) during a brief startup window; if held low for `> 1.5s` at boot, run `pico-flashfs` factory reset before mounting `/etc` or running `/etc/init.sh`.
  - **Measurable Outcome:** Holding the recovery trigger at power-on erases previously saved `/etc/*` files cleanly and boots into unprovisioned state; normal boots leave `/etc/*` intact.

- [ ] **P3-07: USB-CDC Hardware-in-the-Loop Smoke Test (`cargo xtask hil-usb`)**
  - **Dependencies:** P3-04, P3-05, P3-06
  - **Scope:** Add `cargo xtask hil-usb <serial-port>` script that connects to a flashed Pico W over USB-CDC and runs an automated interactive test suite (VFS reads/writes, `/tmp` & `/etc` persistence across `echo now > /dev/sys/reboot`, GPIO, ADC temp, `debounce`, `free`).
  - **Measurable Outcome:** `cargo xtask hil-usb /dev/tty.usbmodem*` runs unattended end-to-end against real Pico W hardware and exits `0` with all assertions passing.
