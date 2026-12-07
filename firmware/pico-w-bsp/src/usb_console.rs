use core::cell::RefCell;
use core::future::poll_fn;
use core::task::{Context, Poll, Waker};

use critical_section::Mutex;
use embassy_rp::usb::Driver;
use embassy_usb::class::cdc_acm::{ControlChanged, Receiver, Sender};
use embassy_usb::driver::EndpointError;
use pico_hal_traits::{ConsoleIo, HalError};

const RX_CAP: usize = 512;
const TX_CAP: usize = 1024;
const USB_PACKET_SIZE: usize = 64;

struct RingBuf<const N: usize> {
    buf: [u8; N],
    head: usize,
    len: usize,
}

impl<const N: usize> RingBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    fn free_space(&self) -> usize {
        N - self.len
    }

    fn push_slice(&mut self, data: &[u8]) -> usize {
        let take = data.len().min(self.free_space());
        for (i, &b) in data.iter().take(take).enumerate() {
            let idx = (self.head + self.len + i) % N;
            if let Some(slot) = self.buf.get_mut(idx) {
                *slot = b;
            }
        }
        self.len += take;
        take
    }

    fn pop_slice(&mut self, dst: &mut [u8]) -> usize {
        let take = dst.len().min(self.len);
        for (i, out) in dst.iter_mut().take(take).enumerate() {
            let idx = (self.head + i) % N;
            *out = self.buf.get(idx).copied().unwrap_or(0);
        }
        self.head = (self.head + take) % N;
        self.len -= take;
        take
    }
}

struct UsbConsoleInner {
    rx: RingBuf<RX_CAP>,
    tx: RingBuf<TX_CAP>,
    connected: bool,
    kernel_rx_waker: Option<Waker>,
    kernel_tx_waker: Option<Waker>,
    usb_tx_waker: Option<Waker>,
    usb_rx_waker: Option<Waker>,
}

impl UsbConsoleInner {
    const fn new() -> Self {
        Self {
            rx: RingBuf::new(),
            tx: RingBuf::new(),
            connected: false,
            kernel_rx_waker: None,
            kernel_tx_waker: None,
            usb_tx_waker: None,
            usb_rx_waker: None,
        }
    }
}

static USB_SHARED: Mutex<RefCell<UsbConsoleInner>> =
    Mutex::new(RefCell::new(UsbConsoleInner::new()));

fn set_dtr_state(active: bool) {
    let wake_list = critical_section::with(|cs| {
        let mut inner = USB_SHARED.borrow_ref_mut(cs);
        let was_connected = inner.connected;
        inner.connected = active;
        if active && !was_connected {
            let _ = inner.rx.push_slice(b"\r");
            (inner.kernel_rx_waker.take(), None)
        } else if !active && was_connected {
            inner.tx.clear();
            (inner.kernel_tx_waker.take(), inner.usb_tx_waker.take())
        } else {
            (None, None)
        }
    });
    if let Some(w) = wake_list.0 {
        w.wake();
    }
    if let Some(w) = wake_list.1 {
        w.wake();
    }
}

/// Non-blocking `ConsoleIo` bridge between Core 0 `PicoKernel` and the RP2040 USB CDC-ACM device.
pub struct UsbConsoleIo;

impl UsbConsoleIo {
    pub const fn new() -> Self {
        Self
    }
}

impl ConsoleIo for UsbConsoleIo {
    fn poll_read(&mut self, buf: &mut [u8], cx: &mut Context<'_>) -> Poll<Result<usize, HalError>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let (n, usb_rx_wake) = critical_section::with(|cs| {
            let mut inner = USB_SHARED.borrow_ref_mut(cs);
            let n = inner.rx.pop_slice(buf);
            if n == 0 {
                inner.kernel_rx_waker = Some(cx.waker().clone());
                (0, None)
            } else {
                (n, inner.usb_rx_waker.take())
            }
        });
        if let Some(w) = usb_rx_wake {
            w.wake();
        }
        if n == 0 {
            Poll::Pending
        } else {
            Poll::Ready(Ok(n))
        }
    }

    fn poll_write(&mut self, data: &[u8], cx: &mut Context<'_>) -> Poll<Result<usize, HalError>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let (written, drop_disconnected, usb_tx_wake) = critical_section::with(|cs| {
            let mut inner = USB_SHARED.borrow_ref_mut(cs);
            if !inner.connected {
                return (data.len(), true, None);
            }
            let n = inner.tx.push_slice(data);
            if n == 0 {
                inner.kernel_tx_waker = Some(cx.waker().clone());
                (0, false, None)
            } else {
                (n, false, inner.usb_tx_waker.take())
            }
        });
        if let Some(w) = usb_tx_wake {
            w.wake();
        }
        if drop_disconnected || written > 0 {
            Poll::Ready(Ok(written))
        } else {
            Poll::Pending
        }
    }

    fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
        Poll::Ready(Ok(()))
    }
}

