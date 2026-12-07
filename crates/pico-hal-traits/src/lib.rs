#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

use core::task::{Context, Poll};

/// Highest user-accessible RP2040 GPIO index (`0..=28`).
pub const MAX_USER_GPIO_PIN: u8 = 28;

/// Maximum PWM slice channel index (`0..=7`).
pub const PWM_MAX_CHANNEL: u8 = 7;

/// Maximum PWM duty cycle value (`0..=10_000`, representing `0.00%..=100.00%`).
pub const PWM_MAX_DUTY: u16 = 10_000;

/// RP2040 QSPI flash erase sector size in bytes.
pub const FLASH_SECTOR_SIZE: usize = 4096;

/// RP2040 QSPI flash program page size in bytes.
pub const FLASH_PAGE_SIZE: usize = 256;

/// Erased flash byte value.
pub const FLASH_ERASED_BYTE: u8 = 0xFF;

/// Uniform error type returned by all `picoOS` HAL traits and validators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HalError {
    InvalidPin,
    InvalidChannel,
    InvalidValue,
    InvalidAddress,
    Unaligned,
    OutOfBounds,
    Busy,
    NotSupported,
    IoError,
}

impl HalError {
    /// Returns a stable, concise ASCII error label suitable for VFS error messages.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InvalidPin => "invalid pin",
            Self::InvalidChannel => "invalid channel",
            Self::InvalidValue => "invalid value",
            Self::InvalidAddress => "invalid address",
            Self::Unaligned => "unaligned offset",
            Self::OutOfBounds => "out of bounds",
            Self::Busy => "resource busy",
            Self::NotSupported => "not supported",
            Self::IoError => "i/o error",
        }
    }
}

/// Returns true for RP2040 pins reserved for Pico W internal CYW43439 gSPI wiring (`23`, `24`, `25`).
pub fn is_reserved_cyw43_pin(pin: u8) -> bool {
    let is_gspi = pin == 23 || pin == 24;
    is_gspi || pin == 25
}

/// Identifier for a GPIO pin exposed under `/dev/gpio/*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioPin {
    User(u8),
    WlLed,
}

impl GpioPin {
    /// Validates and constructs a user GPIO pin (`0..=28`, excluding CYW43-reserved `23..=25`).
    pub fn user(pin: u8) -> Result<Self, HalError> {
        if pin > MAX_USER_GPIO_PIN {
            return Err(HalError::InvalidPin);
        }
        if is_reserved_cyw43_pin(pin) {
            return Err(HalError::InvalidPin);
        }
        Ok(Self::User(pin))
    }
}

/// Logical GPIO pin configuration corresponding to `/dev/gpio/<pin>/mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioMode {
    Input,
    Output,
    InputPullUp,
    InputPullDown,
    Pwm,
}

impl GpioMode {
    /// Parses a UTF-8 mode token (`"in"`, `"out"`, `"in_up"`, `"in_down"`, `"pwm"`).
    pub fn parse(input: &str) -> Result<Self, HalError> {
        match input.trim() {
            "in" => Ok(Self::Input),
            "out" => Ok(Self::Output),
            "in_up" => Ok(Self::InputPullUp),
            "in_down" => Ok(Self::InputPullDown),
            "pwm" => Ok(Self::Pwm),
            _ => Err(HalError::InvalidValue),
        }
    }

    /// Formats the mode as its canonical VFS token.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Input => "in",
            Self::Output => "out",
            Self::InputPullUp => "in_up",
            Self::InputPullDown => "in_down",
            Self::Pwm => "pwm",
        }
    }
}

/// Digital logic level corresponding to `/dev/gpio/<pin>/val`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioLevel {
    Low,
    High,
}

impl GpioLevel {
    /// Parses `"0"` or `"1"` (ignoring surrounding ASCII whitespace/newlines).
    pub fn parse(input: &str) -> Result<Self, HalError> {
        match input.trim() {
            "0" => Ok(Self::Low),
            "1" => Ok(Self::High),
            _ => Err(HalError::InvalidValue),
        }
    }

    /// Formats the level as `"0"` or `"1"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "0",
            Self::High => "1",
        }
    }

    /// Returns the inverted digital logic level.
    pub fn toggle(self) -> Self {
        match self {
            Self::Low => Self::High,
            Self::High => Self::Low,
        }
    }
}

/// Digital edge transition emitted by `/dev/gpio/<pin>/edge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioEdge {
    Rising,
    Falling,
}

