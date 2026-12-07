#![cfg_attr(all(target_arch = "arm", target_os = "none"), no_std)]
#![cfg_attr(all(target_arch = "arm", target_os = "none"), no_main)]

#[cfg(not(all(target_arch = "arm", target_os = "none")))]
fn main() {
    println!(
        "pico-w-bsp ({}) targets thumbv6m-none-eabi; build with `cargo xtask uf2 --release`",
        pico_w_bsp::board_name()
    );
}

#[cfg(all(target_arch = "arm", target_os = "none"))]
#[allow(unsafe_code)]
mod firmware {
    use core::panic::PanicInfo;

    use cortex_m::asm;
    use cortex_m_rt::entry;
    use embassy_rp::gpio::{Level, Output};
    use embassy_rp::watchdog::Watchdog;
    use embassy_time::Duration;

    const PANIC_MAGIC: u32 = 0x5049_434F;

    #[panic_handler]
    fn panic(info: &PanicInfo<'_>) -> ! {
        cortex_m::interrupt::disable();
        let wd = rp_pac::WATCHDOG;
        wd.scratch4().write_value(PANIC_MAGIC);
        if let Some(loc) = info.location() {
            wd.scratch5().write_value(loc.line());
            wd.scratch6().write_value(loc.column());
        } else {
            wd.scratch5().write_value(0);
            wd.scratch6().write_value(0);
        }
        rp_pac::PSM
            .wdsel()
            .write_value(rp_pac::psm::regs::Wdsel(0x0001_FFFF & !0x3));
        wd.ctrl().write(|w| {
            w.set_enable(true);
            w.set_trigger(true);
        });
        loop {
            asm::wfe();
        }
    }

    #[entry]
    fn main() -> ! {
        let p = embassy_rp::init(Default::default());
        let mut led = Output::new(p.PIN_22, Level::Low);
        let mut wd = Watchdog::new(p.WATCHDOG);
        let wd_timeout = Duration::from_millis(2_000);
        wd.start(wd_timeout);

        let timer = rp_pac::TIMER;
        let mut last = timer.timerawl().read();
        loop {
            wd.feed(wd_timeout);
            let now = timer.timerawl().read();
            if now.wrapping_sub(last) >= 250_000 {
                last = now;
                led.toggle();
            }
            asm::wfi();
        }
    }
}
