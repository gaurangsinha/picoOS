use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::task::{Context, Poll, Waker};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use pico_hal_traits::{
    validate_flash_erase, validate_flash_program, validate_flash_read, validate_pwm_channel,
    validate_pwm_duty, validate_pwm_freq, AdcBank, AdcChannel, Clock, ConsoleIo, EntropySource,
    FlashDevice, GpioBank, GpioEdge, GpioLevel, GpioMode, GpioPin, HalBundle, HalError, MemStats,
    NetControl, PwmBank, RebootMode, SysControl, WifiCommand, WifiState, FLASH_ERASED_BYTE,
    FLASH_SECTOR_SIZE,
};

const NUM_USER_GPIOS: usize = 29;
const NUM_PWM_CHANNELS: usize = 8;
const SIM_FLASH_BYTES: usize = 1024 * 1024;
const CTRL_RS_DUMP_BYTE: u8 = 0x1D;
const CTRL_RS_SIM_CMD_BYTE: u8 = 0x1E;

/// Host monotonic and wall clock backing `/dev/clock/*`.
pub struct SimClock {
    start: Instant,
    wall_override_secs: Option<u64>,
    wall_set_at: Option<Instant>,
}

impl SimClock {
    /// Creates a host clock starting at elapsed `0us`.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            wall_override_secs: None,
            wall_set_at: None,
        }
    }
}

impl Default for SimClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SimClock {
    fn now_us(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn wall_epoch_secs(&self) -> Option<u64> {
        if let (Some(base), Some(since)) = (self.wall_override_secs, self.wall_set_at) {
            return Some(base.saturating_add(since.elapsed().as_secs()));
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
    }

    fn set_wall_epoch_secs(&mut self, epoch_secs: u64) {
        self.wall_override_secs = Some(epoch_secs);
        self.wall_set_at = Some(Instant::now());
    }
}

/// In-memory GPIO register bank for virtual RP2040 pins (`0..=28`) and Pico W `wl0` LED.
pub struct SimGpio {
    pins: [(GpioMode, GpioLevel); NUM_USER_GPIOS],
    wl0: GpioLevel,
    edges: [VecDeque<GpioEdge>; NUM_USER_GPIOS],
    edge_wakers: [Option<Waker>; NUM_USER_GPIOS],
}

impl SimGpio {
    /// Creates all GPIOs initialized to input-low and `wl0` low.
    pub fn new() -> Self {
        Self {
            pins: [(GpioMode::Input, GpioLevel::Low); NUM_USER_GPIOS],
            wl0: GpioLevel::Low,
            edges: [const { VecDeque::new() }; NUM_USER_GPIOS],
            edge_wakers: [const { None }; NUM_USER_GPIOS],
        }
    }

    /// Injects a virtual rising or falling edge on user pin `0..=28` and wakes any waiter.
    pub fn inject_edge(&mut self, pin: u8, edge: GpioEdge) -> Result<(), HalError> {
        let idx = usize::from(pin);
        let slot = self.pins.get_mut(idx).ok_or(HalError::InvalidPin)?;
        slot.1 = match edge {
            GpioEdge::Rising => GpioLevel::High,
            GpioEdge::Falling => GpioLevel::Low,
        };
        if let Some(queue) = self.edges.get_mut(idx) {
            queue.push_back(edge);
        }
        if let Some(wslot) = self.edge_wakers.get_mut(idx) {
            if let Some(waker) = wslot.take() {
                waker.wake();
            }
        }
        Ok(())
    }
}

impl Default for SimGpio {
    fn default() -> Self {
        Self::new()
    }
}

impl GpioBank for SimGpio {
    fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError> {
        match pin {
            GpioPin::User(n) => {
                let slot = self
                    .pins
                    .get_mut(usize::from(n))
                    .ok_or(HalError::InvalidPin)?;
                slot.0 = mode;
                Ok(())
            }
            GpioPin::WlLed => match mode {
                GpioMode::Output => Ok(()),
                GpioMode::Input
                | GpioMode::InputPullUp
                | GpioMode::InputPullDown
                | GpioMode::Pwm => Err(HalError::NotSupported),
            },
        }
    }

    fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError> {
        match pin {
            GpioPin::User(n) => Ok(self.pins.get(usize::from(n)).ok_or(HalError::InvalidPin)?.0),
            GpioPin::WlLed => Ok(GpioMode::Output),
        }
    }

    fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
        match pin {
            GpioPin::User(n) => {
                let slot = self
                    .pins
                    .get_mut(usize::from(n))
                    .ok_or(HalError::InvalidPin)?;
                slot.1 = level;
                Ok(())
            }
            GpioPin::WlLed => {
                self.wl0 = level;
                Ok(())
            }
        }
    }

    fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError> {
        match pin {
            GpioPin::User(n) => Ok(self.pins.get(usize::from(n)).ok_or(HalError::InvalidPin)?.1),
            GpioPin::WlLed => Ok(self.wl0),
        }
    }

    fn poll_edge(
        &mut self,
        pin: GpioPin,
        cx: &mut Context<'_>,
    ) -> Poll<Result<GpioEdge, HalError>> {
        match pin {
            GpioPin::User(n) => {
                let idx = usize::from(n);
                if self.pins.get(idx).is_none() {
                    return Poll::Ready(Err(HalError::InvalidPin));
                }
                if let Some(queue) = self.edges.get_mut(idx) {
                    if let Some(edge) = queue.pop_front() {
                        return Poll::Ready(Ok(edge));
                    }
                }
                if let Some(wslot) = self.edge_wakers.get_mut(idx) {
                    *wslot = Some(cx.waker().clone());
                }
                Poll::Pending
            }
            GpioPin::WlLed => Poll::Pending,
        }
    }
}

/// In-memory 8-channel PWM bank (`0..=7`).
pub struct SimPwm {
    channels: [(u32, u16, bool); NUM_PWM_CHANNELS],
}

impl SimPwm {
    /// Creates 8 disabled PWM channels at `1000` Hz, `0` duty.
    pub fn new() -> Self {
        Self {
            channels: [(1000, 0, false); NUM_PWM_CHANNELS],
        }
    }
}

impl Default for SimPwm {
    fn default() -> Self {
        Self::new()
    }
}

impl PwmBank for SimPwm {
    fn set_freq_hz(&mut self, channel: u8, freq_hz: u32) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        let freq = validate_pwm_freq(freq_hz)?;
        let slot = self
            .channels
            .get_mut(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?;
        slot.0 = freq;
        Ok(())
    }

