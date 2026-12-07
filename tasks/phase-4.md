# Phase 4 — Wi-Fi, SoftAP Provisioning, Auth, Telnet, WebUI & `OnAir` Showcase

Goal: Complete the core-1 CYW43439 + `smoltcp` network stack, SoftAP captive provisioning, password protection across Telnet and HTTP/WebUI, mDNS/NTP/outbound HTTP tools, and demonstrate the full [OnAir](https://github.com/gaurangsinha/OnAir) project running on a real Pico W without writing firmware.

- [ ] **P4-01: Salted SHA-256 Auth, `/etc/auth.conf`, `passwd` & HTTP Basic Auth (`pico-net-svc`, `pico-tools`)**
  - **Dependencies:** P2-04
  - **Scope:** Implement pure-Rust `#![no_std]` SHA-256 + constant-time byte compare, Base64 decoder, `/etc/auth.conf` parser/writer (`username`, 16-byte random salt, SHA-256 digest hex), HTTP `Authorization: Basic ...` verifier, and the `passwd` CLI command (usable locally over USB-CDC or authenticated TTY).
  - **Measurable Outcome:** Unit tests verify salt generation, constant-time mismatch rejection, HTTP Basic header parsing (valid, wrong password, malformed Base64, missing header), and `passwd` persistence; `cargo xtask mcdc -p pico-net-svc -p pico-tools` passes at `100.00%`.

- [ ] **P4-02: Telnet Server, RFC 854 IAC Filter & Login Gate (`pico-net-svc`)**
  - **Dependencies:** P1-09, P4-01
  - **Scope:** Implement a streaming RFC 854 Telnet IAC state machine (negotiating `ECHO` and `SGA`, stripping/handling IAC commands cleanly), a `Username:`/`Password:` login state machine (password input hidden) verified against `/etc/auth.conf`, and binding to `VirtualTty` upon authentication (failing closed if `/etc/auth.conf` is absent).
  - **Measurable Outcome:** Tests simulate split TCP packets with embedded IAC sequences, failed logins (max attempts disconnect cleanly), unprovisioned lockout, and successful authenticated command pipelines; `cargo xtask mcdc -p pico-net-svc` passes at `100.00%`.

- [ ] **P4-03: Streaming HTTP/1.1 Server, WebSocket TTY, `/api/fs/*`, `/api/exec` & `/www/*` (`pico-net-svc`)**
  - **Dependencies:** P4-01
  - **Scope:** Implement a bounded, zero-heap streaming HTTP/1.1 parser & response writer (`GET /api/fs/<path>`, `PUT /api/fs/<path>`, `DELETE /api/fs/<path>`, `POST /api/exec`, `GET /www/*` with MIME types & path-traversal safety) plus RFC 6455 WebSocket upgrade (`WS /ws/tty`) bridging browser terminal I/O to `VirtualTty`, enforcing HTTP Basic Auth on all endpoints.
  - **Measurable Outcome:** Host tests exercise fragmented HTTP requests, 401 challenges without credentials, CRUD operations on `/api/fs/*`, `/api/exec` pipeline streaming, `/www/*` static serving + `..` traversal rejection, and WebSocket masking/unmasking frames; `cargo xtask mcdc -p pico-net-svc` passes at `100.00%`.

- [ ] **P4-04: Declarative `/etc/http.routes` Parser & Auth/`public` Dispatcher (`pico-net-svc`)**
  - **Dependencies:** P4-03
  - **Scope:** Implement `/etc/http.routes` parser (`<METHOD> <PATH> [auth|public] <PIPELINE...>`) and request dispatcher: routes default to requiring HTTP Basic Auth unless explicitly marked `public`, returning the pipeline's stdout as `200 OK` (or `500`/`400` on command/parse failure).
  - **Measurable Outcome:** Tests verify `public` routes (e.g. `GET /light/on public ...`) execute without credentials while `auth` (or omitted-keyword) routes reject unauthenticated calls with `401`, and malformed route lines are safely skipped with diagnostics; `cargo xtask mcdc -p pico-net-svc` passes at `100.00%`.

- [ ] **P4-05: Single-Bundle Gzipped Vanilla WebUI (`pico-net-svc`)**
  - **Dependencies:** P4-03
  - **Scope:** Author a clean, zero-dependency vanilla HTML/CSS/JS single-page WebUI (and build-time gzip compression) embedded in XIP flash (`Content-Encoding: gzip`), providing: (1) WebSocket Terminal (`WS /ws/tty`), (2) Live VFS/GPIO/PWM/ADC/Wi-Fi Dashboard polling `/api/fs/*`, and (3) File Editor for `/etc/init.sh`, `/etc/http.routes`, `/etc/www/*`, and `/tmp/*`.
  - **Measurable Outcome:** Gzipped bundle size is `<= 35 KB` (checked automatically in build/test), `GET /` returns `200 OK` with `Content-Encoding: gzip` when authenticated, and `pico-net-svc` coverage remains `100.00%`.

- [ ] **P4-06: SoftAP Captive Portal Protocol: DHCPv4, Wildcard DNS & `/setup` Lockout (`pico-net-svc`)**
  - **Dependencies:** P4-03
  - **Scope:** Implement minimal `#![no_std]` DHCPv4 server (`192.168.4.2..16`), wildcard DNS A-record responder (`* -> 192.168.4.1`), captive-portal redirect endpoints, and the `ProvisioningState` machine: when `/etc/auth.conf` or `/etc/wifi.conf` is missing (or STA fails), lock out `/`, `/api/*`, `/www/*`, `/etc/http.routes`, and Telnet, serving only `/setup` (`GET` & `POST`) which writes `/etc/wifi.conf`, `/etc/hostname`, and `/etc/auth.conf` before transitioning to STA mode.
  - **Measurable Outcome:** Packet-level tests validate DHCP Discover/Offer/Request/Ack, DNS queries returning `192.168.4.1`, lockout rejecting `/api/fs/*` during setup, `POST /setup` validation (requiring non-empty password & SSID), and transition to authenticated online mode; `cargo xtask mcdc -p pico-net-svc` passes at `100.00%`.

- [ ] **P4-07: mDNS Responder (`<hostname>.local`), SNTP Client & Outbound `httpget`/`httppost` (`pico-net-svc`, `pico-tools`)**
  - **Dependencies:** P4-03
  - **Scope:** Implement minimal mDNS A-record responder advertising `<hostname>.local`, SNTP UDP client syncing `/dev/time/wall`, `wifi` CLI tool (`wifi status|scan|connect|ap`), and streaming outbound `httpget <url>` / `httppost <url> [body]` built-ins in `pico-tools` over `NetControl` sockets.
  - **Measurable Outcome:** Host packet/socket tests verify mDNS responses for `<hostname>.local` (ignoring unrelated hosts), SNTP timestamp parsing into `/dev/time/wall`, and `httpget`/`httppost` piping responses cleanly to stdout; `cargo xtask mcdc -p pico-net-svc -p pico-tools` passes at `100.00%`.

- [ ] **P4-08: Core 1 CYW43439 (STA + SoftAP + `wl0`) & `smoltcp` Bridge (`firmware/pico-w-bsp`)**
  - **Dependencies:** P3-05, P4-06, P4-07
  - **Scope:** Bring up `cyw43` + `cyw43-pio` + `embassy-net`/`smoltcp` on RP2040 Core 1 with bundled CYW43 firmware + CLM blobs; wire SoftAP `picoOS-XXXX` fallback (using RP2040 flash unique ID), STA mode, `WL_GPIO0` (`/dev/gpio/wl0/val`), Wi-Fi scan/status/ctl, and lock-free SPSC socket/event rings to Core 0's `pico-net-svc`, while validating the static SRAM budget (`<= 180 KB` allocated of `264 KB`).
  - **Measurable Outcome:** `cargo xtask uf2 --release` succeeds with total static SRAM `<= 180 KB`; on real Pico W hardware, an unprovisioned board broadcasts `picoOS-XXXX`, completes `/setup`, joins home Wi-Fi, resolves via `ping <hostname>.local`, syncs `/dev/time/wall`, and runs authenticated Telnet + WebUI.

- [ ] **P4-09: Networked Host Simulator (`localhost:8080` WebUI + `localhost:2323` Telnet) (`pico-sim`)**
  - **Dependencies:** P4-06, P4-07
  - **Scope:** Extend `crates/pico-sim` to bind `pico-net-svc` to host TCP sockets (`127.0.0.1:8080` HTTP/WS, `127.0.0.1:2323` Telnet) alongside USB-CDC stdin/stdout and `--flash`, allowing full browser WebUI, `/setup`, Telnet, and custom `/www/*` testing on macOS without hardware.
  - **Measurable Outcome:** Automated host integration test boots `pico-sim`, tests the `/setup` lockout flow, completes provisioning over HTTP, authenticates via HTTP Basic Auth (`GET /`, `PUT /api/fs/tmp/test`, `WS /ws/tty`) and Telnet `:2323`, and verifies `cargo xtask mcdc` stays at `100.00%`.

- [ ] **P4-10: End-to-End `OnAir` Example (`examples/onair/*`) & Real Pico W Verification**
  - **Dependencies:** P4-08, P4-09
  - **Scope:** Create `examples/onair/` containing `init.sh`, `http.routes`, and `www/index.html` recreating [gaurangsinha/OnAir](https://github.com/gaurangsinha/OnAir) on picoOS (GPIO 22 sign + `wl0` onboard LED + optional GPIO 15 debounced toggle button + `/light/on` & `/light/off` routes), plus a deployment script/README snippet pushing files via `/api/fs/*`.
  - **Measurable Outcome:** Flashed on a real Pico W: (1) unprovisioned board sets up via `picoOS-XXXX` SoftAP, (2) uploading `examples/onair/*` without reflashing survives a hard power cycle, (3) `http://onair.local/` (authenticated WebUI), `http://onair.local/www/` (custom OnAir UI), `curl http://onair.local/light/on`, Telnet, USB-CDC, and a physical GPIO 15 button all toggle GPIO 22 and `wl0` reliably, and `cargo xtask mcdc` exits `0`.
