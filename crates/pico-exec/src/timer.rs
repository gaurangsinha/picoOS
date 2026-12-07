use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use pico_hal_traits::Clock;

use crate::ExecError;

/// Maximum number of concurrent deadline timers supported by [`TimerQueue`].
pub const MAX_TIMERS: usize = 32;

struct TimerSlot {
    active: Cell<bool>,
    deadline_us: Cell<u64>,
    waker: Cell<Option<Waker>>,
}

/// Fixed-capacity static deadline timer queue with zero heap allocation.
pub struct TimerQueue {
    slots: [TimerSlot; MAX_TIMERS],
}

impl Default for TimerQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerQueue {
    /// Creates an empty timer queue.
    pub const fn new() -> Self {
        Self {
            slots: [const {
                TimerSlot {
                    active: Cell::new(false),
                    deadline_us: Cell::new(0),
                    waker: Cell::new(None),
                }
            }; MAX_TIMERS],
        }
    }

    /// Returns the number of currently armed timers.
    pub fn active_count(&self) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if slot.active.get() {
                count += 1;
            }
        }
        count
    }

    /// Allocates a timer slot resolving once `clock.now_us() >= deadline_us`.
    pub fn sleep_until<'a, C: Clock>(
        &'a self,
        clock: &'a C,
        deadline_us: u64,
    ) -> Result<Sleep<'a, C>, ExecError> {
        for slot in &self.slots {
            if !slot.active.get() {
                slot.active.set(true);
                slot.deadline_us.set(deadline_us);
                slot.waker.set(None);
                return Ok(Sleep {
                    slot,
                    clock,
                    deadline_us,
                });
            }
        }
        Err(ExecError::TimerFull)
    }

    /// Allocates a timer resolving after `delay_us` microseconds from `clock.now_us()`.
    pub fn sleep_us<'a, C: Clock>(
        &'a self,
        clock: &'a C,
        delay_us: u64,
    ) -> Result<Sleep<'a, C>, ExecError> {
        let deadline = clock.now_us().saturating_add(delay_us);
        self.sleep_until(clock, deadline)
    }

    /// Arms or updates a persistent timer token without requiring a pinned `Sleep` future.
    pub fn arm_or_update(
        &self,
        token: &mut Option<usize>,
        deadline_us: u64,
        waker: Waker,
    ) -> Result<(), ExecError> {
        if let Some(target_idx) = *token {
            for (idx, slot) in self.slots.iter().enumerate() {
                if idx == target_idx && slot.active.get() {
                    slot.deadline_us.set(deadline_us);
                    slot.waker.set(Some(waker));
                    return Ok(());
                }
            }
        }
        for (idx, slot) in self.slots.iter().enumerate() {
            if !slot.active.get() {
                slot.active.set(true);
                slot.deadline_us.set(deadline_us);
                slot.waker.set(Some(waker));
                *token = Some(idx);
                return Ok(());
            }
        }
        Err(ExecError::TimerFull)
    }

    /// Cancels a timer previously armed via [`TimerQueue::arm_or_update`].
    pub fn cancel_token(&self, token: &mut Option<usize>) {
        if let Some(target_idx) = token.take() {
            for (idx, slot) in self.slots.iter().enumerate() {
                if idx == target_idx {
                    slot.active.set(false);
                    slot.waker.set(None);
                }
            }
        }
    }

    /// Fires all expired timers (`deadline_us <= now_us`) in strict earliest-deadline order.
    ///
    /// Returns `(fired_count, next_unexpired_deadline_us)`.
    pub fn fire_expired(&self, now_us: u64) -> (usize, Option<u64>) {
        let mut fired = 0usize;
        while let Some((slot, _)) = find_earliest(&self.slots, Some(now_us)) {
            slot.active.set(false);
            if let Some(w) = slot.waker.take() {
                w.wake();
            }
            fired += 1;
        }
        let next_deadline = find_earliest(&self.slots, None).map(|(_, dl)| dl);
        (fired, next_deadline)
    }
}

fn find_earliest(slots: &[TimerSlot], max_deadline: Option<u64>) -> Option<(&TimerSlot, u64)> {
    let mut best: Option<(&TimerSlot, u64)> = None;
    for slot in slots {
        if !slot.active.get() {
            continue;
        }
        let dl = slot.deadline_us.get();
        if let Some(limit) = max_deadline {
            if dl > limit {
                continue;
            }
        }
        let is_earlier = match best {
            None => true,
            Some((_, best_dl)) => dl < best_dl,
        };
        if is_earlier {
            best = Some((slot, dl));
        }
    }
    best
}

/// Future returned by [`TimerQueue::sleep_until`] and [`TimerQueue::sleep_us`].
pub struct Sleep<'a, C: Clock> {
    slot: &'a TimerSlot,
    clock: &'a C,
    deadline_us: u64,
}

impl<C: Clock> Future for Sleep<'_, C> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.clock.now_us() >= self.deadline_us {
            self.slot.active.set(false);
            self.slot.waker.set(None);
            return Poll::Ready(());
        }
        self.slot.waker.set(Some(cx.waker().clone()));
        Poll::Pending
    }
}

impl<C: Clock> Drop for Sleep<'_, C> {
    fn drop(&mut self) {
        self.slot.active.set(false);
        self.slot.waker.set(None);
    }
}
