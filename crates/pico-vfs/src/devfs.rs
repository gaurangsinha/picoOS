use core::task::{Context, Poll};

use pico_exec::TimerQueue;
use pico_hal_traits::{
    is_reserved_cyw43_pin, validate_pwm_channel, validate_pwm_duty, validate_pwm_freq, AdcBank,
    AdcChannel, Clock, ConsoleIo, GpioBank, GpioLevel, GpioMode, GpioPin, HalBundle, NetControl,
    PwmBank, SysControl, WifiCommand, WifiState, MAX_USER_GPIO_PIN, PWM_MAX_CHANNEL,
};

use crate::text::{
    parse_bool_01, parse_duration_ms, parse_u16, parse_u32, parse_u64, parse_u8, TextBuf,
};
use crate::types::{DirEntry, DirSink, FileStat, NodeKind, VfsError};

/// Context passed into VFS I/O calls so `/dev/*` nodes interact with real or simulated hardware.
pub struct DevContext<'a, H: HalBundle> {
    pub hal: &'a mut H,
    pub timers: &'a TimerQueue,
    pub jobs_text: &'a str,
}

/// Persistent timer configuration and monotonic counter backing `/dev/time/tick`.
#[derive(Clone, Copy)]
pub struct TickState {
    pub period_ms: u64,
    pub next_tick_us: Option<u64>,
    pub counter: u64,
    pub timer_token: Option<usize>,
}

impl Default for TickState {
    fn default() -> Self {
        Self::new()
    }
}

impl TickState {
    pub const fn new() -> Self {
        Self {
            period_ms: 1_000,
            next_tick_us: None,
            counter: 0,
            timer_token: None,
        }
    }
}

/// Resolved route under `/dev/*`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevRoute {
    DevRoot,
    GpioRoot,
    GpioPinDir(GpioPin),
    GpioMode(GpioPin),
    GpioVal(GpioPin),
    GpioEdge(GpioPin),
    GpioWlDir,
    GpioWlVal,
    PwmRoot,
    PwmChanDir(u8),
    PwmFreq(u8),
    PwmDuty(u8),
    PwmEnable(u8),
    AdcRoot,
    AdcChan(AdcChannel),
    AdcTemp,
    TimeRoot,
    TimeUptime,
    TimeWall,
    TimeTick,
    NetRoot,
    NetWifiRoot,
    NetWifiStatus,
    NetWifiScan,
    NetWifiCtl,
    ConsoleRoot,
    ConsoleUsb0,
    ConsoleNull,
    ConsoleZero,
    SysRoot,
    SysMem,
    SysJobs,
    SysReboot,
}

pub(crate) fn copy_from_offset(src: &[u8], offset: usize, dst: &mut [u8]) -> usize {
    if offset >= src.len() {
        return 0;
    }
    let mut copied = 0usize;
    for (d, &s) in dst.iter_mut().zip(src.iter().skip(offset)) {
        *d = s;
        copied += 1;
    }
    copied
}

