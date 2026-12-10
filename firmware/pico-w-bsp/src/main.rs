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
mod hal;
#[cfg(all(target_arch = "arm", target_os = "none"))]
mod usb_console;

#[cfg(all(target_arch = "arm", target_os = "none"))]
#[allow(unsafe_code)]
mod firmware {

    use core::future::{poll_fn, Future};
    use core::mem::MaybeUninit;
    use core::panic::PanicInfo;
    use core::pin::{pin, Pin};
    use core::task::{Context, Poll};

    use cortex_m::asm;
    use cortex_m_rt::entry;
    use embassy_rp::bind_interrupts;
    use embassy_rp::gpio::Flex;
    use embassy_rp::peripherals::USB;
    use embassy_rp::usb::{Driver, InterruptHandler};
    use embassy_rp::watchdog::Watchdog;
    use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
    use embassy_usb::{Builder, Config};
    use pico_exec::{Executor, TimerQueue};
    use pico_hal_traits::{Clock, HalBundle};
    use pico_kernel::PicoKernel;

    use crate::hal::{PicoWHal, RpClock};
    use crate::usb_console::{usb_control_task, usb_rx_task, usb_tx_task};

    const PANIC_MAGIC: u32 = 0x5049_434F;
    const WATCHDOG_KICK_US: u64 = 250_000;

    static mut KERNEL_SLOT: MaybeUninit<PicoKernel<PicoWHal>> = MaybeUninit::uninit();

    #[inline(never)]
    fn init_kernel(hal: PicoWHal) -> &'static mut PicoKernel<PicoWHal> {
        // SAFETY: Called once on Core 0 from `main` before any interrupts or tasks touch `KERNEL_SLOT`.
        unsafe { (*core::ptr::addr_of_mut!(KERNEL_SLOT)).write(PicoKernel::new(hal)) }
    }

    bind_interrupts!(struct Irqs {
        USBCTRL_IRQ => InterruptHandler<USB>;
    });

    struct DynTask<'a>(Pin<&'a mut (dyn Future<Output = ()> + 'a)>);

    impl Future for DynTask<'_> {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            self.0.as_mut().poll(cx)
        }
    }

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
        let pins: [Option<Flex<'static>>; 29] = [
            Some(Flex::new(p.PIN_0)),
            Some(Flex::new(p.PIN_1)),
            Some(Flex::new(p.PIN_2)),
            Some(Flex::new(p.PIN_3)),
            Some(Flex::new(p.PIN_4)),
            Some(Flex::new(p.PIN_5)),
            Some(Flex::new(p.PIN_6)),
            Some(Flex::new(p.PIN_7)),
            Some(Flex::new(p.PIN_8)),
            Some(Flex::new(p.PIN_9)),
            Some(Flex::new(p.PIN_10)),
            Some(Flex::new(p.PIN_11)),
            Some(Flex::new(p.PIN_12)),
            Some(Flex::new(p.PIN_13)),
            Some(Flex::new(p.PIN_14)),
            Some(Flex::new(p.PIN_15)),
            Some(Flex::new(p.PIN_16)),
            Some(Flex::new(p.PIN_17)),
            Some(Flex::new(p.PIN_18)),
            Some(Flex::new(p.PIN_19)),
            Some(Flex::new(p.PIN_20)),
            Some(Flex::new(p.PIN_21)),
            Some(Flex::new(p.PIN_22)),
            None, // PIN_23 reserved for CYW43 power
            None, // PIN_24 reserved for CYW43 gSPI DIO
            None, // PIN_25 reserved for CYW43 gSPI CS
            Some(Flex::new(p.PIN_26)),
            Some(Flex::new(p.PIN_27)),
            Some(Flex::new(p.PIN_28)),
        ];
        let wd = Watchdog::new(p.WATCHDOG);

        let usb_driver = Driver::new(p.USB, Irqs);
        let mut usb_cfg = Config::new(0x2E8A, 0x000A);
        usb_cfg.manufacturer = Some("picoOS");
        usb_cfg.product = Some("picoOS Pico W Console");
        usb_cfg.serial_number = Some("picoos-0001");
        usb_cfg.max_power = 100;
        usb_cfg.max_packet_size_0 = 64;

        let mut config_desc = [0u8; 256];
        let mut bos_desc = [0u8; 256];
        let mut msos_desc = [0u8; 64];
        let mut control_buf = [0u8; 64];
        let mut cdc_state = State::new();

        let mut builder = Builder::new(
            usb_driver,
            usb_cfg,
            &mut config_desc,
            &mut bos_desc,
            &mut msos_desc,
            &mut control_buf,
        );
        let cdc = CdcAcmClass::new(&mut builder, &mut cdc_state, 64);
        let mut usb_dev = builder.build();
        let (usb_sender, usb_receiver, usb_ctrl) = cdc.split_with_control();

        let hal = PicoWHal::new(pins, wd);
        let kernel = init_kernel(hal);
        let _ = kernel.boot(None, 32);

        let usb_dev_fut = pin!(async {
            usb_dev.run().await;
        });
        let usb_rx_fut = pin!(usb_rx_task(usb_receiver));
        let usb_tx_fut = pin!(usb_tx_task(usb_sender));
        let usb_ctrl_fut = pin!(usb_control_task(usb_ctrl));
        let kernel_fut = pin!(poll_fn(|cx| {
            let step = kernel.poll_once(None, cx);
            let now = kernel.hal().clock().now_us();
            let wake_at = match step.next_deadline_us {
                Some(dl) => dl.min(now.saturating_add(WATCHDOG_KICK_US)),
                None => now.saturating_add(WATCHDOG_KICK_US),
            };
            embassy_time_driver::schedule_wake(wake_at, cx.waker());
            Poll::Pending
        }));

        let mut executor = pin!(Executor::new());
        let _ = executor.as_mut().spawn(DynTask(usb_dev_fut));
        let _ = executor.as_mut().spawn(DynTask(usb_rx_fut));
        let _ = executor.as_mut().spawn(DynTask(usb_tx_fut));
        let _ = executor.as_mut().spawn(DynTask(usb_ctrl_fut));
        let _ = executor.as_mut().spawn(DynTask(kernel_fut));

        let clock = RpClock::new();
        let no_timers = TimerQueue::new();
        loop {
            let _ = executor.as_mut().run_until_idle(&clock, &no_timers, 32);
            if executor.as_mut().sync_ready_mask() == 0 {
                asm::wfe();
            }
        }
    }
}