    fn freq_hz(&self, channel: u8) -> Result<u32, HalError> {
        let ch = validate_pwm_channel(channel)?;
        Ok(self
            .channels
            .get(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?
            .0)
    }

    fn set_duty(&mut self, channel: u8, duty: u16) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        let duty = validate_pwm_duty(duty)?;
        let slot = self
            .channels
            .get_mut(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?;
        slot.1 = duty;
        Ok(())
    }

    fn duty(&self, channel: u8) -> Result<u16, HalError> {
        let ch = validate_pwm_channel(channel)?;
        Ok(self
            .channels
            .get(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?
            .1)
    }

    fn set_enabled(&mut self, channel: u8, enabled: bool) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        let slot = self
            .channels
            .get_mut(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?;
        slot.2 = enabled;
        Ok(())
    }

    fn is_enabled(&self, channel: u8) -> Result<bool, HalError> {
        let ch = validate_pwm_channel(channel)?;
        Ok(self
            .channels
            .get(usize::from(ch))
            .ok_or(HalError::InvalidChannel)?
            .2)
    }
}

/// Simulated RP2040 ADC readings and die temperature sensor.
pub struct SimAdc;

impl AdcBank for SimAdc {
    fn read_millivolts(&mut self, ch: AdcChannel) -> Result<u16, HalError> {
        match ch {
            AdcChannel::Ch0 => Ok(1650),
            AdcChannel::Ch1 => Ok(1200),
            AdcChannel::Ch2 => Ok(3300),
        }
    }

    fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
        Ok(250)
    }
}

/// 1 MiB NOR flash simulator (optionally file-backed) enforcing page-program and 4 KiB sector-erase rules.
pub struct SimFlash {
    bytes: Vec<u8>,
    backing: Option<PathBuf>,
}

impl SimFlash {
    /// Creates an erased (`0xFF`) in-memory 1 MiB flash region.
    pub fn new() -> Self {
        Self {
            bytes: vec![FLASH_ERASED_BYTE; SIM_FLASH_BYTES],
            backing: None,
        }
    }