pub(crate) fn resolve_dev(rel: &str) -> Result<DevRoute, VfsError> {
    if rel.is_empty() {
        return Ok(DevRoute::DevRoot);
    }
    let mut parts = rel.split('/');
    let seg0 = parts.next().unwrap_or("");
    let seg1 = parts.next();
    let seg2 = parts.next();
    if parts.next().is_some() {
        return Err(VfsError::NotFound);
    }

    match (seg0, seg1, seg2) {
        ("gpio", None, None) => Ok(DevRoute::GpioRoot),
        ("gpio", Some("wl0"), None) => Ok(DevRoute::GpioWlDir),
        ("gpio", Some("wl0"), Some("val")) => Ok(DevRoute::GpioWlVal),
        ("gpio", Some(pin_str), sub) => resolve_gpio_pin(pin_str, sub),
        ("pwm", None, None) => Ok(DevRoute::PwmRoot),
        ("pwm", Some(ch_str), sub) => resolve_pwm(ch_str, sub),
        ("adc", None, None) => Ok(DevRoute::AdcRoot),
        ("adc", Some("temp"), None) => Ok(DevRoute::AdcTemp),
        ("adc", Some(ch_str), None) => {
            let idx = parse_u8(ch_str).map_err(|_| VfsError::NotFound)?;
            let ch = AdcChannel::from_index(idx).map_err(|_| VfsError::NotFound)?;
            Ok(DevRoute::AdcChan(ch))
        }
        ("time", None, None) => Ok(DevRoute::TimeRoot),
        ("time", Some("uptime"), None) => Ok(DevRoute::TimeUptime),
        ("time", Some("wall"), None) => Ok(DevRoute::TimeWall),
        ("time", Some("tick"), None) => Ok(DevRoute::TimeTick),
        ("net", None, None) => Ok(DevRoute::NetRoot),
        ("net", Some("wifi"), None) => Ok(DevRoute::NetWifiRoot),
        ("net", Some("wifi"), Some("status")) => Ok(DevRoute::NetWifiStatus),
        ("net", Some("wifi"), Some("scan")) => Ok(DevRoute::NetWifiScan),
        ("net", Some("wifi"), Some("ctl")) => Ok(DevRoute::NetWifiCtl),
        ("console", None, None) => Ok(DevRoute::ConsoleRoot),
        ("console", Some("usb0"), None) => Ok(DevRoute::ConsoleUsb0),
        ("console", Some("null"), None) => Ok(DevRoute::ConsoleNull),
        ("console", Some("zero"), None) => Ok(DevRoute::ConsoleZero),
        ("sys", None, None) => Ok(DevRoute::SysRoot),
        ("sys", Some("mem"), None) => Ok(DevRoute::SysMem),
        ("sys", Some("jobs"), None) => Ok(DevRoute::SysJobs),
        ("sys", Some("reboot"), None) => Ok(DevRoute::SysReboot),
        _ => Err(VfsError::NotFound),
    }
}

fn resolve_gpio_pin(pin_str: &str, sub: Option<&str>) -> Result<DevRoute, VfsError> {
    let raw = parse_u8(pin_str).map_err(|_| VfsError::NotFound)?;
    let pin = GpioPin::user(raw).map_err(|_| VfsError::NotFound)?;
    match sub {
        None => Ok(DevRoute::GpioPinDir(pin)),
        Some("mode") => Ok(DevRoute::GpioMode(pin)),
        Some("val") => Ok(DevRoute::GpioVal(pin)),
        Some("edge") => Ok(DevRoute::GpioEdge(pin)),
        Some(_) => Err(VfsError::NotFound),
    }
}

fn resolve_pwm(ch_str: &str, sub: Option<&str>) -> Result<DevRoute, VfsError> {
    let raw = parse_u8(ch_str).map_err(|_| VfsError::NotFound)?;
    let ch = validate_pwm_channel(raw).map_err(|_| VfsError::NotFound)?;
    match sub {
        None => Ok(DevRoute::PwmChanDir(ch)),
        Some("freq") => Ok(DevRoute::PwmFreq(ch)),
        Some("duty") => Ok(DevRoute::PwmDuty(ch)),
        Some("enable") => Ok(DevRoute::PwmEnable(ch)),
        Some(_) => Err(VfsError::NotFound),
    }
}

pub(crate) fn stat_dev(rel: &str) -> Result<FileStat, VfsError> {
    let route = resolve_dev(rel)?;
    Ok(route_stat(route))
}

