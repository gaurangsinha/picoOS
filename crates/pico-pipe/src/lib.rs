#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

use core::cell::Cell;
use core::future::poll_fn;
use core::task::{Context, Poll, Waker};

/// Number of static SPSC pipe slots in [`PipePool`].
pub const PIPE_POOL_SIZE: usize = 8;

/// Ring-buffer capacity in bytes for each pipe slot.
pub const PIPE_CAPACITY: usize = 512;

/// Error returned by pipe allocation and write operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeError {
    PoolExhausted,
    BrokenPipe,
}

struct PipeSlot {
    buf: [Cell<u8>; PIPE_CAPACITY],
    head: Cell<usize>,
    len: Cell<usize>,
    allocated: Cell<bool>,
    reader_open: Cell<bool>,
    writer_open: Cell<bool>,
    read_waker: Cell<Option<Waker>>,
    write_waker: Cell<Option<Waker>>,
}

/// Non-borrowing read handle referencing a slot inside [`PipePool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeReadEnd(u8);

/// Non-borrowing write handle referencing a slot inside [`PipePool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeWriteEnd(u8);

/// Static pool of `8 × 512 B` bounded async SPSC ring-buffer pipes.
pub struct PipePool {
    slots: [PipeSlot; PIPE_POOL_SIZE],
}

impl Default for PipePool {
    fn default() -> Self {
        Self::new()
    }
}

impl PipePool {
    /// Creates a new empty pipe pool with all 8 slots free.
    pub const fn new() -> Self {
        Self {
            slots: [const {
                PipeSlot {
                    buf: [const { Cell::new(0) }; PIPE_CAPACITY],
                    head: Cell::new(0),
                    len: Cell::new(0),
                    allocated: Cell::new(false),
                    reader_open: Cell::new(false),
                    writer_open: Cell::new(false),
                    read_waker: Cell::new(None),
                    write_waker: Cell::new(None),
                }
            }; PIPE_POOL_SIZE],
        }
    }

    /// Returns the fixed maximum number of concurrent pipes (`8`).
    pub fn capacity(&self) -> usize {
        PIPE_POOL_SIZE
    }

    /// Returns the number of pipe slots currently allocated.
    pub fn active_count(&self) -> usize {
        let mut active = 0usize;
        for slot in &self.slots {
            if slot.allocated.get() {
                active += 1;
            }
        }
        active
    }

    fn slot_at(&self, index: u8) -> &PipeSlot {
        let [first, ..] = &self.slots;
        self.slots.get(usize::from(index)).unwrap_or(first)
    }

    fn allocate_slot(&self) -> Result<(u8, &PipeSlot), PipeError> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if !slot.allocated.get() {
                slot.allocated.set(true);
                slot.head.set(0);
                slot.len.set(0);
                slot.reader_open.set(true);
                slot.writer_open.set(true);
                slot.read_waker.set(None);
                slot.write_waker.set(None);
                return Ok((idx as u8, slot));
            }
        }
        Err(PipeError::PoolExhausted)
    }

    /// Allocates one bounded pipe slot and returns its `(PipeReader, PipeWriter)` halves.
    pub fn allocate(&self) -> Result<(PipeReader<'_>, PipeWriter<'_>), PipeError> {
        let (_, slot) = self.allocate_slot()?;
        Ok((PipeReader { slot }, PipeWriter { slot }))
    }

    /// Allocates one bounded pipe slot returning non-borrowing index handles.
    pub fn allocate_ends(&self) -> Result<(PipeReadEnd, PipeWriteEnd), PipeError> {
        let (idx, _) = self.allocate_slot()?;
        Ok((PipeReadEnd(idx), PipeWriteEnd(idx)))
    }

    /// Polls a non-blocking read using a [`PipeReadEnd`] token.
    pub fn poll_read_end(
        &self,
        end: PipeReadEnd,
        dst: &mut [u8],
        cx: &mut Context<'_>,
    ) -> Poll<usize> {
        slot_poll_read(self.slot_at(end.0), dst, cx)
    }

    /// Polls a non-blocking write using a [`PipeWriteEnd`] token.
    pub fn poll_write_end(
        &self,
        end: PipeWriteEnd,
        src: &[u8],
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, PipeError>> {
        slot_poll_write(self.slot_at(end.0), src, cx)
    }

    /// Closes the read side identified by `end` and releases the slot once both ends close.
    pub fn close_read_end(&self, end: PipeReadEnd) {
        slot_close_read(self.slot_at(end.0));
    }

    /// Closes the write side identified by `end` and delivers EOF to the reader.
    pub fn close_write_end(&self, end: PipeWriteEnd) {
        slot_close_write(self.slot_at(end.0));
    }
}

