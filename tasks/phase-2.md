# Phase 2 — Persistent Flash FS, Embedded Stream Toolbox & Boot Scripts

Goal: Build the power-loss-safe `pico-flashfs` from scratch, mount persistent `/etc`, complete the text & embedded stream-processing UNIX tools (`grep`, `debounce`, `toggle`, `watch`, etc.), add `sh` + `/etc/init.sh` boot execution, and test power cuts and persistence in `pico-sim`.

- [x] **P2-01: CRC32 & 256 B Page-Aligned Record Codec (`pico-flashfs`)**
  - **Dependencies:** P1-01
  - **Scope:** Implement pure-Rust `#![no_std]` CRC32 (IEEE 802.3), 16-byte sector header codec (`magic`, `erase_gen`, `sector_seq`, `header_crc32`), and 256 B page-aligned log record encoder/decoder (`Write`, `Delete`, `Mkdir`) with strict bounds validation against `FlashDevice`.
  - **Measurable Outcome:** Round-trip and single-bit-flip corruption tests verify every header/record field fails validation cleanly without panicking; `cargo xtask mcdc -p pico-flashfs` passes at `100.00%`.

- [x] **P2-02: Log-Structured Append, Mount Recovery & RAM Index (`pico-flashfs`)**
  - **Dependencies:** P2-01
  - **Scope:** Implement `FlashFs::mount()` and `format()`, scanning all 256 × 4 KB sectors, rebuilding the fixed-size in-RAM path index, honoring `Delete` tombstones, handling partial/torn tail records at mount time, and implementing VFS operations (`open`, `read`, `write`, `append`, `truncate`, `list`, `stat`, `mkdir`, `rm`).
  - **Measurable Outcome:** Tests verify formatting, hierarchical `/etc/www/index.html` create/read/overwrite/delete across remounts, ignoring torn tail records while preserving earlier valid data, and bounded-index overflow error; `cargo xtask mcdc -p pico-flashfs` passes at `100.00%`.

- [x] **P2-03: Wear-Leveling Compaction & Power-Loss Fault-Injection Suite (`pico-flashfs`)**
  - **Dependencies:** P2-02
  - **Scope:** Implement sector garbage collection (GC) using the 1 reserved spare sector, copying live records with bumped `seq` numbers before erasing the oldest sector, plus an exhaustive fault-injection `MockFlash` test harness that aborts writes/erases at arbitrary byte offsets.
  - **Measurable Outcome:** Host stress test overwrites files across 50+ full-flash cycles triggering multiple GC rotations and injects power loss at every page boundary during write and GC without losing any previously committed file; `cargo xtask mcdc -p pico-flashfs` passes at `100.00%`.

- [x] **P2-04: Mount `/etc` in VFS & Factory-Reset Flow (`pico-vfs`)**
  - **Dependencies:** P1-05, P2-03
  - **Scope:** Mount `pico-flashfs` at `/etc` in `pico-vfs`, report flash utilization in `/dev/sys/mem`, and implement `echo factory-reset > /dev/sys/reboot` (and `SysControl::factory_reset`) to cleanly erase `/etc` before rebooting.
  - **Measurable Outcome:** VFS tests persist files in `/etc`, remount a fresh `PicoKernel` over the same `MockFlash` verifying persistence, and verify `factory-reset` wipes `/etc` completely; `cargo xtask mcdc -p pico-vfs` passes at `100.00%`.

- [x] **P2-05: Text & Embedded Stream Filter Tools (`pico-tools`)**
  - **Dependencies:** P1-08
  - **Scope:** Implement the remaining stream & embedded utilities in `crates/pico-tools`: `grep` (line substring/invert `-v`), `cut` (`-d`, `-f`), `tr`, `wc` (`-l`, `-w`, `-c`), `cmp` (`-gt`, `-lt`, `-eq`, `-ne`), `changed` (suppress duplicate consecutive lines), `debounce <ms>`, `toggle [file]`, and `watch <ms> <cmd>`.
  - **Measurable Outcome:** Deterministic executor-time tests prove `debounce 50` collapses 10 ms bounce bursts into one event, `changed` suppresses duplicates, `toggle /dev/gpio/22/val` flips `0↔1` per input line, `watch` ticks cleanly and stops on `Ctrl-C`/`BrokenPipe`; `cargo xtask mcdc -p pico-tools` passes at `100.00%`.

- [x] **P2-06: Script Runner (`sh`) & Automatic `/etc/init.sh` Boot Execution (`pico-shell`, `pico-kernel`)**
  - **Dependencies:** P1-09, P2-04, P2-05
  - **Scope:** Implement the `sh <path>` built-in to execute line-by-line scripts with `#` comment support, `$VAR` propagation, and non-zero error reporting; hook `PicoKernel::boot()` to execute `/etc/init.sh` automatically if present (continuing safely if missing or failing).
  - **Measurable Outcome:** Kernel boot tests verify `/etc/init.sh` initializes GPIO 22 and launches a background `cat /dev/gpio/15/edge | grep rising | debounce 50 | toggle /dev/gpio/22/val &` pipeline automatically on startup, and that missing/broken `init.sh` never hangs boot; `cargo xtask mcdc` passes at `100.00%`.

- [x] **P2-07: File-Backed Persistent Flash in Host Simulator (`pico-sim`)**
  - **Dependencies:** P2-06
  - **Scope:** Add `--flash <path>` option (defaulting to `.pico-sim-flash.bin`, 1 MB) to `pico-sim` so `/etc` persists across simulator restarts, plus an interactive command/flag to trigger simulated GPIO edge events (`rising`/`falling`) for testing hardware pipelines on macOS.
  - **Measurable Outcome:** An automated test boots `pico-sim --flash <tmp>`, writes `/etc/init.sh`, exits, restarts `pico-sim` on the same flash image, injects a virtual GPIO 15 rising edge, and asserts `/dev/gpio/22/val` toggles from `0` to `1`.