pub(crate) fn route_stat(route: DevRoute) -> FileStat {
    match route {
        DevRoute::DevRoot
        | DevRoute::GpioRoot
        | DevRoute::GpioPinDir(_)
        | DevRoute::GpioWlDir
        | DevRoute::PwmRoot
        | DevRoute::PwmChanDir(_)
        | DevRoute::AdcRoot
        | DevRoute::TimeRoot
        | DevRoute::NetRoot
        | DevRoute::NetWifiRoot
        | DevRoute::ConsoleRoot
        | DevRoute::SysRoot => FileStat {
            kind: NodeKind::Directory,
            size: 0,
            readable: true,
            writable: false,
        },
        DevRoute::GpioEdge(_)
        | DevRoute::AdcChan(_)
        | DevRoute::AdcTemp
        | DevRoute::TimeUptime
        | DevRoute::NetWifiStatus
        | DevRoute::NetWifiScan
        | DevRoute::SysMem
        | DevRoute::SysJobs => FileStat {
            kind: NodeKind::Device,
            size: 0,
            readable: true,
            writable: false,
        },
        DevRoute::NetWifiCtl | DevRoute::SysReboot => FileStat {
            kind: NodeKind::Device,
            size: 0,
            readable: false,
            writable: true,
        },
        DevRoute::GpioMode(_)
        | DevRoute::GpioVal(_)
        | DevRoute::GpioWlVal
        | DevRoute::PwmFreq(_)
        | DevRoute::PwmDuty(_)
        | DevRoute::PwmEnable(_)
        | DevRoute::TimeWall
        | DevRoute::TimeTick
        | DevRoute::ConsoleUsb0
        | DevRoute::ConsoleNull
        | DevRoute::ConsoleZero => FileStat {
            kind: NodeKind::Device,
            size: 0,
            readable: true,
            writable: true,
        },
    }
}

pub(crate) fn list_dev(rel: &str, sink: &mut dyn DirSink) -> Result<(), VfsError> {
    let route = resolve_dev(rel)?;
    match route {
        DevRoute::DevRoot => push_entries(
            sink,
            &["gpio", "pwm", "adc", "time", "net", "console", "sys"],
            NodeKind::Directory,
        ),
        DevRoute::GpioRoot => {
            for pin in 0..=MAX_USER_GPIO_PIN {
                if is_reserved_cyw43_pin(pin) {
                    continue;
                }
                let mut tb = TextBuf::<4>::new();
                let _ = tb.push_u64(u64::from(pin));
                sink.push(DirEntry::from_static(tb.as_str(), NodeKind::Directory))?;
            }
            sink.push(DirEntry::from_static("wl0", NodeKind::Directory))
        }
        DevRoute::GpioPinDir(_) => push_entries(sink, &["mode", "val", "edge"], NodeKind::Device),
        DevRoute::GpioWlDir => push_entries(sink, &["val"], NodeKind::Device),
        DevRoute::PwmRoot => {
            for ch in 0..=PWM_MAX_CHANNEL {
                let mut tb = TextBuf::<4>::new();
                let _ = tb.push_u64(u64::from(ch));
                sink.push(DirEntry::from_static(tb.as_str(), NodeKind::Directory))?;
            }
            Ok(())
        }
        DevRoute::PwmChanDir(_) => {
            push_entries(sink, &["freq", "duty", "enable"], NodeKind::Device)
        }
        DevRoute::AdcRoot => push_entries(sink, &["0", "1", "2", "temp"], NodeKind::Device),
        DevRoute::TimeRoot => push_entries(sink, &["uptime", "wall", "tick"], NodeKind::Device),
        DevRoute::NetRoot => push_entries(sink, &["wifi"], NodeKind::Directory),
        DevRoute::NetWifiRoot => push_entries(sink, &["status", "scan", "ctl"], NodeKind::Device),
        DevRoute::ConsoleRoot => push_entries(sink, &["usb0", "null", "zero"], NodeKind::Device),
        DevRoute::SysRoot => push_entries(sink, &["mem", "jobs", "reboot"], NodeKind::Device),
        _ => Err(VfsError::NotDirectory),
    }
}

fn push_entries(sink: &mut dyn DirSink, names: &[&str], kind: NodeKind) -> Result<(), VfsError> {
    for &name in names {
        sink.push(DirEntry::from_static(name, kind))?;
    }
    Ok(())
}