impl GpioEdge {
    /// Formats the edge as `"rising"` or `"falling"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rising => "rising",
            Self::Falling => "falling",
        }
    }
}

/// Abstraction over RP2040 user GPIOs (`0..=28`) and the Pico W onboard `wl0` LED.
pub trait GpioBank {
    fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError>;
    fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError>;
    fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError>;
    fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError>;
    fn poll_edge(&mut self, pin: GpioPin, cx: &mut Context<'_>)
        -> Poll<Result<GpioEdge, HalError>>;
}

/// Validates a PWM channel index (`0..=7`).
pub fn validate_pwm_channel(channel: u8) -> Result<u8, HalError> {
    if channel > PWM_MAX_CHANNEL {
        return Err(HalError::InvalidChannel);
    }
    Ok(channel)
}

/// Validates a PWM duty cycle (`0..=10_000`).
pub fn validate_pwm_duty(duty: u16) -> Result<u16, HalError> {
    if duty > PWM_MAX_DUTY {
        return Err(HalError::InvalidValue);
    }
    Ok(duty)
}

/// Validates a non-zero PWM frequency in Hz.
pub fn validate_pwm_freq(freq_hz: u32) -> Result<u32, HalError> {
    if freq_hz == 0 {
        return Err(HalError::InvalidValue);
    }
    Ok(freq_hz)
}

/// Abstraction over PWM output channels (`0..=7`).
pub trait PwmBank {
    fn set_freq_hz(&mut self, channel: u8, freq_hz: u32) -> Result<(), HalError>;
    fn freq_hz(&self, channel: u8) -> Result<u32, HalError>;
    fn set_duty(&mut self, channel: u8, duty: u16) -> Result<(), HalError>;
    fn duty(&self, channel: u8) -> Result<u16, HalError>;
    fn set_enabled(&mut self, channel: u8, enabled: bool) -> Result<(), HalError>;
    fn is_enabled(&self, channel: u8) -> Result<bool, HalError>;
}

/// RP2040 external ADC channels (`0..=2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdcChannel {
    Ch0,
    Ch1,
    Ch2,
}

impl AdcChannel {
    /// Converts a numeric index (`0..=2`) into an [`AdcChannel`].
    pub fn from_index(idx: u8) -> Result<Self, HalError> {
        match idx {
            0 => Ok(Self::Ch0),
            1 => Ok(Self::Ch1),
            2 => Ok(Self::Ch2),
            _ => Err(HalError::InvalidChannel),
        }
    }
}

/// Abstraction over external ADC channels (`0..=2`) and the RP2040 internal die temperature sensor.
pub trait AdcBank {
    fn read_millivolts(&mut self, channel: AdcChannel) -> Result<u16, HalError>;
    fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError>;
}

/// Monotonic microsecond timer and wall-clock epoch provider.
pub trait Clock {
    fn now_us(&self) -> u64;
    fn wall_epoch_secs(&self) -> Option<u64>;
    fn set_wall_epoch_secs(&mut self, epoch_secs: u64);

    /// Returns monotonic milliseconds derived from [`Clock::now_us`].
    fn now_ms(&self) -> u64 {
        self.now_us() / 1_000
    }
}

/// Validates sector-aligned erase bounds on a flash region of `total_size` bytes.
pub fn validate_flash_erase(offset: usize, total_size: usize) -> Result<(), HalError> {
    if !offset.is_multiple_of(FLASH_SECTOR_SIZE) {
        return Err(HalError::Unaligned);
    }
    let Some(end) = offset.checked_add(FLASH_SECTOR_SIZE) else {
        return Err(HalError::OutOfBounds);
    };
    if end > total_size {
        return Err(HalError::OutOfBounds);
    }
    Ok(())
}

/// Validates page-aligned program bounds (`len == FLASH_PAGE_SIZE`) on a flash region.
pub fn validate_flash_program(
    offset: usize,
    len: usize,
    total_size: usize,
) -> Result<(), HalError> {
    if !offset.is_multiple_of(FLASH_PAGE_SIZE) {
        return Err(HalError::Unaligned);
    }
    if len != FLASH_PAGE_SIZE {
        return Err(HalError::InvalidValue);
    }
    let Some(end) = offset.checked_add(len) else {
        return Err(HalError::OutOfBounds);
    };
    if end > total_size {
        return Err(HalError::OutOfBounds);
    }
    Ok(())
}