    /// Loads a 1 MiB flash image from `path`, creating an erased image if absent.
    pub fn open_or_create(path: PathBuf) -> std::io::Result<Self> {
        let bytes = if path.exists() {
            let mut existing = fs::read(&path)?;
            if existing.len() != SIM_FLASH_BYTES {
                existing.resize(SIM_FLASH_BYTES, FLASH_ERASED_BYTE);
                fs::write(&path, &existing)?;
            }
            existing
        } else {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let fresh = vec![FLASH_ERASED_BYTE; SIM_FLASH_BYTES];
            fs::write(&path, &fresh)?;
            fresh
        };
        Ok(Self {
            bytes,
            backing: Some(path),
        })
    }

    fn flush_range(&self, offset: usize, len: usize) -> Result<(), HalError> {
        let Some(path) = &self.backing else {
            return Ok(());
        };
        let end = offset.saturating_add(len);
        let slice = self.bytes.get(offset..end).ok_or(HalError::OutOfBounds)?;
        let mut file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|_| HalError::IoError)?;
        file.seek(SeekFrom::Start(offset as u64))
            .map_err(|_| HalError::IoError)?;
        file.write_all(slice).map_err(|_| HalError::IoError)?;
        file.flush().map_err(|_| HalError::IoError)?;
        Ok(())
    }
}

impl Default for SimFlash {
    fn default() -> Self {
        Self::new()
    }
}

impl FlashDevice for SimFlash {
    fn total_size(&self) -> usize {
        self.bytes.len()
    }

    fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
        validate_flash_read(offset, buf.len(), self.bytes.len())?;
        let end = offset.saturating_add(buf.len());
        let src = self.bytes.get(offset..end).ok_or(HalError::OutOfBounds)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
        validate_flash_program(offset, data.len(), self.bytes.len())?;
        let end = offset.saturating_add(data.len());
        let dst = self
            .bytes
            .get_mut(offset..end)
            .ok_or(HalError::OutOfBounds)?;
        for (d, &s) in dst.iter_mut().zip(data.iter()) {
            *d &= s;
        }
        self.flush_range(offset, data.len())
    }

    fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
        validate_flash_erase(offset, self.bytes.len())?;
        let end = offset.saturating_add(FLASH_SECTOR_SIZE);
        let dst = self
            .bytes
            .get_mut(offset..end)
            .ok_or(HalError::OutOfBounds)?;
        dst.fill(FLASH_ERASED_BYTE);
        self.flush_range(offset, FLASH_SECTOR_SIZE)
    }
}

/// Host PRNG implementing [`EntropySource`].
pub struct SimEntropy {
    state: u64,
}

impl SimEntropy {
    /// Creates an entropy source seeded from current monotonic system time.
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(0))
            .unwrap_or(0);
        let seed = if nanos == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            nanos ^ 0xA076_1D64_78BD_642F
        };
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

impl Default for SimEntropy {
    fn default() -> Self {
        Self::new()
    }
}

impl EntropySource for SimEntropy {
    fn fill_bytes(&mut self, out: &mut [u8]) -> Result<(), HalError> {
        for chunk in out.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            for (dst, src) in chunk.iter_mut().zip(bytes.iter()) {
                *dst = *src;
            }
        }
        Ok(())
    }
}

/// Host system controller tracking reboot requests, watchdog feeds, and simulated resource stats.
pub struct SimSys {
    reboot_requested: Option<RebootMode>,
    watchdog_feeds: u64,
}

impl SimSys {
    /// Creates a running system state with no pending reboot request.
    pub fn new() -> Self {
        Self {
            reboot_requested: None,
            watchdog_feeds: 0,
        }
    }

    /// Returns the reboot mode written to `/dev/sys/reboot`, if any.
    pub fn reboot_requested(&self) -> Option<RebootMode> {
        self.reboot_requested
    }

    /// Returns the cumulative watchdog feed count.
    pub fn watchdog_feeds(&self) -> u64 {
        self.watchdog_feeds
    }
}