fn release_slot_if_unused(slot: &PipeSlot) {
    if !slot.reader_open.get() && !slot.writer_open.get() {
        slot.allocated.set(false);
    }
}

fn slot_close_read(slot: &PipeSlot) {
    slot.reader_open.set(false);
    slot.read_waker.set(None);
    if let Some(w) = slot.write_waker.take() {
        w.wake();
    }
    release_slot_if_unused(slot);
}

fn slot_close_write(slot: &PipeSlot) {
    slot.writer_open.set(false);
    slot.write_waker.set(None);
    if let Some(w) = slot.read_waker.take() {
        w.wake();
    }
    release_slot_if_unused(slot);
}

fn slot_poll_read(slot: &PipeSlot, dst: &mut [u8], cx: &mut Context<'_>) -> Poll<usize> {
    if dst.is_empty() {
        return Poll::Ready(0);
    }

    let len = slot.len.get();
    if len > 0 {
        let head = slot.head.get();
        let count = dst.len().min(len);
        for (src_cell, dst_byte) in slot
            .buf
            .iter()
            .skip(head)
            .chain(slot.buf.iter())
            .zip(dst.iter_mut())
            .take(count)
        {
            *dst_byte = src_cell.get();
        }
        slot.head.set((head + count) % PIPE_CAPACITY);
        slot.len.set(len - count);
        if let Some(w) = slot.write_waker.take() {
            w.wake();
        }
        return Poll::Ready(count);
    }

    if !slot.writer_open.get() {
        return Poll::Ready(0);
    }

    slot.read_waker.set(Some(cx.waker().clone()));
    Poll::Pending
}

fn slot_poll_write(
    slot: &PipeSlot,
    src: &[u8],
    cx: &mut Context<'_>,
) -> Poll<Result<usize, PipeError>> {
    if !slot.reader_open.get() {
        return Poll::Ready(Err(PipeError::BrokenPipe));
    }
    if src.is_empty() {
        return Poll::Ready(Ok(0));
    }

    let len = slot.len.get();
    let free = PIPE_CAPACITY - len;
    if free > 0 {
        let tail = (slot.head.get() + len) % PIPE_CAPACITY;
        let count = src.len().min(free);
        for (dst_cell, &src_byte) in slot
            .buf
            .iter()
            .skip(tail)
            .chain(slot.buf.iter())
            .zip(src.iter())
            .take(count)
        {
            dst_cell.set(src_byte);
        }
        slot.len.set(len + count);
        if let Some(w) = slot.read_waker.take() {
            w.wake();
        }
        return Poll::Ready(Ok(count));
    }

    slot.write_waker.set(Some(cx.waker().clone()));
    Poll::Pending
}

/// Receiving half of a bounded async pipe.
pub struct PipeReader<'a> {
    slot: &'a PipeSlot,
}

impl PipeReader<'_> {
    /// Attempts to read available bytes into `dst`, registering `cx` if empty and writer is open.
    pub fn poll_read(&mut self, dst: &mut [u8], cx: &mut Context<'_>) -> Poll<usize> {
        slot_poll_read(self.slot, dst, cx)
    }

    /// Asynchronously reads bytes into `dst`, returning `0` on writer EOF.
    pub async fn read(&mut self, dst: &mut [u8]) -> usize {
        poll_fn(|cx| self.poll_read(dst, cx)).await
    }
}

impl Drop for PipeReader<'_> {
    fn drop(&mut self) {
        slot_close_read(self.slot);
    }
}

/// Sending half of a bounded async pipe.
pub struct PipeWriter<'a> {
    slot: &'a PipeSlot,
}