/// Validates arbitrary-offset flash read bounds.
pub fn validate_flash_read(offset: usize, len: usize, total_size: usize) -> Result<(), HalError> {
    let Some(end) = offset.checked_add(len) else {
        return Err(HalError::OutOfBounds);
    };
    if end > total_size {
        return Err(HalError::OutOfBounds);
    }
    Ok(())
}

/// Block/sector abstraction over the `/etc` flash partition.
pub trait FlashDevice {
    fn total_size(&self) -> usize;
    fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError>;
    fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError>;
    fn erase_sector(&mut self, offset: usize) -> Result<(), HalError>;
}

/// Non-blocking byte-stream console interface (`/dev/console/usb0`).
pub trait ConsoleIo {
    fn poll_read(&mut self, buf: &mut [u8], cx: &mut Context<'_>) -> Poll<Result<usize, HalError>>;
    fn poll_write(&mut self, data: &[u8], cx: &mut Context<'_>) -> Poll<Result<usize, HalError>>;
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), HalError>>;
}

/// Hardware/whitened entropy source used for auth salt generation.
pub trait EntropySource {
    fn fill_bytes(&mut self, out: &mut [u8]) -> Result<(), HalError>;
}

/// Target action written to `/dev/sys/reboot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootMode {
    Now,
    Bootsel,
    FactoryReset,
}

impl RebootMode {
    /// Parses `"now"`, `"bootsel"`, or `"factory-reset"`.
    pub fn parse(input: &str) -> Result<Self, HalError> {
        match input.trim() {
            "now" => Ok(Self::Now),
            "bootsel" => Ok(Self::Bootsel),
            "factory-reset" => Ok(Self::FactoryReset),
            _ => Err(HalError::InvalidValue),
        }
    }

    /// Formats the mode as its canonical VFS token.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Bootsel => "bootsel",
            Self::FactoryReset => "factory-reset",
        }
    }
}

/// Static memory and pool telemetry reported by `/dev/sys/mem`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemStats {
    pub tasks_used: usize,
    pub tasks_cap: usize,
    pub pipes_used: usize,
    pub pipes_cap: usize,
    pub tmp_bytes_used: usize,
    pub tmp_bytes_cap: usize,
    pub flash_sectors_used: usize,
    pub flash_sectors_cap: usize,
}

/// System-level reset, watchdog, and telemetry control.
pub trait SysControl {
    fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError>;
    fn factory_reset(&mut self) -> Result<(), HalError> {
        self.request_reboot(RebootMode::FactoryReset)
    }
    fn feed_watchdog(&mut self);
    fn mem_stats(&self) -> MemStats;
}

/// Snapshot of Wi-Fi connectivity rendered at `/dev/net/wifi/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiState {
    Down,
    Ap { ip: [u8; 4] },
    Up { ip: [u8; 4], rssi_dbm: i8 },
}

/// Command token written to `/dev/net/wifi/ctl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiCommand {
    Connect,
    Disconnect,
    Ap,
}

impl WifiCommand {
    /// Parses `"connect"`, `"disconnect"`, or `"ap"`.
    pub fn parse(input: &str) -> Result<Self, HalError> {
        match input.trim() {
            "connect" => Ok(Self::Connect),
            "disconnect" => Ok(Self::Disconnect),
            "ap" => Ok(Self::Ap),
            _ => Err(HalError::InvalidValue),
        }
    }

    /// Formats the command as its canonical VFS token.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
            Self::Ap => "ap",
        }
    }
}

/// Abstraction over Core 1 Wi-Fi status, scan cache, and control requests.
pub trait NetControl {
    fn wifi_state(&self) -> WifiState;
    fn write_scan_report(&mut self, out: &mut [u8]) -> Result<usize, HalError>;
    fn wifi_ctl(&mut self, cmd: WifiCommand) -> Result<(), HalError>;
}

/// Top-level hardware bundle implemented by `pico-w-bsp` and `pico-sim`.
pub trait HalBundle {
    type Clock: Clock;
    type Gpio: GpioBank;
    type Pwm: PwmBank;
    type Adc: AdcBank;
    type Flash: FlashDevice;
    type Console: ConsoleIo;
    type Entropy: EntropySource;
    type Sys: SysControl;
    type Net: NetControl;