impl Default for SimSys {
    fn default() -> Self {
        Self::new()
    }
}

impl SysControl for SimSys {
    fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError> {
        self.reboot_requested = Some(mode);
        Ok(())
    }

    fn feed_watchdog(&mut self) {
        self.watchdog_feeds = self.watchdog_feeds.saturating_add(1);
    }

    fn mem_stats(&self) -> MemStats {
        MemStats {
            tasks_used: 1,
            tasks_cap: 32,
            pipes_used: 0,
            pipes_cap: 8,
            tmp_bytes_used: 0,
            tmp_bytes_cap: 16384,
            flash_sectors_used: 0,
            flash_sectors_cap: 256,
        }
    }
}

/// Simulated CYW43 Wi-Fi control plane.
pub struct SimNet {
    state: WifiState,
}

impl SimNet {
    /// Creates a disconnected Wi-Fi interface.
    pub fn new() -> Self {
        Self {
            state: WifiState::Down,
        }
    }
}

impl Default for SimNet {
    fn default() -> Self {
        Self::new()
    }
}

impl NetControl for SimNet {
    fn wifi_state(&self) -> WifiState {
        self.state
    }

    fn write_scan_report(&mut self, _out: &mut [u8]) -> Result<usize, HalError> {
        Ok(0)
    }

    fn wifi_ctl(&mut self, cmd: WifiCommand) -> Result<(), HalError> {
        match cmd {
            WifiCommand::Connect => {
                self.state = WifiState::Up {
                    ip: [192, 168, 4, 2],
                    rssi_dbm: -45,
                };
            }
            WifiCommand::Disconnect => {
                self.state = WifiState::Down;
            }
            WifiCommand::Ap => {
                self.state = WifiState::Ap {
                    ip: [192, 168, 4, 1],
                };
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SimRxEvent {
    Byte(u8),
    DumpState,
    SimCmd(String),
    Eof,
}

/// Non-blocking host stdin/stdout console mapped to `/dev/console/usb0`.
pub struct SimConsole {
    rx: Receiver<SimRxEvent>,
    buffered: VecDeque<u8>,
    sim_cmds: VecDeque<String>,
    dump_requested: bool,
    eof_seen: bool,
}

impl SimConsole {
    /// Spawns a background reader thread on `std::io::stdin()` forwarding bytes, `Ctrl-]`, and `Ctrl-^` sim commands.
    pub fn spawn_stdio() -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("pico-sim-stdin".to_owned())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0u8; 64];
                let mut in_cmd = false;
                let mut cmd_buf: Vec<u8> = Vec::new();
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            if in_cmd && !cmd_buf.is_empty() {
                                let line = String::from_utf8_lossy(&cmd_buf).trim().to_owned();
                                if !line.is_empty() {
                                    let _ = tx.send(SimRxEvent::SimCmd(line));
                                }
                            }
                            let _ = tx.send(SimRxEvent::Eof);
                            break;
                        }
                        Ok(n) => {
                            for &b in buf.iter().take(n) {
                                if in_cmd {
                                    if b == b'\n' || b == b'\r' {
                                        let line =
                                            String::from_utf8_lossy(&cmd_buf).trim().to_owned();
                                        cmd_buf.clear();
                                        in_cmd = false;
                                        if !line.is_empty()
                                            && tx.send(SimRxEvent::SimCmd(line)).is_err()
                                        {
                                            return;
                                        }
                                    } else if cmd_buf.len() < 128 {
                                        cmd_buf.push(b);
                                    }
                                    continue;
                                }
                                if b == CTRL_RS_SIM_CMD_BYTE {
                                    in_cmd = true;
                                    cmd_buf.clear();
                                    continue;
                                }
                                let ev = if b == CTRL_RS_DUMP_BYTE {
                                    SimRxEvent::DumpState
                                } else {
                                    SimRxEvent::Byte(b)
                                };
                                if tx.send(ev).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            });
        Self {
            rx,
            buffered: VecDeque::new(),
            sim_cmds: VecDeque::new(),
            dump_requested: false,
            eof_seen: false,
        }
    }

    /// Creates a decoupled test console fed explicitly by `Receiver<SimRxEvent>` (no stdio thread).
    #[cfg(test)]
    fn from_receiver(rx: Receiver<SimRxEvent>) -> Self {
        Self {
            rx,
            buffered: VecDeque::new(),
            sim_cmds: VecDeque::new(),
            dump_requested: false,
            eof_seen: false,
        }
    }

    fn drain_channel(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(SimRxEvent::Byte(b)) => self.buffered.push_back(b),
                Ok(SimRxEvent::DumpState) => self.dump_requested = true,
                Ok(SimRxEvent::SimCmd(cmd)) => self.sim_cmds.push_back(cmd),
                Ok(SimRxEvent::Eof) => {
                    self.eof_seen = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.eof_seen = true;
                    break;
                }
            }
        }
    }

    /// Returns true once if `Ctrl-]` (`0x1D`) was pressed since the last check.
    pub fn take_dump_requested(&mut self) -> bool {
        self.drain_channel();
        let hit = self.dump_requested;
        self.dump_requested = false;
        hit
    }

    /// Drains any pending `Ctrl-^` (`0x1E`) interactive simulator control commands.
    pub fn take_sim_cmds(&mut self) -> Vec<String> {
        self.drain_channel();
        self.sim_cmds.drain(..).collect()
    }

    /// Returns true once stdin reached EOF and all buffered incoming bytes have been delivered.
    pub fn is_stdin_done(&mut self) -> bool {
        self.drain_channel();
        self.eof_seen && self.buffered.is_empty()
    }
}

