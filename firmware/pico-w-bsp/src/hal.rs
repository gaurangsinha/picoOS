use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll};

use cortex_m::asm;
use embassy_rp::gpio::{Flex, Pull};
use embassy_rp::watchdog::Watchdog;
use embassy_time::Duration;
use pico_hal_traits::{
    validate_pwm_channel, validate_pwm_duty, validate_pwm_freq, AdcBank, AdcChannel, Clock,
    EntropySource, FlashDevice, GpioBank, GpioEdge, GpioLevel, GpioMode, GpioPin, HalBundle,
    HalError, MemStats, NetControl, PwmBank, RebootMode, SysControl, WifiCommand, WifiState,
};

use crate::usb_console::UsbConsoleIo;

const WATCHDOG_TIMEOUT_MS: u64 = 2_000;
const NUM_USER_GPIOS: usize = 29;
const NUM_PWM_CHANNELS: usize = 8;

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

/// Full RP2040 user GPIO bank (`0..=22`, `26..=28`) with interrupt-driven edge detection.
pub struct RpGpio {
    pins: [Option<Flex<'static>>; NUM_USER_GPIOS],
    modes: [GpioMode; NUM_USER_GPIOS],
    edge_armed: [bool; NUM_USER_GPIOS],
}

impl RpGpio {
    /// Wraps all non-CYW43 RP2040 user GPIO pins (`0..=22`, `26..=28`) initialized as floating inputs.
    pub fn new(mut pins: [Option<Flex<'static>>; NUM_USER_GPIOS]) -> Self {
        for slot in &mut pins {
            if let Some(pin) = slot.as_mut() {
                pin.set_pull(Pull::None);
                pin.set_as_input();
            }
        }
        Self {
            pins,
            modes: [GpioMode::Input; NUM_USER_GPIOS],
            edge_armed: [false; NUM_USER_GPIOS],
        }
    }

    fn user_index(pin: GpioPin) -> Result<usize, HalError> {
        match pin {
            GpioPin::User(n) => Ok(usize::from(n)),
            GpioPin::WlLed => Err(HalError::NotSupported),
        }
    }
}

impl GpioBank for RpGpio {
    fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError> {
        let idx = Self::user_index(pin)?;
        let flex = self
            .pins
            .get_mut(idx)
            .and_then(|s| s.as_mut())
            .ok_or(HalError::InvalidPin)?;

        match mode {
            GpioMode::Input | GpioMode::InputPullUp | GpioMode::InputPullDown | GpioMode::Pwm => {
                flex.set_as_input();
            }
            GpioMode::Output => {}
        }

        match mode {
            GpioMode::Pwm => {
                flex.set_pull(Pull::None);
                rp_pac::PADS_BANK0.gpio(idx).modify(|w| {
                    w.set_ie(true);
                    w.set_od(false);
                });
                rp_pac::IO_BANK0.gpio(idx).ctrl().write(|w| {
                    w.set_funcsel(4);
                });
                if let Some(armed) = self.edge_armed.get_mut(idx) {
                    *armed = false;
                }
            }
            GpioMode::Output => {
                rp_pac::IO_BANK0.gpio(idx).ctrl().write(|w| {
                    w.set_funcsel(5);
                });
                rp_pac::PADS_BANK0.gpio(idx).modify(|w| {
                    w.set_ie(true);
                    w.set_od(false);
                });
                flex.set_pull(Pull::None);
                flex.set_as_output();
            }
            GpioMode::Input | GpioMode::InputPullUp | GpioMode::InputPullDown => {
                rp_pac::IO_BANK0.gpio(idx).ctrl().write(|w| {
                    w.set_funcsel(5);
                });
                rp_pac::PADS_BANK0.gpio(idx).modify(|w| {
                    w.set_ie(true);
                    w.set_od(false);
                });
                let pull = match mode {
                    GpioMode::InputPullUp => Pull::Up,
                    GpioMode::InputPullDown => Pull::Down,
                    _ => Pull::None,
                };
                flex.set_pull(pull);
            }
        }

        if let Some(slot) = self.modes.get_mut(idx) {
            *slot = mode;
        }
        Ok(())
    }

    fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError> {
        let idx = Self::user_index(pin)?;
        if self.pins.get(idx).and_then(|s| s.as_ref()).is_none() {
            return Err(HalError::InvalidPin);
        }
        self.modes.get(idx).copied().ok_or(HalError::InvalidPin)
    }

    fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
        let idx = Self::user_index(pin)?;
        let flex = self
            .pins
            .get_mut(idx)
            .and_then(|s| s.as_mut())
            .ok_or(HalError::InvalidPin)?;
        match level {
            GpioLevel::Low => flex.set_low(),
            GpioLevel::High => flex.set_high(),
        }
        Ok(())
    }

    fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError> {
        let idx = Self::user_index(pin)?;
        let flex = self
            .pins
            .get(idx)
            .and_then(|s| s.as_ref())
            .ok_or(HalError::InvalidPin)?;
        if flex.is_high() {
            Ok(GpioLevel::High)
        } else {
            Ok(GpioLevel::Low)
        }
    }

    fn poll_edge(
        &mut self,
        pin: GpioPin,
        cx: &mut Context<'_>,
    ) -> Poll<Result<GpioEdge, HalError>> {
        let idx = match Self::user_index(pin) {
            Ok(i) => i,
            Err(e) => return Poll::Ready(Err(e)),
        };
        let Some(flex) = self.pins.get_mut(idx).and_then(|s| s.as_mut()) else {
            return Poll::Ready(Err(HalError::InvalidPin));
        };

        let reg = idx / 8;
        let group = idx % 8;
        let armed = self.edge_armed.get(idx).copied().unwrap_or(false);

        if armed {
            let intr = rp_pac::IO_BANK0.intr(reg).read();
            let high = intr.edge_high(group);
            let low = intr.edge_low(group);
            if high || low {
                let edge = if high && !low {
                    GpioEdge::Rising
                } else if low && !high {
                    GpioEdge::Falling
                } else if flex.is_high() {
                    GpioEdge::Rising
                } else {
                    GpioEdge::Falling
                };
                rp_pac::IO_BANK0.intr(reg).write(|w| {
                    w.set_edge_high(group, true);
                    w.set_edge_low(group, true);
                });
                critical_section::with(|_| {
                    rp_pac::IO_BANK0.int_proc(0).inte(reg).modify(|w| {
                        w.set_edge_high(group, false);
                        w.set_edge_low(group, false);
                    });
                });
                if let Some(slot) = self.edge_armed.get_mut(idx) {
                    *slot = false;
                }
                return Poll::Ready(Ok(edge));
            }

            let inte = rp_pac::IO_BANK0.int_proc(0).inte(reg).read();
            if inte.edge_high(group) || inte.edge_low(group) {
                return Poll::Pending;
            }
        }

        let ready = {
            let mut fut = pin!(flex.wait_for_any_edge());
            fut.as_mut().poll(cx).is_ready()
        };
        if ready {
            rp_pac::IO_BANK0.intr(reg).write(|w| {
                w.set_edge_high(group, true);
                w.set_edge_low(group, true);
            });
            if let Some(slot) = self.edge_armed.get_mut(idx) {
                *slot = false;
            }
            let edge = if flex.is_high() {
                GpioEdge::Rising
            } else {
                GpioEdge::Falling
            };
            Poll::Ready(Ok(edge))
        } else {
            if let Some(slot) = self.edge_armed.get_mut(idx) {
                *slot = true;
            }
            Poll::Pending
        }
    }
}

/// Hardware RP2040 PWM driver managing slices `0..=7`.
pub struct RpPwm {
    freq_hz: [u32; NUM_PWM_CHANNELS],
    duty: [u16; NUM_PWM_CHANNELS],
    enabled: [bool; NUM_PWM_CHANNELS],
}

impl RpPwm {
    /// Un-resets the RP2040 PWM block and initializes all 8 slices to 1 kHz, 0% duty, disabled.
    pub fn new() -> Self {
        rp_pac::RESETS.reset().modify(|w| w.set_pwm(false));
        while !rp_pac::RESETS.reset_done().read().pwm() {}
        let mut pwm = Self {
            freq_hz: [1_000; NUM_PWM_CHANNELS],
            duty: [0; NUM_PWM_CHANNELS],
            enabled: [false; NUM_PWM_CHANNELS],
        };
        for ch in 0..NUM_PWM_CHANNELS {
            pwm.apply_slice(ch as u8);
        }
        pwm
    }