    fn clock(&self) -> &Self::Clock;
    fn clock_mut(&mut self) -> &mut Self::Clock;
    fn gpio(&self) -> &Self::Gpio;
    fn gpio_mut(&mut self) -> &mut Self::Gpio;
    fn pwm(&self) -> &Self::Pwm;
    fn pwm_mut(&mut self) -> &mut Self::Pwm;
    fn adc_mut(&mut self) -> &mut Self::Adc;
    fn flash(&self) -> &Self::Flash;
    fn flash_mut(&mut self) -> &mut Self::Flash;
    fn console_mut(&mut self) -> &mut Self::Console;
    fn entropy_mut(&mut self) -> &mut Self::Entropy;
    fn sys(&self) -> &Self::Sys;
    fn sys_mut(&mut self) -> &mut Self::Sys;
    fn net(&self) -> &Self::Net;
    fn net_mut(&mut self) -> &mut Self::Net;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    struct TestClock(u64, Option<u64>);

    impl Clock for TestClock {
        fn now_us(&self) -> u64 {
            self.0
        }

        fn wall_epoch_secs(&self) -> Option<u64> {
            self.1
        }

        fn set_wall_epoch_secs(&mut self, epoch_secs: u64) {
            self.1 = Some(epoch_secs);
        }
    }