impl ConsoleIo for SimConsole {
    fn poll_read(
        &mut self,
        buf: &mut [u8],
        _cx: &mut Context<'_>,
    ) -> Poll<Result<usize, HalError>> {
        self.drain_channel();
        let mut count = 0usize;
        for dst in buf.iter_mut() {
            let Some(b) = self.buffered.pop_front() else {
                break;
            };
            *dst = b;
            count += 1;
        }
        if count == 0 {
            Poll::Pending
        } else {
            Poll::Ready(Ok(count))
        }
    }

    fn poll_write(&mut self, data: &[u8], _cx: &mut Context<'_>) -> Poll<Result<usize, HalError>> {
        let mut stdout = std::io::stdout().lock();
        match stdout.write(data) {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(_) => Poll::Ready(Err(HalError::IoError)),
        }
    }

    fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
        let mut stdout = std::io::stdout().lock();
        match stdout.flush() {
            Ok(()) => Poll::Ready(Ok(())),
            Err(_) => Poll::Ready(Err(HalError::IoError)),
        }
    }
}

/// Complete host simulator hardware bundle implementing [`HalBundle`].
pub struct SimHal {
    clock: SimClock,
    gpio: SimGpio,
    pwm: SimPwm,
    adc: SimAdc,
    flash: SimFlash,
    console: SimConsole,
    entropy: SimEntropy,
    sys: SimSys,
    net: SimNet,
}

impl SimHal {
    /// Creates a new interactive host simulator hardware bundle with fresh in-RAM flash.
    pub fn new() -> Self {
        Self::with_flash(SimFlash::new())
    }

    /// Creates a host simulator hardware bundle backed by the provided [`SimFlash`].
    pub fn with_flash(flash: SimFlash) -> Self {
        Self {
            clock: SimClock::new(),
            gpio: SimGpio::new(),
            pwm: SimPwm::new(),
            adc: SimAdc,
            flash,
            console: SimConsole::spawn_stdio(),
            entropy: SimEntropy::new(),
            sys: SimSys::new(),
            net: SimNet::new(),
        }
    }

    /// Returns a mutable reference to the host console for checking `Ctrl-]` dumps and EOF.
    pub fn console_mut(&mut self) -> &mut SimConsole {
        &mut self.console
    }

