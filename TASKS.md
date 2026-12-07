# picoOS Task Tracker

Master checklist tracking **picoOS v1** from workspace setup through a live Raspberry Pi Pico W **OnAir** deployment.

## Task Conventions & Completion Rules

- **Task IDs:** `P<phase>-<nn>` (e.g., `P1-04` is Phase 1, Task 4).
- **Marking a Task Complete (`[x]`):**
  1. Every task must pass its exact **Measurable Outcome** listed in its phase file.
  2. Every task modifying core `#![no_std]` crates (`crates/pico-*`, excluding `pico-sim` binary glue) must pass `cargo xtask mcdc` with **100.00% line, region, function, and branch coverage** plus the AST structural MC/DC check (`<= 2` atomic conditions per boolean decision, zero `unwrap`/`expect`/`panic!`).
  3. Every task must keep `cargo check --target thumbv6m-none-eabi` green across all target crates.
- **Updating Totals:** When marking tasks `[x]`, update the progress count in the summary table below in the same commit.

## Phase Overview

| Phase | Checklist | Focus | Tasks | Status |
|---|---|---|---:|---|
| **Phase 0** | [Phase 0 Checklist](tasks/phase-0.md) | Workspace skeleton, toolchains, CI & 100% MC/DC gate | 5 | 5 / 5 |
| **Phase 1** | [Phase 1 Checklist](tasks/phase-1.md) | Custom async executor, pipes, VFS, `/dev/*`, pure pipeline shell & `pico-sim` | 10 | 10 / 10 |
| **Phase 2** | [Phase 2 Checklist](tasks/phase-2.md) | Persistent `pico-flashfs`, embedded stream filters, `sh` & `/etc/init.sh` | 7 | 1 / 7 |
| **Phase 3** | [Phase 3 Checklist](tasks/phase-3.md) | RP2040 bare-metal bring-up, USB-CDC console, HW drivers & UF2 flash | 7 | 0 / 7 |
| **Phase 4** | [Phase 4 Checklist](tasks/phase-4.md) | CYW43 Wi-Fi, SoftAP setup, Basic Auth, Telnet, WebUI & `OnAir` demo | 10 | 0 / 10 |
| **Total** | | **All Phases (v1)** | **39** | **16 / 39** |

## Related Documentation

- [README](README.md) — Plain-English project overview
- [System Design Specification](DESIGN.md) — Locked architecture, memory budgets, VFS tree, and MC/DC contract