    #[test]
    fn hal_error_labels_cover_all_variants() {
        let cases = [
            (HalError::InvalidPin, "invalid pin"),
            (HalError::InvalidChannel, "invalid channel"),
            (HalError::InvalidValue, "invalid value"),
            (HalError::InvalidAddress, "invalid address"),
            (HalError::Unaligned, "unaligned offset"),
            (HalError::OutOfBounds, "out of bounds"),
            (HalError::Busy, "resource busy"),
            (HalError::NotSupported, "not supported"),
            (HalError::IoError, "i/o error"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
        }
    }

    #[test]
    fn gpio_pin_and_enums_cover_all_branches() {
        assert!(!is_reserved_cyw43_pin(22));
        assert!(is_reserved_cyw43_pin(23));
        assert!(is_reserved_cyw43_pin(24));
        assert!(is_reserved_cyw43_pin(25));
        assert!(!is_reserved_cyw43_pin(26));

        assert_eq!(GpioPin::user(0), Ok(GpioPin::User(0)));
        assert_eq!(GpioPin::user(22), Ok(GpioPin::User(22)));
        assert_eq!(GpioPin::user(26), Ok(GpioPin::User(26)));
        assert_eq!(GpioPin::user(28), Ok(GpioPin::User(28)));
        assert_eq!(GpioPin::user(23), Err(HalError::InvalidPin));
        assert_eq!(GpioPin::user(29), Err(HalError::InvalidPin));

        let modes = [
            ("in", GpioMode::Input),
            (" out\n", GpioMode::Output),
            ("in_up\r\n", GpioMode::InputPullUp),
            (" in_down ", GpioMode::InputPullDown),
            ("pwm", GpioMode::Pwm),
        ];
        for (raw, expected) in modes {
            let parsed = GpioMode::parse(raw);
            assert_eq!(parsed, Ok(expected));
            assert_eq!(expected.as_str(), raw.trim());
        }
        assert_eq!(GpioMode::parse("analog"), Err(HalError::InvalidValue));

        assert_eq!(GpioLevel::parse("0\n"), Ok(GpioLevel::Low));
        assert_eq!(GpioLevel::parse(" 1 "), Ok(GpioLevel::High));
        assert_eq!(GpioLevel::parse("2"), Err(HalError::InvalidValue));
        assert_eq!(GpioLevel::Low.as_str(), "0");
        assert_eq!(GpioLevel::High.as_str(), "1");
        assert_eq!(GpioLevel::Low.toggle(), GpioLevel::High);
        assert_eq!(GpioLevel::High.toggle(), GpioLevel::Low);

        assert_eq!(GpioEdge::Rising.as_str(), "rising");
        assert_eq!(GpioEdge::Falling.as_str(), "falling");
    }

    #[test]
    fn pwm_adc_and_clock_helpers_cover_all_branches() {
        assert_eq!(validate_pwm_channel(0), Ok(0));
        assert_eq!(validate_pwm_channel(7), Ok(7));
        assert_eq!(validate_pwm_channel(8), Err(HalError::InvalidChannel));

        assert_eq!(validate_pwm_duty(0), Ok(0));
        assert_eq!(validate_pwm_duty(10_000), Ok(10_000));
        assert_eq!(validate_pwm_duty(10_001), Err(HalError::InvalidValue));

        assert_eq!(validate_pwm_freq(1_000), Ok(1_000));
        assert_eq!(validate_pwm_freq(0), Err(HalError::InvalidValue));

        assert_eq!(AdcChannel::from_index(0), Ok(AdcChannel::Ch0));
        assert_eq!(AdcChannel::from_index(1), Ok(AdcChannel::Ch1));
        assert_eq!(AdcChannel::from_index(2), Ok(AdcChannel::Ch2));
        assert_eq!(AdcChannel::from_index(3), Err(HalError::InvalidChannel));

        let mut clock = TestClock(12_500, None);
        assert_eq!(clock.now_ms(), 12);
        assert_eq!(clock.wall_epoch_secs(), None);
        clock.set_wall_epoch_secs(1_700_000_000);
        assert_eq!(clock.wall_epoch_secs(), Some(1_700_000_000));
    }

    #[test]
    fn flash_validators_cover_all_branches() {
        let total = 8 * FLASH_SECTOR_SIZE;

        assert_eq!(validate_flash_erase(0, total), Ok(()));
        assert_eq!(
            validate_flash_erase(total - FLASH_SECTOR_SIZE, total),
            Ok(())
        );
        assert_eq!(validate_flash_erase(256, total), Err(HalError::Unaligned));
        assert_eq!(
            validate_flash_erase(total, total),
            Err(HalError::OutOfBounds)
        );
        assert_eq!(
            validate_flash_erase(usize::MAX - FLASH_SECTOR_SIZE + 1, total),
            Err(HalError::OutOfBounds)
        );

        assert_eq!(validate_flash_program(0, FLASH_PAGE_SIZE, total), Ok(()));
        assert_eq!(
            validate_flash_program(128, FLASH_PAGE_SIZE, total),
            Err(HalError::Unaligned)
        );
        assert_eq!(
            validate_flash_program(0, 128, total),
            Err(HalError::InvalidValue)
        );
        assert_eq!(
            validate_flash_program(total, FLASH_PAGE_SIZE, total),
            Err(HalError::OutOfBounds)
        );
        let max_page_aligned = usize::MAX - (usize::MAX % FLASH_PAGE_SIZE);
        assert_eq!(
            validate_flash_program(max_page_aligned, FLASH_PAGE_SIZE, total),
            Err(HalError::OutOfBounds)
        );

        assert_eq!(validate_flash_read(0, 100, total), Ok(()));
        assert_eq!(
            validate_flash_read(total, 1, total),
            Err(HalError::OutOfBounds)
        );
        assert_eq!(
            validate_flash_read(usize::MAX, 1, total),
            Err(HalError::OutOfBounds)
        );
    }

    #[test]
    fn sys_and_net_types_cover_all_branches() {
        assert_eq!(RebootMode::parse("now\n"), Ok(RebootMode::Now));
        assert_eq!(RebootMode::parse(" bootsel "), Ok(RebootMode::Bootsel));
        assert_eq!(
            RebootMode::parse("factory-reset"),
            Ok(RebootMode::FactoryReset)
        );
        assert_eq!(RebootMode::parse("halt"), Err(HalError::InvalidValue));
        assert_eq!(RebootMode::Now.as_str(), "now");
        assert_eq!(RebootMode::Bootsel.as_str(), "bootsel");
        assert_eq!(RebootMode::FactoryReset.as_str(), "factory-reset");

        let stats = MemStats::default();
        assert_eq!(stats.tasks_used, 0);
        assert_eq!(stats.flash_sectors_cap, 0);

        assert_eq!(WifiCommand::parse("connect\n"), Ok(WifiCommand::Connect));
        assert_eq!(
            WifiCommand::parse("disconnect"),
            Ok(WifiCommand::Disconnect)
        );
        assert_eq!(WifiCommand::parse("ap"), Ok(WifiCommand::Ap));
        assert_eq!(WifiCommand::parse("scan"), Err(HalError::InvalidValue));
        assert_eq!(WifiCommand::Connect.as_str(), "connect");
        assert_eq!(WifiCommand::Disconnect.as_str(), "disconnect");
        assert_eq!(WifiCommand::Ap.as_str(), "ap");

        struct StubSys(Option<RebootMode>);
        impl SysControl for StubSys {
            fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError> {
                self.0 = Some(mode);
                Ok(())
            }
            fn feed_watchdog(&mut self) {}
            fn mem_stats(&self) -> MemStats {
                MemStats::default()
            }
        }
        let mut stub = StubSys(None);
        assert_eq!(stub.factory_reset(), Ok(()));
        assert_eq!(stub.0, Some(RebootMode::FactoryReset));
        stub.feed_watchdog();
        assert_eq!(stub.mem_stats().tasks_cap, 0);
    }
}