    /// Formats a human-readable snapshot of simulated hardware state (triggered by `Ctrl-]` or `--dump-state`).
    pub fn format_state_dump(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "--- pico-sim hardware state ---");
        let _ = writeln!(
            out,
            "uptime_us={} watchdog_feeds={} wl0={}",
            self.clock.now_us(),
            self.sys.watchdog_feeds(),
            self.gpio.wl0.as_str()
        );
        let mut gpio_listed = false;
        for (idx, &(mode, level)) in self.gpio.pins.iter().enumerate() {
            if mode == GpioMode::Output || level == GpioLevel::High {
                let _ = writeln!(
                    out,
                    "gpio{}: mode={} val={}",
                    idx,
                    mode.as_str(),
                    level.as_str()
                );
                gpio_listed = true;
            }
        }
        if !gpio_listed {
            let _ = writeln!(out, "gpios: all default (in=0)");
        }
        let mut pwm_listed = false;
        for (idx, &(freq, duty, enabled)) in self.pwm.channels.iter().enumerate() {
            if enabled || duty != 0 || freq != 1000 {
                let _ = writeln!(
                    out,
                    "pwm{}: freq={} duty={} en={}",
                    idx,
                    freq,
                    duty,
                    if enabled { 1 } else { 0 }
                );
                pwm_listed = true;
            }
        }
        if !pwm_listed {
            let _ = writeln!(out, "pwm: all default (1000Hz duty=0 en=0)");
        }
        let wifi_label = match self.net.state {
            WifiState::Down => "down".to_owned(),
            WifiState::Ap { ip: [a, b, c, d] } => {
                format!("ap {a}.{b}.{c}.{d}")
            }
            WifiState::Up {
                ip: [a, b, c, d],
                rssi_dbm,
            } => {
                format!("up {a}.{b}.{c}.{d} rssi={rssi_dbm}")
            }
        };
        let _ = writeln!(out, "wifi={}", wifi_label);
        out
    }
}

impl Default for SimHal {
    fn default() -> Self {
        Self::new()
    }
}

impl HalBundle for SimHal {
    type Clock = SimClock;
    type Gpio = SimGpio;
    type Pwm = SimPwm;
    type Adc = SimAdc;
    type Flash = SimFlash;
    type Console = SimConsole;
    type Entropy = SimEntropy;
    type Sys = SimSys;
    type Net = SimNet;

    fn clock(&self) -> &Self::Clock {
        &self.clock
    }

    fn clock_mut(&mut self) -> &mut Self::Clock {
        &mut self.clock
    }

    fn gpio(&self) -> &Self::Gpio {
        &self.gpio
    }

    fn gpio_mut(&mut self) -> &mut Self::Gpio {
        &mut self.gpio
    }

    fn pwm(&self) -> &Self::Pwm {
        &self.pwm
    }

    fn pwm_mut(&mut self) -> &mut Self::Pwm {
        &mut self.pwm
    }

    fn adc_mut(&mut self) -> &mut Self::Adc {
        &mut self.adc
    }

    fn flash(&self) -> &Self::Flash {
        &self.flash
    }

    fn flash_mut(&mut self) -> &mut Self::Flash {
        &mut self.flash
    }

    fn console_mut(&mut self) -> &mut Self::Console {
        &mut self.console
    }

    fn entropy_mut(&mut self) -> &mut Self::Entropy {
        &mut self.entropy
    }

    fn sys(&self) -> &Self::Sys {
        &self.sys
    }

    fn sys_mut(&mut self) -> &mut Self::Sys {
        &mut self.sys
    }

    fn net(&self) -> &Self::Net {
        &self.net
    }

