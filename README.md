# picoOS

A small, UNIX-style operating system built from scratch in Rust for the **Raspberry Pi Pico W** (RP2040).

## What we're building

Instead of writing, compiling, and flashing new firmware every time you build a small project around the house (like a Wi-Fi "On Air" sign, a desk button, or a temperature monitor), **picoOS** turns your Pico W into a tiny standalone computer where hardware acts like ordinary text files.

Everything is a file, each built-in command does one small job well, and you connect commands with pipes (`|`) to create new behavior in seconds without reflashing:

```sh
# Turn on an "On Air" sign on GPIO 22 and the Pico W's onboard LED at the same time
echo 1 | tee /dev/gpio/22/val > /dev/gpio/wl0/val
```

You can save startup pipelines in `/etc/init.sh` so your project starts automatically whenever the Pico W powers on.

## How you use it

- **USB Serial:** Plug the Pico W into your computer for an instant rescue and setup terminal (no login required locally).
- **Wi-Fi Setup Hotspot:** On first boot (or if Wi-Fi is not configured yet), the board starts a temporary `picoOS-XXXX` hotspot with a setup page to enter your Wi-Fi credentials and set an admin password.
- **Telnet & Web UI:** Once on your network, reach the board at `<hostname>.local` using password-protected **Telnet** or your **web browser**. The Web UI includes a live terminal, a pin/file dashboard, a file editor, and support for hosting your own HTML pages under `/etc/www/`.

## How it is built

- Written from scratch in `#![no_std]` Rust with **zero dynamic heap allocation** in the kernel.
- Designed around a clean hardware abstraction boundary so core OS crates run and test natively on a host simulator (`pico-sim`) as well as on real RP2040 hardware (`USB BOOTSEL` UF2 flashing).
- Guarded by a **100% MC/DC structural coverage gate** across all core OS code.

## Documentation

- [System Design Specification](DESIGN.md) — full architecture, memory budgets, VFS layout, shell grammar, networking, and MC/DC verification rules.
- [Project Task Tracker](TASKS.md) — phase-by-phase breakdown with measurable completion criteria.
- [License](LICENSE) — Apache License 2.0.