/// Tracks USB host DTR assertions/drops for hot-plugging and `pico> ` reconnect prompts.
pub async fn usb_control_task(ctrl: ControlChanged<'_>) {
    let mut last_dtr = false;
    loop {
        let dtr = ctrl.dtr();
        if dtr != last_dtr {
            set_dtr_state(dtr);
            last_dtr = dtr;
        }
        ctrl.control_changed().await;
    }
}

/// Reads USB CDC-ACM bulk OUT packets into Core 0's RX ring buffer with backpressure.
pub async fn usb_rx_task<'d, T: embassy_rp::usb::Instance>(
    mut receiver: Receiver<'d, Driver<'d, T>>,
) {
    let mut pkt = [0u8; USB_PACKET_SIZE];
    loop {
        receiver.wait_connection().await;
        set_dtr_state(receiver.dtr());
        loop {
            match receiver.read_packet(&mut pkt).await {
                Ok(n) => {
                    let slice = pkt.get(..n).unwrap_or(&[]);
                    let mut off = 0usize;
                    while off < slice.len() {
                        poll_fn(|cx| {
                            let (pushed, wake_kernel, wake_usb_tx) = critical_section::with(|cs| {
                                let mut inner = USB_SHARED.borrow_ref_mut(cs);
                                let wake_tx = if !inner.connected {
                                    inner.connected = true;
                                    inner.usb_tx_waker.take()
                                } else {
                                    None
                                };
                                let rem = slice.get(off..).unwrap_or(&[]);
                                let w = inner.rx.push_slice(rem);
                                if w == 0 {
                                    inner.usb_rx_waker = Some(cx.waker().clone());
                                    (0, None, wake_tx)
                                } else {
                                    (w, inner.kernel_rx_waker.take(), wake_tx)
                                }
                            });
                            if let Some(w) = wake_usb_tx {
                                w.wake();
                            }
                            if let Some(w) = wake_kernel {
                                w.wake();
                            }
                            if pushed == 0 {
                                Poll::Pending
                            } else {
                                off += pushed;
                                Poll::Ready(())
                            }
                        })
                        .await;
                    }
                }
                Err(EndpointError::Disabled) => {
                    set_dtr_state(false);
                    break;
                }
                Err(EndpointError::BufferOverflow) => {}
            }
        }
    }
}

/// Drains Core 0's TX ring buffer over USB CDC-ACM bulk IN packets (sending ZLP on exact 64B frames).
pub async fn usb_tx_task<'d, T: embassy_rp::usb::Instance>(mut sender: Sender<'d, Driver<'d, T>>) {
    let mut pkt = [0u8; USB_PACKET_SIZE];
    loop {
        sender.wait_connection().await;
        loop {
            let (n, more_pending) = poll_fn(|cx| {
                let (popped, has_more, disconnected, k_wake) = critical_section::with(|cs| {
                    let mut inner = USB_SHARED.borrow_ref_mut(cs);
                    if !inner.connected {
                        inner.tx.clear();
                        inner.usb_tx_waker = Some(cx.waker().clone());
                        return (0, false, true, inner.kernel_tx_waker.take());
                    }
                    let n = inner.tx.pop_slice(&mut pkt);
                    if n == 0 {
                        inner.usb_tx_waker = Some(cx.waker().clone());
                        (0, false, false, None)
                    } else {
                        (n, inner.tx.len > 0, false, inner.kernel_tx_waker.take())
                    }
                });
                if let Some(w) = k_wake {
                    w.wake();
                }
                if disconnected || popped == 0 {
                    Poll::Pending
                } else {
                    Poll::Ready((popped, has_more))
                }
            })
            .await;

            let frame = pkt.get(..n).unwrap_or(&[]);
            match sender.write_packet(frame).await {
                Ok(()) => {
                    if n == USB_PACKET_SIZE
                        && !more_pending
                        && sender.write_packet(&[]).await.is_err()
                    {
                        set_dtr_state(false);
                        break;
                    }
                }
                Err(EndpointError::Disabled) => {
                    set_dtr_state(false);
                    break;
                }
                Err(EndpointError::BufferOverflow) => {}
            }
        }
    }
}