pub(crate) struct StreamCursor<'a> {
    pub pending: &'a mut [u8; 24],
    pub pending_pos: &'a mut usize,
    pub pending_len: &'a mut usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_read_dev<H: HalBundle>(
    route: DevRoute,
    offset: &mut usize,
    cursor: StreamCursor<'_>,
    dst: &mut [u8],
    ctx: &mut DevContext<'_, H>,
    etc_sectors: Option<(usize, usize)>,
    tick: &mut TickState,
    cx: &mut Context<'_>,
) -> Poll<Result<usize, VfsError>> {
    if dst.is_empty() {
        return Poll::Ready(Ok(0));
    }
    match route {
        DevRoute::ConsoleNull => Poll::Ready(Ok(0)),
        DevRoute::ConsoleZero => {
            dst.fill(0);
            Poll::Ready(Ok(dst.len()))
        }
        DevRoute::ConsoleUsb0 => ctx
            .hal
            .console_mut()
            .poll_read(dst, cx)
            .map_err(VfsError::from),
        DevRoute::GpioEdge(pin) => poll_read_edge(pin, cursor, dst, ctx, cx),
        DevRoute::TimeTick => poll_read_tick(cursor, dst, ctx, tick, cx),
        DevRoute::NetWifiScan => {
            let mut scan_buf = [0u8; 512];
            let len = match ctx.hal.net_mut().write_scan_report(&mut scan_buf) {
                Ok(n) => n,
                Err(e) => return Poll::Ready(Err(VfsError::from(e))),
            };
            let slice = scan_buf.get(..len).unwrap_or(&[]);
            let n = copy_from_offset(slice, *offset, dst);
            *offset = offset.saturating_add(n);
            Poll::Ready(Ok(n))
        }
        DevRoute::SysJobs => {
            let n = copy_from_offset(ctx.jobs_text.as_bytes(), *offset, dst);
            *offset = offset.saturating_add(n);
            Poll::Ready(Ok(n))
        }
        other => {
            let mut tb = TextBuf::<160>::new();
            if let Err(err) = format_single_shot(other, &mut tb, ctx, etc_sectors) {
                return Poll::Ready(Err(err));
            }
            let n = copy_from_offset(tb.as_bytes(), *offset, dst);
            *offset = offset.saturating_add(n);
            Poll::Ready(Ok(n))
        }
    }
}

fn drain_pending(cursor: &mut StreamCursor<'_>, dst: &mut [u8]) -> Option<usize> {
    if *cursor.pending_pos >= *cursor.pending_len {
        return None;
    }
    let slice = cursor.pending.get(..*cursor.pending_len).unwrap_or(&[]);
    let n = copy_from_offset(slice, *cursor.pending_pos, dst);
    *cursor.pending_pos += n;
    Some(n)
}

fn store_line_and_copy(cursor: &mut StreamCursor<'_>, line: &[u8], dst: &mut [u8]) -> usize {
    let mut len = 0usize;
    for (p, &b) in cursor.pending.iter_mut().zip(line.iter()) {
        *p = b;
        len += 1;
    }
    *cursor.pending_pos = 0;
    *cursor.pending_len = len;
    let slice = cursor.pending.get(..len).unwrap_or(&[]);
    let n = copy_from_offset(slice, 0, dst);
    *cursor.pending_pos = n;
    n
}

fn poll_read_edge<H: HalBundle>(
    pin: GpioPin,
    mut cursor: StreamCursor<'_>,
    dst: &mut [u8],
    ctx: &mut DevContext<'_, H>,
    cx: &mut Context<'_>,
) -> Poll<Result<usize, VfsError>> {
    if let Some(n) = drain_pending(&mut cursor, dst) {
        return Poll::Ready(Ok(n));
    }
    match ctx.hal.gpio_mut().poll_edge(pin, cx) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Err(e)) => Poll::Ready(Err(VfsError::from(e))),
        Poll::Ready(Ok(edge)) => {
            let mut tb = TextBuf::<16>::new();
            let _ = tb.push_str(edge.as_str());
            let _ = tb.push_byte(b'\n');
            Poll::Ready(Ok(store_line_and_copy(&mut cursor, tb.as_bytes(), dst)))
        }
    }
}