    fn net_mut(&mut self) -> &mut Self::Net {
        &mut self.net
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use core::task::Waker;

    use super::*;

    #[test]
    fn sim_hal_devices_behave_consistently() {
        let mut clock = SimClock::default();
        assert!(clock.wall_epoch_secs().is_some());
        clock.set_wall_epoch_secs(1_700_000_000);
        assert!(clock.wall_epoch_secs().unwrap() >= 1_700_000_000);

        let mut gpio = SimGpio::default();
        assert_eq!(
            gpio.set_mode(GpioPin::User(29), GpioMode::Output),
            Err(HalError::InvalidPin)
        );
        assert_eq!(
            gpio.set_mode(GpioPin::WlLed, GpioMode::Input),
            Err(HalError::NotSupported)
        );
        gpio.set_mode(GpioPin::User(22), GpioMode::Output).unwrap();
        gpio.write(GpioPin::User(22), GpioLevel::High).unwrap();
        gpio.write(GpioPin::WlLed, GpioLevel::High).unwrap();
        assert_eq!(gpio.read(GpioPin::User(22)), Ok(GpioLevel::High));
        assert_eq!(gpio.read(GpioPin::WlLed), Ok(GpioLevel::High));

        let mut pwm = SimPwm::default();
        pwm.set_freq_hz(0, 2000).unwrap();
        pwm.set_duty(0, 5000).unwrap();
        pwm.set_enabled(0, true).unwrap();
        assert_eq!(pwm.freq_hz(0), Ok(2000));
        assert_eq!(pwm.duty(0), Ok(5000));
        assert_eq!(pwm.is_enabled(0), Ok(true));

        let mut adc = SimAdc;
        assert_eq!(adc.read_millivolts(AdcChannel::Ch0), Ok(1650));
        assert_eq!(adc.read_die_temp_deci_c(), Ok(250));

        let mut flash = SimFlash::default();
        assert_eq!(flash.total_size(), SIM_FLASH_BYTES);
        let page = [0x5Au8; pico_hal_traits::FLASH_PAGE_SIZE];
        flash.program_page(0, &page).unwrap();
        let mut out = [0u8; 4];
        flash.read(0, &mut out).unwrap();
        assert_eq!(out, [0x5A; 4]);
        flash.erase_sector(0).unwrap();
        flash.read(0, &mut out).unwrap();
        assert_eq!(out, [0xFF; 4]);

        let mut ent = SimEntropy::default();
        let mut r = [0u8; 16];
        ent.fill_bytes(&mut r).unwrap();
        assert_ne!(r, [0u8; 16]);

        let (tx, rx) = mpsc::channel();
        tx.send(SimRxEvent::Byte(b'a')).unwrap();
        tx.send(SimRxEvent::DumpState).unwrap();
        tx.send(SimRxEvent::Eof).unwrap();
        let mut con = SimConsole::from_receiver(rx);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut buf = [0u8; 8];
        assert!(matches!(
            con.poll_read(&mut buf, &mut cx),
            Poll::Ready(Ok(1))
        ));
        assert_eq!(buf.first().copied(), Some(b'a'));
        assert!(con.take_dump_requested());
        assert!(!con.take_dump_requested());
        assert!(con.is_stdin_done());
        assert!(con.take_sim_cmds().is_empty());

        // Inject virtual GPIO edge + wake waiter + verify file-backed flash persists across reopen
        let (waker, woken) = {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            struct FlagWake(Arc<AtomicBool>);
            impl std::task::Wake for FlagWake {
                fn wake(self: Arc<Self>) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let flag = Arc::new(AtomicBool::new(false));
            (Waker::from(Arc::new(FlagWake(flag.clone()))), flag)
        };
        let mut edge_cx = Context::from_waker(&waker);
        assert!(matches!(
            gpio.poll_edge(GpioPin::User(15), &mut edge_cx),
            Poll::Pending
        ));
        gpio.inject_edge(15, GpioEdge::Rising).unwrap();
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            gpio.poll_edge(GpioPin::User(15), &mut edge_cx),
            Poll::Ready(Ok(GpioEdge::Rising))
        ));
        assert_eq!(gpio.read(GpioPin::User(15)), Ok(GpioLevel::High));
        assert_eq!(
            gpio.inject_edge(29, GpioEdge::Falling),
            Err(HalError::InvalidPin)
        );

        let flash_path =
            std::env::temp_dir().join(format!("pico_sim_hal_test_{}.bin", std::process::id()));
        let _ = fs::remove_file(&flash_path);
        {
            let mut f1 = SimFlash::open_or_create(flash_path.clone()).unwrap();
            f1.program_page(0, &page).unwrap();
        }
        {
            let mut f2 = SimFlash::open_or_create(flash_path.clone()).unwrap();
            let mut rb = [0u8; 4];
            f2.read(0, &mut rb).unwrap();
            assert_eq!(rb, [0x5A; 4]);
            f2.erase_sector(0).unwrap();
        }
        {
            let f3 = SimFlash::open_or_create(flash_path.clone()).unwrap();
            let mut rb = [0u8; 4];
            f3.read(0, &mut rb).unwrap();
            assert_eq!(rb, [0xFF; 4]);
        }
        let _ = fs::remove_file(&flash_path);
    }
}