    fn apply_slice(&mut self, channel: u8) {
        let idx = usize::from(channel);
        let freq = self.freq_hz.get(idx).copied().unwrap_or(1_000).max(1);
        let duty = self.duty.get(idx).copied().unwrap_or(0);
        let enabled = self.enabled.get(idx).copied().unwrap_or(false);

        let clk_sys = u64::from(embassy_rp::clocks::clk_sys_freq()).max(1);
        let period_ticks = (clk_sys / u64::from(freq)).max(2);
        let div16 = period_ticks
            .saturating_mul(16)
            .div_ceil(65_535)
            .clamp(16, 4095);
        let top = (period_ticks.saturating_mul(16) / div16)
            .saturating_sub(1)
            .clamp(1, 65_534) as u16;

        let cc = if duty >= 10_000 {
            top.saturating_add(1)
        } else {
            ((u32::from(top) + 1) * u32::from(duty) / 10_000) as u16
        };

        let slice = rp_pac::PWM.ch(idx);
        slice.div().write(|w| {
            w.set_int((div16 >> 4) as u8);
            w.set_frac((div16 & 0x0F) as u8);
        });
        slice.top().write(|w| w.set_top(top));
        slice.cc().write(|w| {
            w.set_a(cc);
            w.set_b(cc);
        });
        slice.csr().write(|w| {
            w.set_ph_correct(false);
            w.set_en(enabled);
        });
    }
}

impl PwmBank for RpPwm {
    fn set_freq_hz(&mut self, channel: u8, freq_hz: u32) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        let freq = validate_pwm_freq(freq_hz)?;
        if let Some(slot) = self.freq_hz.get_mut(usize::from(ch)) {
            *slot = freq;
        }
        self.apply_slice(ch);
        Ok(())
    }

    fn freq_hz(&self, channel: u8) -> Result<u32, HalError> {
        let ch = validate_pwm_channel(channel)?;
        self.freq_hz
            .get(usize::from(ch))
            .copied()
            .ok_or(HalError::InvalidChannel)
    }

    fn set_duty(&mut self, channel: u8, duty_0_to_10000: u16) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        let duty = validate_pwm_duty(duty_0_to_10000)?;
        if let Some(slot) = self.duty.get_mut(usize::from(ch)) {
            *slot = duty;
        }
        self.apply_slice(ch);
        Ok(())
    }

    fn duty(&self, channel: u8) -> Result<u16, HalError> {
        let ch = validate_pwm_channel(channel)?;
        self.duty
            .get(usize::from(ch))
            .copied()
            .ok_or(HalError::InvalidChannel)
    }

    fn set_enabled(&mut self, channel: u8, enabled: bool) -> Result<(), HalError> {
        let ch = validate_pwm_channel(channel)?;
        if let Some(slot) = self.enabled.get_mut(usize::from(ch)) {
            *slot = enabled;
        }
        self.apply_slice(ch);
        Ok(())
    }

    fn is_enabled(&self, channel: u8) -> Result<bool, HalError> {
        let ch = validate_pwm_channel(channel)?;
        self.enabled
            .get(usize::from(ch))
            .copied()
            .ok_or(HalError::InvalidChannel)
    }
}

/// Hardware RP2040 12-bit SAR ADC and internal temperature sensor driver.
pub struct RpAdc;

impl RpAdc {
    /// Resets and enables the RP2040 ADC peripheral alongside its internal temperature bias diode.
    pub fn new() -> Self {
        rp_pac::RESETS.reset().modify(|w| w.set_adc(true));
        rp_pac::RESETS.reset().modify(|w| w.set_adc(false));
        while !rp_pac::RESETS.reset_done().read().adc() {}

        let adc = rp_pac::ADC;
        adc.cs().write(|w| {
            w.set_en(true);
            w.set_ts_en(true);
        });
        while !adc.cs().read().ready() {}
        Self
    }