fn poll_read_tick<H: HalBundle>(
    mut cursor: StreamCursor<'_>,
    dst: &mut [u8],
    ctx: &mut DevContext<'_, H>,
    tick: &mut TickState,
    cx: &mut Context<'_>,
) -> Poll<Result<usize, VfsError>> {
    if let Some(n) = drain_pending(&mut cursor, dst) {
        return Poll::Ready(Ok(n));
    }
    let now = ctx.hal.clock().now_us();
    let period_us = tick.period_ms.saturating_mul(1_000);
    let target = match tick.next_tick_us {
        Some(t) => t,
        None => {
            let t = now.saturating_add(period_us);
            tick.next_tick_us = Some(t);
            t
        }
    };
    if now >= target {
        tick.counter = tick.counter.saturating_add(1);
        tick.next_tick_us = Some(target.saturating_add(period_us));
        let mut tb = TextBuf::<24>::new();
        let _ = tb.push_u64(tick.counter);
        let _ = tb.push_byte(b'\n');
        return Poll::Ready(Ok(store_line_and_copy(&mut cursor, tb.as_bytes(), dst)));
    }
    if ctx
        .timers
        .arm_or_update(&mut tick.timer_token, target, cx.waker().clone())
        .is_err()
    {
        return Poll::Ready(Err(VfsError::Busy));
    }
    Poll::Pending
}

fn format_single_shot<H: HalBundle>(
    route: DevRoute,
    tb: &mut TextBuf<160>,
    ctx: &mut DevContext<'_, H>,
    etc_sectors: Option<(usize, usize)>,
) -> Result<(), VfsError> {
    match route {
        DevRoute::GpioMode(pin) => {
            let m = ctx.hal.gpio().mode(pin)?;
            let _ = tb.push_str(m.as_str());
        }
        DevRoute::GpioVal(pin) => {
            let level = ctx.hal.gpio().read(pin)?;
            let _ = tb.push_str(level.as_str());
        }
        DevRoute::GpioWlVal => {
            let level = ctx.hal.gpio().read(GpioPin::WlLed)?;
            let _ = tb.push_str(level.as_str());
        }
        DevRoute::PwmFreq(ch) => {
            let freq = ctx.hal.pwm().freq_hz(ch)?;
            let _ = tb.push_u64(u64::from(freq));
        }
        DevRoute::PwmDuty(ch) => {
            let duty = ctx.hal.pwm().duty(ch)?;
            let _ = tb.push_u64(u64::from(duty));
        }
        DevRoute::PwmEnable(ch) => {
            let en = ctx.hal.pwm().is_enabled(ch)?;
            let _ = tb.push_str(if en { "1" } else { "0" });
        }
        DevRoute::AdcChan(ch) => {
            let mv = ctx.hal.adc_mut().read_millivolts(ch)?;
            let _ = tb.push_u64(u64::from(mv));
        }
        DevRoute::AdcTemp => {
            let deci_c = ctx.hal.adc_mut().read_die_temp_deci_c()?;
            let _ = tb.push_deci_c(deci_c);
        }
        DevRoute::TimeUptime => {
            let ms = ctx.hal.clock().now_ms();
            let _ = tb.push_u64(ms);
        }
        DevRoute::TimeWall => {
            let secs = ctx.hal.clock().wall_epoch_secs().unwrap_or(0);
            let _ = tb.push_u64(secs);
        }
        DevRoute::NetWifiStatus => match ctx.hal.net().wifi_state() {
            WifiState::Down => {
                let _ = tb.push_str("down");
            }
            WifiState::Ap { ip } => {
                let _ = tb.push_str("ap ");
                let _ = tb.push_ipv4(ip);
            }
            WifiState::Up { ip, rssi_dbm } => {
                let _ = tb.push_str("up ");
                let _ = tb.push_ipv4(ip);
                let _ = tb.push_str(" rssi=");
                let _ = tb.push_i32(i32::from(rssi_dbm));
            }
        },
        _ => {
            // Remaining readable single-shot node is SysMem (all others handled in poll_read_dev).
            let stats = ctx.hal.sys().mem_stats();
            let _ = tb.push_str("tasks=");
            let _ = tb.push_u64(stats.tasks_used as u64);
            let _ = tb.push_byte(b'/');
            let _ = tb.push_u64(stats.tasks_cap as u64);
            let _ = tb.push_str(" pipes=");
            let _ = tb.push_u64(stats.pipes_used as u64);
            let _ = tb.push_byte(b'/');
            let _ = tb.push_u64(stats.pipes_cap as u64);
            let _ = tb.push_str(" tmp=");
            let _ = tb.push_u64(stats.tmp_bytes_used as u64);
            let _ = tb.push_byte(b'/');
            let _ = tb.push_u64(stats.tmp_bytes_cap as u64);
            let (flash_used, flash_cap) =
                etc_sectors.unwrap_or((stats.flash_sectors_used, stats.flash_sectors_cap));
            let _ = tb.push_str(" flash=");
            let _ = tb.push_u64(flash_used as u64);
            let _ = tb.push_byte(b'/');
            let _ = tb.push_u64(flash_cap as u64);
        }
    }
    let _ = tb.push_byte(b'\n');
    Ok(())
}

