use core::task::{Context, Poll};

use embassy_rp::gpio::Output;
use embassy_rp::watchdog::Watchdog;
use embassy_time::Duration;
use pico_hal_traits::{
    AdcBank, AdcChannel, Clock, EntropySource, FlashDevice, GpioBank, GpioEdge, GpioLevel,
    GpioMode, GpioPin, HalBundle, HalError, MemStats, NetControl, PwmBank, RebootMode, SysControl,
    WifiCommand, WifiState,
};

use crate::usb_console::UsbConsoleIo;

const WATCHDOG_TIMEOUT_MS: u64 = 2_000;

/// Hardware monotonic clock reading the RP2040 64-bit microsecond `TIMER`.
pub struct RpClock {
    wall_offset_secs: Option<i64>,
}

impl RpClock {
    pub const fn new() -> Self {
        Self {
            wall_offset_secs: None,
        }
    }
}

impl Clock for RpClock {
    fn now_us(&self) -> u64 {
        let timer = rp_pac::TIMER;
        loop {
            let hi = timer.timerawh().read();
            let lo = timer.timerawl().read();
            let hi2 = timer.timerawh().read();
            if hi == hi2 {
                return (u64::from(hi) << 32) | u64::from(lo);
            }
        }
    }

    fn wall_epoch_secs(&self) -> Option<u64> {
        let offset = self.wall_offset_secs?;
        let up = (self.now_us() / 1_000_000) as i64;
        u64::try_from(up.saturating_add(offset)).ok()
    }

    fn set_wall_epoch_secs(&mut self, epoch_secs: u64) {
        let up = (self.now_us() / 1_000_000) as i64;
        let epoch = i64::try_from(epoch_secs).unwrap_or(i64::MAX);
        self.wall_offset_secs = Some(epoch.saturating_sub(up));
    }
}

/// RP2040 GPIO driver (GPIO 22 active in `P3-02`; full bank & IRQs added in `P3-03`).
pub struct RpGpio {
    pin22: Output<'static>,
    p22_mode: GpioMode,
    p22_level: GpioLevel,
}

impl RpGpio {
    pub fn new(pin22: Output<'static>) -> Self {
        Self {
            pin22,
            p22_mode: GpioMode::Output,
            p22_level: GpioLevel::Low,
        }
    }
}

impl GpioBank for RpGpio {
    fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError> {
        if pin != GpioPin::User(22) {
            return Err(HalError::NotSupported);
        }
        if mode != GpioMode::Output {
            return Err(HalError::NotSupported);
        }
        self.p22_mode = mode;
        Ok(())
    }

    fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError> {
        if pin == GpioPin::User(22) {
            Ok(self.p22_mode)
        } else {
            Err(HalError::NotSupported)
        }
    }

    fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
        if pin != GpioPin::User(22) {
            return Err(HalError::NotSupported);
        }
        match level {
            GpioLevel::Low => self.pin22.set_low(),
            GpioLevel::High => self.pin22.set_high(),
        }
        self.p22_level = level;
        Ok(())
    }

    fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError> {
        if pin == GpioPin::User(22) {
            Ok(self.p22_level)
        } else {
            Err(HalError::NotSupported)
        }
    }

    fn poll_edge(
        &mut self,
        _pin: GpioPin,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<GpioEdge, HalError>> {
        Poll::Pending
    }
}

/// PWM stub (implemented on RP2040 slices in `P3-03`).
pub struct RpPwmStub;

impl PwmBank for RpPwmStub {
    fn set_freq_hz(&mut self, _channel: u8, _freq_hz: u32) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
    fn freq_hz(&self, _channel: u8) -> Result<u32, HalError> {
        Err(HalError::NotSupported)
    }
    fn set_duty(&mut self, _channel: u8, _duty_0_to_10000: u16) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
    fn duty(&self, _channel: u8) -> Result<u16, HalError> {
        Err(HalError::NotSupported)
    }
    fn set_enabled(&mut self, _channel: u8, _enabled: bool) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
    fn is_enabled(&self, _channel: u8) -> Result<bool, HalError> {
        Err(HalError::NotSupported)
    }
}

/// ADC stub (implemented on RP2040 ADC + temp sensor in `P3-03`).
pub struct RpAdcStub;