impl PipeWriter<'_> {
    /// Attempts to write bytes from `src`, registering `cx` if full and reader is open.
    pub fn poll_write(
        &mut self,
        src: &[u8],
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, PipeError>> {
        slot_poll_write(self.slot, src, cx)
    }

    /// Asynchronously writes at least one byte from `src` (or returns `Ok(0)` for empty `src`).
    pub async fn write(&mut self, src: &[u8]) -> Result<usize, PipeError> {
        poll_fn(|cx| self.poll_write(src, cx)).await
    }

    /// Asynchronously writes the entire `src` slice unless the reader drops (`BrokenPipe`).
    pub async fn write_all(&mut self, mut src: &[u8]) -> Result<(), PipeError> {
        while !src.is_empty() {
            let written = self.write(src).await?;
            let (_, rest) = src.split_at(written);
            src = rest;
        }
        Ok(())
    }
}

impl Drop for PipeWriter<'_> {
    fn drop(&mut self) {
        slot_close_write(self.slot);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use core::future::Future;
    use core::pin::{pin, Pin};
    use core::task::{Context, Poll};
    use std::vec::Vec;

    use pico_exec::{Executor, TimerQueue};
    use pico_hal_traits::Clock;

    use super::*;

    struct TestClock;

    impl Clock for TestClock {
        fn now_us(&self) -> u64 {
            0
        }

        fn wall_epoch_secs(&self) -> Option<u64> {
            None
        }

        fn set_wall_epoch_secs(&mut self, _epoch_secs: u64) {}
    }

    #[test]
    fn pool_exhaustion_and_slot_reuse_both_drop_orders() {
        let pool = PipePool::default();
        assert_eq!(pool.capacity(), PIPE_POOL_SIZE);
        assert_eq!(pool.active_count(), 0);

        let mut held = Vec::new();
        for _ in 0..PIPE_POOL_SIZE {
            held.push(pool.allocate().unwrap());
        }
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE);
        assert!(matches!(pool.allocate(), Err(PipeError::PoolExhausted)));

        // Drop reader first, then writer -> slot only released once both drop.
        let (r0, w0) = held.remove(0);
        drop(r0);
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE);
        drop(w0);
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE - 1);

        // Drop writer first, then reader -> same safe release.
        let (r1, w1) = held.remove(0);
        drop(w1);
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE - 1);
        drop(r1);
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE - 2);

        // Re-allocating fills freed slots cleanly.
        held.push(pool.allocate().unwrap());
        held.push(pool.allocate().unwrap());
        assert_eq!(pool.active_count(), PIPE_POOL_SIZE);
    }

    #[test]
    fn empty_slices_and_broken_pipe_paths() {
        let pool = PipePool::new();
        let (mut reader, mut writer) = pool.allocate().unwrap();

        let clock = TestClock;
        let timers = TimerQueue::new();
        let writer_broken = Cell::new(false);
        let write_all_broken = Cell::new(false);

        let mut exec = pin!(Executor::new());
        exec.as_mut()
            .spawn(Pin::from(std::boxed::Box::new(async {
                assert_eq!(writer.write(&[]).await, Ok(0));
                assert_eq!(reader.read(&mut []).await, 0);

                // Fill the entire 512 B buffer while reader is open, then suspend on byte 513.
                let full = [0x5Au8; PIPE_CAPACITY];
                assert_eq!(writer.write(&full).await, Ok(PIPE_CAPACITY));

                // Drain 16 bytes with no write_waker registered yet.
                let mut scratch = [0u8; 16];
                assert_eq!(reader.read(&mut scratch).await, 16);
                assert_eq!(writer.write(&[0xA5u8; 16]).await, Ok(16));

                // Drop reader and confirm BrokenPipe on direct write and write_all.
                drop(reader);
                assert_eq!(writer.write(&[1, 2, 3]).await, Err(PipeError::BrokenPipe));
                writer_broken.set(true);
                assert_eq!(
                    writer.write_all(&[1, 2, 3]).await,
                    Err(PipeError::BrokenPipe)
                );
                write_all_broken.set(true);
            })))
            .unwrap();

        exec.as_mut().run_until_idle(&clock, &timers, 16);
        assert!(writer_broken.get());
        assert!(write_all_broken.get());
    }

    #[test]
    fn wrap_around_streaming_with_backpressure_and_reader_drop_wakeup() {
        let pool = PipePool::new();
        let (mut reader, mut writer) = pool.allocate().unwrap();

        let payload: Vec<u8> = (0..2048usize).map(|i| (i % 251) as u8).collect();
        let received = RefCell::new(Vec::new());
        let writer_done = Cell::new(false);
        let reader_done = Cell::new(false);

        let clock = TestClock;
        let timers = TimerQueue::new();
        let mut exec = pin!(Executor::<Pin<std::boxed::Box<dyn Future<Output = ()>>>>::new());

        exec.as_mut()
            .spawn(std::boxed::Box::pin(async {
                for chunk in payload.chunks(173) {
                    writer.write_all(chunk).await.unwrap();
                }
                drop(writer);
                writer_done.set(true);
            }))
            .unwrap();

        exec.as_mut()
            .spawn(std::boxed::Box::pin(async {
                let mut buf = [0u8; 97];
                loop {
                    let n = reader.read(&mut buf).await;
                    if n == 0 {
                        break;
                    }
                    received.borrow_mut().extend_from_slice(&buf[..n]);
                }
                reader_done.set(true);
            }))
            .unwrap();

        exec.as_mut().run_until_idle(&clock, &timers, 128);
        assert!(writer_done.get());
        assert!(reader_done.get());
        assert_eq!(received.borrow().as_slice(), payload.as_slice());

        // Also test waking a suspended writer when reader drops mid-backpressure.
        let (r2, mut w2) = pool.allocate().unwrap();
        let blocked_err = Cell::new(false);
        let drop_done = Cell::new(false);
        let r2_holder = RefCell::new(Some(r2));

        {
            let mut exec2 = pin!(Executor::<Pin<std::boxed::Box<dyn Future<Output = ()>>>>::new());
            exec2
                .as_mut()
                .spawn(std::boxed::Box::pin(async {
                    let full = [0x11u8; PIPE_CAPACITY];
                    w2.write_all(&full).await.unwrap();
                    // Next byte suspends because buffer is full, then wakes with BrokenPipe on drop(r2).
                    let res = w2.write_all(&[0x22u8]).await;
                    assert_eq!(res, Err(PipeError::BrokenPipe));
                    blocked_err.set(true);
                }))
                .unwrap();

            // Poll once so writer fills the buffer and parks on write_waker.
            exec2.as_mut().poll_once(&clock, &timers);
            assert!(!blocked_err.get());

            exec2
                .as_mut()
                .spawn(std::boxed::Box::pin(async {
                    drop(r2_holder.borrow_mut().take());
                    drop_done.set(true);
                }))
                .unwrap();

            exec2.as_mut().run_until_idle(&clock, &timers, 16);
        }
        assert!(drop_done.get());
        assert!(blocked_err.get());

        // Cover direct Poll::Pending branch on reader when empty and writer open.
        let (mut r3, w3) = pool.allocate().unwrap();
        let waker = core::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut dummy = [0u8; 4];
        assert!(matches!(r3.poll_read(&mut dummy, &mut cx), Poll::Pending));
        drop(w3);
        assert_eq!(r3.poll_read(&mut dummy, &mut cx), Poll::Ready(0));
    }

    #[test]
    fn non_borrowing_pipe_ends_stream_close_and_exhaustion() {
        let pool = PipePool::new();
        let (re, we) = pool.allocate_ends().unwrap();
        assert_eq!(pool.active_count(), 1);

        let waker = core::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut out = [0u8; 8];
        assert!(matches!(
            pool.poll_read_end(re, &mut out, &mut cx),
            Poll::Pending
        ));
        assert_eq!(
            pool.poll_write_end(we, b"hello", &mut cx),
            Poll::Ready(Ok(5))
        );
        assert_eq!(pool.poll_read_end(re, &mut out, &mut cx), Poll::Ready(5));
        assert_eq!(&out[..5], b"hello");

        pool.close_write_end(we);
        assert_eq!(pool.poll_read_end(re, &mut out, &mut cx), Poll::Ready(0));
        assert_eq!(pool.active_count(), 1);
        pool.close_read_end(re);
        assert_eq!(pool.active_count(), 0);
    }
}