pub(crate) fn poll_write_dev<H: HalBundle>(
    route: DevRoute,
    src: &[u8],
    ctx: &mut DevContext<'_, H>,
    tick: &mut TickState,
    cx: &mut Context<'_>,
) -> Poll<Result<usize, VfsError>> {
    match route {
        DevRoute::ConsoleNull | DevRoute::ConsoleZero => Poll::Ready(Ok(src.len())),
        DevRoute::ConsoleUsb0 => ctx
            .hal
            .console_mut()
            .poll_write(src, cx)
            .map_err(VfsError::from),
        other => {
            let text = core::str::from_utf8(src).map_err(|_| VfsError::InvalidInput)?;
            if let Err(err) = write_control_text(other, text, ctx, tick) {
                return Poll::Ready(Err(err));
            }
            Poll::Ready(Ok(src.len()))
        }
    }
}

fn write_control_text<H: HalBundle>(
    route: DevRoute,
    text: &str,
    ctx: &mut DevContext<'_, H>,
    tick: &mut TickState,
) -> Result<(), VfsError> {
    match route {
        DevRoute::GpioMode(pin) => {
            let mode = GpioMode::parse(text)?;
            ctx.hal.gpio_mut().set_mode(pin, mode)?;
            Ok(())
        }
        DevRoute::GpioVal(pin) => {
            let level = GpioLevel::parse(text)?;
            ctx.hal.gpio_mut().write(pin, level)?;
            Ok(())
        }
        DevRoute::GpioWlVal => {
            let level = GpioLevel::parse(text)?;
            ctx.hal.gpio_mut().write(GpioPin::WlLed, level)?;
            Ok(())
        }
        DevRoute::PwmFreq(ch) => {
            let freq = validate_pwm_freq(parse_u32(text)?)?;
            ctx.hal.pwm_mut().set_freq_hz(ch, freq)?;
            Ok(())
        }
        DevRoute::PwmDuty(ch) => {
            let duty = validate_pwm_duty(parse_u16(text)?)?;
            ctx.hal.pwm_mut().set_duty(ch, duty)?;
            Ok(())
        }
        DevRoute::PwmEnable(ch) => {
            let enabled = parse_bool_01(text)?;
            ctx.hal.pwm_mut().set_enabled(ch, enabled)?;
            Ok(())
        }
        DevRoute::TimeWall => {
            let epoch = parse_u64(text)?;
            ctx.hal.clock_mut().set_wall_epoch_secs(epoch);
            Ok(())
        }
        DevRoute::TimeTick => {
            let period_ms = parse_duration_ms(text)?;
            let now = ctx.hal.clock().now_us();
            tick.period_ms = period_ms;
            tick.next_tick_us = Some(now.saturating_add(period_ms.saturating_mul(1_000)));
            Ok(())
        }
        _ => {
            // Remaining writable control node is NetWifiCtl (SysReboot handled in Vfs::poll_write).
            let cmd = WifiCommand::parse(text)?;
            ctx.hal.net_mut().wifi_ctl(cmd)?;
            Ok(())
        }
    }
}