impl AdcBank for RpAdcStub {
    fn read_millivolts(&mut self, _channel: AdcChannel) -> Result<u16, HalError> {
        Err(HalError::NotSupported)
    }
    fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
        Err(HalError::NotSupported)
    }
}

/// Flash placeholder before Core 1 QSPI safety protocol (`P3-05`) is mounted.
pub struct RpFlashStub;

impl FlashDevice for RpFlashStub {
    fn total_size(&self) -> usize {
        0
    }
    fn read(&self, _offset: usize, _buf: &mut [u8]) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
    fn program_page(&mut self, _offset: usize, _data: &[u8]) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
    fn erase_sector(&mut self, _offset: usize) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
}

/// Timing-jitter entropy stub (ROSC whitened in `P3-03`).
pub struct RpEntropyStub {
    state: u32,
}

impl RpEntropyStub {
    pub const fn new() -> Self {
        Self { state: 0xA5A5_5A5A }
    }
}

impl EntropySource for RpEntropyStub {
    fn fill_bytes(&mut self, out: &mut [u8]) -> Result<(), HalError> {
        let timer = rp_pac::TIMER;
        for b in out.iter_mut() {
            self.state = self
                .state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223)
                ^ timer.timerawl().read();
            *b = (self.state >> 24) as u8;
        }
        Ok(())
    }
}

/// RP2040 watchdog controller implementing [`SysControl`].
pub struct RpSys {
    wd: Watchdog,
}

impl RpSys {
    pub fn start(mut wd: Watchdog) -> Self {
        wd.start(Duration::from_millis(WATCHDOG_TIMEOUT_MS));
        Self { wd }
    }
}

impl SysControl for RpSys {
    fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError> {
        match mode {
            RebootMode::Now | RebootMode::FactoryReset => {
                self.wd.trigger_reset();
                Ok(())
            }
            RebootMode::Bootsel => {
                embassy_rp::rom_data::reset_to_usb_boot(0, 0);
                Ok(())
            }
        }
    }

    fn feed_watchdog(&mut self) {
        self.wd.feed(Duration::from_millis(WATCHDOG_TIMEOUT_MS));
    }

    fn mem_stats(&self) -> MemStats {
        MemStats {
            tasks_used: 5,
            tasks_cap: 32,
            pipes_used: 0,
            pipes_cap: 8,
            tmp_bytes_used: 0,
            tmp_bytes_cap: 16_384,
            flash_sectors_used: 0,
            flash_sectors_cap: 0,
        }
    }
}

/// Network stub before CYW43439 Core 1 integration (`P4-08`).
pub struct RpNetStub;

impl NetControl for RpNetStub {
    fn wifi_state(&self) -> WifiState {
        WifiState::Down
    }
    fn write_scan_report(&mut self, _out: &mut [u8]) -> Result<usize, HalError> {
        Ok(0)
    }
    fn wifi_ctl(&mut self, _cmd: WifiCommand) -> Result<(), HalError> {
        Err(HalError::NotSupported)
    }
}

/// Complete RP2040 hardware bundle wiring USB-CDC ACM, TIMER, Watchdog, and GPIO 22 into `PicoKernel`.
pub struct PicoWHal {
    clock: RpClock,
    gpio: RpGpio,
    pwm: RpPwmStub,
    adc: RpAdcStub,
    flash: RpFlashStub,
    console: UsbConsoleIo,
    entropy: RpEntropyStub,
    sys: RpSys,
    net: RpNetStub,
}

impl PicoWHal {
    pub fn new(pin22: Output<'static>, wd: Watchdog) -> Self {
        let mut pin = pin22;
        pin.set_low();
        Self {
            clock: RpClock::new(),
            gpio: RpGpio::new(pin),
            pwm: RpPwmStub,
            adc: RpAdcStub,
            flash: RpFlashStub,
            console: UsbConsoleIo::new(),
            entropy: RpEntropyStub::new(),
            sys: RpSys::start(wd),
            net: RpNetStub,
        }
    }
}

impl HalBundle for PicoWHal {
    type Clock = RpClock;
    type Gpio = RpGpio;
    type Pwm = RpPwmStub;
    type Adc = RpAdcStub;
    type Flash = RpFlashStub;
    type Console = UsbConsoleIo;
    type Entropy = RpEntropyStub;
    type Sys = RpSys;
    type Net = RpNetStub;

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