    fn sample_avg4(&mut self, ainsel: u8) -> Result<u16, HalError> {
        let adc = rp_pac::ADC;
        let mut sum = 0u32;
        for _ in 0..4 {
            adc.cs().write(|w| {
                w.set_en(true);
                w.set_ts_en(true);
                w.set_ainsel(ainsel);
                w.set_err(true);
                w.set_err_sticky(true);
                w.set_start_once(true);
            });
            loop {
                let cs = adc.cs().read();
                if cs.ready() {
                    if cs.err() {
                        return Err(HalError::IoError);
                    }
                    break;
                }
            }
            sum = sum.saturating_add(u32::from(adc.result().read().result()));
        }
        Ok((sum / 4) as u16)
    }
}

impl AdcBank for RpAdc {
    fn read_millivolts(&mut self, channel: AdcChannel) -> Result<u16, HalError> {
        let ainsel = match channel {
            AdcChannel::Ch0 => 0u8,
            AdcChannel::Ch1 => 1u8,
            AdcChannel::Ch2 => 2u8,
        };
        let pin = 26usize + usize::from(ainsel);
        rp_pac::PADS_BANK0.gpio(pin).modify(|w| {
            w.set_ie(false);
            w.set_od(true);
            w.set_pue(false);
            w.set_pde(false);
        });
        let raw = self.sample_avg4(ainsel)?;
        Ok(((u32::from(raw) * 3_300 + 2_048) / 4_095) as u16)
    }

    fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
        let raw = self.sample_avg4(4)?;
        let v_uv = (i64::from(raw) * 3_300_000) / 4_096;
        let deci_c = 270 - ((v_uv - 706_000) * 10) / 1_721;
        Ok(deci_c.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16)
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

/// RP2040 ROSC random-bit entropy collector whitened with timer LSBs.
pub struct RpEntropy {
    state: u32,
}

impl RpEntropy {
    pub const fn new() -> Self {
        Self { state: 0xA5A5_5A5A }
    }
}

impl EntropySource for RpEntropy {
    fn fill_bytes(&mut self, out: &mut [u8]) -> Result<(), HalError> {
        let rosc = rp_pac::ROSC;
        let timer = rp_pac::TIMER;
        for byte in out.iter_mut() {
            let mut mixed = 0u32;
            for _ in 0..8 {
                let bit = u32::from(rosc.randombit().read().randombit());
                mixed = (mixed << 1) | bit;
                asm::nop();
            }
            self.state = self
                .state
                .rotate_left(7)
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223)
                ^ mixed
                ^ timer.timerawl().read();
            *byte = (self.state >> 24) as u8;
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
        cortex_m::interrupt::disable();
        match mode {
            RebootMode::Now | RebootMode::FactoryReset => {
                self.wd.trigger_reset();
                loop {
                    asm::wfe();
                }
            }
            RebootMode::Bootsel => {
                embassy_rp::rom_data::reset_to_usb_boot(0, 0);
                loop {
                    asm::wfe();
                }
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

/// Complete RP2040 hardware bundle wiring USB-CDC ACM, TIMER, Watchdog, GPIO, PWM, ADC, and ROSC into `PicoKernel`.
pub struct PicoWHal {
    clock: RpClock,
    gpio: RpGpio,
    pwm: RpPwm,
    adc: RpAdc,
    flash: RpFlashStub,
    console: UsbConsoleIo,
    entropy: RpEntropy,
    sys: RpSys,
    net: RpNetStub,
}

impl PicoWHal {
    pub fn new(pins: [Option<Flex<'static>>; NUM_USER_GPIOS], wd: Watchdog) -> Self {
        Self {
            clock: RpClock::new(),
            gpio: RpGpio::new(pins),
            pwm: RpPwm::new(),
            adc: RpAdc::new(),
            flash: RpFlashStub,
            console: UsbConsoleIo::new(),
            entropy: RpEntropy::new(),
            sys: RpSys::start(wd),
            net: RpNetStub,
        }
    }
}

impl HalBundle for PicoWHal {
    type Clock = RpClock;
    type Gpio = RpGpio;
    type Pwm = RpPwm;
    type Adc = RpAdc;
    type Flash = RpFlashStub;
    type Console = UsbConsoleIo;
    type Entropy = RpEntropy;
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
