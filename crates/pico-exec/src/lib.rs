#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

mod timer;
#[allow(unsafe_code)]
mod waker;

use core::future::Future;
use core::marker::PhantomPinned;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Context;

use pico_hal_traits::Clock;

pub use timer::{Sleep, TimerQueue, MAX_TIMERS};

/// Maximum number of concurrent tasks held inline in [`Executor`].
pub const MAX_TASKS: usize = 32;

/// Error returned by executor and timer pool operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecError {
    TaskFull,
    TimerFull,
    NotFound,
}

/// Generation-tagged handle referencing a spawned task slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskHandle {
    slot: u8,
    generation: u32,
}

impl TaskHandle {
    /// Returns the zero-based task slot index (`0..32`).
    pub fn slot_index(&self) -> usize {
        usize::from(self.slot)
    }

    /// Returns the slot generation used to reject stale cancellation handles.
    pub fn generation(&self) -> u32 {
        self.generation
    }
}

/// Statistics returned from a single [`Executor::poll_once`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollSummary {
    pub polled: usize,
    pub completed: usize,
    pub timers_fired: usize,
    pub next_deadline_us: Option<u64>,
}

struct ExecutorProj<'a, F> {
    tasks: &'a mut [Option<F>; MAX_TASKS],
    generations: &'a mut [u32; MAX_TASKS],
    ready_flags: &'a [AtomicBool; MAX_TASKS],
    ready_mask: &'a mut u32,
    active_count: &'a mut usize,
}

/// Fixed-capacity stackless async executor using inline static task storage.
pub struct Executor<F> {
    tasks: [Option<F>; MAX_TASKS],
    generations: [u32; MAX_TASKS],
    ready_flags: [AtomicBool; MAX_TASKS],
    ready_mask: u32,
    active_count: usize,
    _pin: PhantomPinned,
}

impl<F: Future<Output = ()>> Default for Executor<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: Future<Output = ()>> Executor<F> {
    /// Creates an empty executor ready to be pinned.
    pub const fn new() -> Self {
        Self {
            tasks: [const { None }; MAX_TASKS],
            generations: [0; MAX_TASKS],
            ready_flags: [const { AtomicBool::new(false) }; MAX_TASKS],
            ready_mask: 0,
            active_count: 0,
            _pin: PhantomPinned,
        }
    }

    /// Returns the number of tasks currently allocated in the slab.
    pub fn active_count(&self) -> usize {
        self.active_count
    }

    #[allow(unsafe_code)]
    fn project(self: Pin<&mut Self>) -> ExecutorProj<'_, F> {
        // SAFETY: The caller holds `Pin<&mut Self>`. `project` exposes `&mut` to `tasks`,
        // which are only ever accessed via `Pin::new_unchecked` in place without moving them.
        let this = unsafe { self.get_unchecked_mut() };
        ExecutorProj {
            tasks: &mut this.tasks,
            generations: &mut this.generations,
            ready_flags: &this.ready_flags,
            ready_mask: &mut this.ready_mask,
            active_count: &mut this.active_count,
        }
    }

    /// Spawns a future into the static 32-slot task table and schedules it for polling.
    pub fn spawn(self: Pin<&mut Self>, future: F) -> Result<TaskHandle, ExecError> {
        let proj = self.project();
        for (idx, ((slot, gen_num), flag)) in proj
            .tasks
            .iter_mut()
            .zip(proj.generations.iter_mut())
            .zip(proj.ready_flags.iter())
            .enumerate()
        {
            if slot.is_none() {
                *gen_num = gen_num.wrapping_add(1);
                *slot = Some(future);
                flag.store(true, Ordering::Release);
                *proj.active_count += 1;
                return Ok(TaskHandle {
                    slot: idx as u8,
                    generation: *gen_num,
                });
            }
        }
        Err(ExecError::TaskFull)
    }

    /// Cancels and drops a running task referenced by `handle`.
    pub fn cancel(self: Pin<&mut Self>, handle: TaskHandle) -> Result<(), ExecError> {
        let proj = self.project();
        let target_slot = usize::from(handle.slot);
        let mut outcome = Err(ExecError::NotFound);

        for (idx, ((slot, gen_num), flag)) in proj
            .tasks
            .iter_mut()
            .zip(proj.generations.iter_mut())
            .zip(proj.ready_flags.iter())
            .enumerate()
        {
            let is_match = idx == target_slot && slot.is_some();
            if is_match && *gen_num == handle.generation {
                *slot = None;
                flag.store(false, Ordering::Release);
                *proj.ready_mask &= !(1u32 << idx);
                *proj.active_count -= 1;
                outcome = Ok(());
            }
        }

        outcome
    }

    /// Folds pending atomic wake flags into the internal 32-bit ready bitmap.
    pub fn sync_ready_mask(self: Pin<&mut Self>) -> u32 {
        let proj = self.project();
        sync_flags_into_mask(proj.ready_flags, proj.ready_mask)
    }

    /// Fires expired timers and polls every currently ready task once.
    #[allow(unsafe_code)]
    pub fn poll_once(self: Pin<&mut Self>, clock: &dyn Clock, timers: &TimerQueue) -> PollSummary {
        let (timers_fired, next_deadline_us) = timers.fire_expired(clock.now_us());
        let proj = self.project();
        let mask = sync_flags_into_mask(proj.ready_flags, proj.ready_mask);
        *proj.ready_mask = 0;

        let mut polled = 0usize;
        let mut completed = 0usize;

        for (idx, (slot, flag)) in proj
            .tasks
            .iter_mut()
            .zip(proj.ready_flags.iter())
            .enumerate()
        {
            let bit = 1u32 << idx;
            if (mask & bit) != 0 {
                if let Some(fut) = slot.as_mut() {
                    let task_waker = waker::make_waker(flag);
                    let mut cx = Context::from_waker(&task_waker);
                    // SAFETY: `fut` stays pinned inside `self.tasks` until replaced with `None`.
                    let pinned_fut = unsafe { Pin::new_unchecked(fut) };
                    polled += 1;
                    if pinned_fut.poll(&mut cx).is_ready() {
                        *slot = None;
                        *proj.active_count -= 1;
                        completed += 1;
                    }
                }
            }
        }

        PollSummary {
            polled,
            completed,
            timers_fired,
            next_deadline_us,
        }
    }

    /// Repeatedly calls [`Executor::poll_once`] until no tasks are ready or `max_rounds` elapses.
    pub fn run_until_idle(
        mut self: Pin<&mut Self>,
        clock: &dyn Clock,
        timers: &TimerQueue,
        max_rounds: usize,
    ) -> usize {
        let mut rounds = 0usize;
        while rounds < max_rounds {
            let summary = self.as_mut().poll_once(clock, timers);
            if summary.polled == 0 {
                break;
            }
            rounds += 1;
        }
        rounds
    }
}

fn sync_flags_into_mask(ready_flags: &[AtomicBool; MAX_TASKS], ready_mask: &mut u32) -> u32 {
    for (idx, flag) in ready_flags.iter().enumerate() {
        if flag.load(Ordering::Acquire) {
            flag.store(false, Ordering::Release);
            *ready_mask |= 1u32 << idx;
        }
    }
    *ready_mask
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use core::pin::pin;
    use core::task::{Poll, Waker};
    use std::sync::{Arc, Mutex};
    use std::task::Wake;
    use std::vec::Vec;

    use super::*;

    struct TestClock {
        now_us: Cell<u64>,
        wall_secs: Option<u64>,
    }

    impl TestClock {
        fn new(now_us: u64) -> Self {
            Self {
                now_us: Cell::new(now_us),
                wall_secs: None,
            }
        }

        fn set_us(&self, now_us: u64) {
            self.now_us.set(now_us);
        }
    }

    impl Clock for TestClock {
        fn now_us(&self) -> u64 {
            self.now_us.get()
        }

        fn wall_epoch_secs(&self) -> Option<u64> {
            self.wall_secs
        }

        fn set_wall_epoch_secs(&mut self, epoch_secs: u64) {
            self.wall_secs = Some(epoch_secs);
        }
    }

    enum TestTask<'a> {
        Immediate(&'a Cell<usize>),
        WaitExternal {
            ready: &'a Cell<bool>,
            waker_slot: &'a RefCell<Option<Waker>>,
            done: &'a Cell<bool>,
        },
        TimerStep {
            id: u8,
            log: &'a RefCell<[u8; 4]>,
            log_idx: &'a Cell<usize>,
            sleep: Sleep<'a, TestClock>,
        },
        SelfWakeForever(&'a Cell<usize>),
    }

    impl Future for TestTask<'_> {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match self.get_mut() {
                TestTask::Immediate(counter) => {
                    counter.set(counter.get() + 1);
                    Poll::Ready(())
                }
                TestTask::WaitExternal {
                    ready,
                    waker_slot,
                    done,
                } => {
                    if ready.get() {
                        done.set(true);
                        Poll::Ready(())
                    } else {
                        *waker_slot.borrow_mut() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                }
                TestTask::TimerStep {
                    id,
                    log,
                    log_idx,
                    sleep,
                } => match Pin::new(sleep).poll(cx) {
                    Poll::Ready(()) => {
                        let i = log_idx.get();
                        log.borrow_mut()[i] = *id;
                        log_idx.set(i + 1);
                        Poll::Ready(())
                    }
                    Poll::Pending => Poll::Pending,
                },
                TestTask::SelfWakeForever(counter) => {
                    counter.set(counter.get() + 1);
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }
    }

    #[test]
    fn spawn_capacity_reuse_and_handle_cancel() {
        let clock = TestClock::new(0);
        let timers = TimerQueue::default();
        let ready = Cell::new(false);
        let waker_slot = RefCell::new(None);
        let done = Cell::new(false);
        let counter = Cell::new(0usize);

        let mut exec = pin!(Executor::<TestTask<'_>>::default());
        let mut handles = Vec::new();
        for _ in 0..MAX_TASKS {
            let h = exec
                .as_mut()
                .spawn(TestTask::WaitExternal {
                    ready: &ready,
                    waker_slot: &waker_slot,
                    done: &done,
                })
                .unwrap();
            handles.push(h);
        }
        assert_eq!(exec.as_ref().get_ref().active_count(), 32);
        assert_eq!(
            exec.as_mut().spawn(TestTask::Immediate(&counter)),
            Err(ExecError::TaskFull)
        );

        let first = handles[0];
        assert_eq!(first.slot_index(), 0);
        assert_eq!(first.generation(), 1);
        assert_eq!(exec.as_mut().cancel(first), Ok(()));
        assert_eq!(exec.as_ref().get_ref().active_count(), 31);
        assert_eq!(exec.as_mut().cancel(first), Err(ExecError::NotFound));

        let reused = exec.as_mut().spawn(TestTask::Immediate(&counter)).unwrap();
        assert_eq!(reused.slot_index(), 0);
        assert_eq!(reused.generation(), 2);
        assert_eq!(exec.as_mut().cancel(first), Err(ExecError::NotFound));

        assert_ne!(exec.as_mut().sync_ready_mask(), 0);
        let summary = exec.as_mut().poll_once(&clock, &timers);
        assert_eq!(summary.polled, 32);
        assert_eq!(summary.completed, 1);
        assert_eq!(counter.get(), 1);
    }

    #[test]
    fn external_waker_clone_wake_and_stale_wakeup() {
        let clock = TestClock::new(0);
        let timers = TimerQueue::new();
        let ready = Cell::new(false);
        let waker_slot = RefCell::new(None);
        let done = Cell::new(false);

        let mut exec = pin!(Executor::<TestTask<'_>>::new());
        let handle = exec
            .as_mut()
            .spawn(TestTask::WaitExternal {
                ready: &ready,
                waker_slot: &waker_slot,
                done: &done,
            })
            .unwrap();
        assert_eq!(exec.as_mut().run_until_idle(&clock, &timers, 10), 1);
        assert!(!done.get());

        let w1 = waker_slot.borrow().clone().unwrap();
        let w2 = w1.clone();
        drop(w1);
        ready.set(true);
        w2.wake();

        let summary = exec.as_mut().poll_once(&clock, &timers);
        assert_eq!(summary.polled, 1);
        assert_eq!(summary.completed, 1);
        assert!(done.get());

        // Waking a stale waker for an already-completed slot skips the None slot cleanly.
        let stale = waker_slot.borrow().clone().unwrap();
        stale.wake();
        let after = exec.as_mut().poll_once(&clock, &timers);
        assert_eq!(after.polled, 0);
        assert_eq!(exec.as_mut().cancel(handle), Err(ExecError::NotFound));
    }

    #[test]
    fn timer_queue_capacity_ordering_unpolled_and_drop() {
        let clock = TestClock::new(0);
        let timers = TimerQueue::new();
        let log = RefCell::new([0u8; 4]);
        let log_idx = Cell::new(0usize);

        let s1 = timers.sleep_until(&clock, 300).unwrap();
        let s2 = timers.sleep_until(&clock, 100).unwrap();
        let s3 = timers.sleep_until(&clock, 200).unwrap();
        let s4 = timers.sleep_us(&clock, 500).unwrap();
        let s5 = timers.sleep_us(&clock, 400).unwrap();
        let s6 = timers.sleep_us(&clock, 600).unwrap();
        assert_eq!(timers.active_count(), 6);

        let temp_sleep = timers.sleep_us(&clock, 700).unwrap();
        assert_eq!(timers.active_count(), 7);
        drop(temp_sleep);
        assert_eq!(timers.active_count(), 6);

        let mut exec = pin!(Executor::<TestTask<'_>>::new());
        exec.as_mut()
            .spawn(TestTask::TimerStep {
                id: 1,
                log: &log,
                log_idx: &log_idx,
                sleep: s1,
            })
            .unwrap();
        exec.as_mut()
            .spawn(TestTask::TimerStep {
                id: 2,
                log: &log,
                log_idx: &log_idx,
                sleep: s2,
            })
            .unwrap();
        exec.as_mut()
            .spawn(TestTask::TimerStep {
                id: 3,
                log: &log,
                log_idx: &log_idx,
                sleep: s3,
            })
            .unwrap();

        let s = exec.as_mut().poll_once(&clock, &timers);
        assert_eq!(s.polled, 3);
        assert_eq!(s.completed, 0);
        assert_eq!(s.timers_fired, 0);
        assert_eq!(s.next_deadline_us, Some(100));

        clock.set_us(300);
        let s = exec.as_mut().poll_once(&clock, &timers);
        assert_eq!(s.timers_fired, 3);
        assert_eq!(s.polled, 3);
        assert_eq!(s.completed, 3);
        assert_eq!(s.next_deadline_us, Some(400));

        // Expired unpolled timers (no wakers stored) still fire and clean up.
        clock.set_us(1000);
        let (fired_unpolled, next) = timers.fire_expired(1000);
        assert_eq!(fired_unpolled, 3);
        assert_eq!(next, None);
        drop(s4);
        drop(s5);
        drop(s6);

        let mut held = Vec::new();
        for i in 0..MAX_TIMERS {
            held.push(timers.sleep_us(&clock, i as u64 + 10).unwrap());
        }
        assert!(matches!(
            timers.sleep_us(&clock, 1),
            Err(ExecError::TimerFull)
        ));
        let mut tok = None;
        assert_eq!(
            timers.arm_or_update(&mut tok, 100, Waker::noop().clone()),
            Err(ExecError::TimerFull)
        );
        held.clear();

        // arm_or_update allocates, updates existing active slot, cancels cleanly, and reallocates.
        timers
            .arm_or_update(&mut tok, 200, Waker::noop().clone())
            .unwrap();
        assert_eq!(timers.active_count(), 1);
        timers
            .arm_or_update(&mut tok, 300, Waker::noop().clone())
            .unwrap();
        assert_eq!(timers.active_count(), 1);
        timers.cancel_token(&mut tok);
        assert_eq!(timers.active_count(), 0);
        timers.cancel_token(&mut tok);
        timers
            .arm_or_update(&mut tok, 50, Waker::noop().clone())
            .unwrap();
        let (fired_tok, _) = timers.fire_expired(50);
        assert_eq!(fired_tok, 1);
        // Re-arm after slot already fired (active == false with stale Some(idx)).
        timers
            .arm_or_update(&mut tok, 90, Waker::noop().clone())
            .unwrap();
        assert_eq!(timers.active_count(), 1);
        timers.cancel_token(&mut tok);
    }

    #[test]
    fn timer_fires_in_strict_deadline_order() {
        struct OrderWake {
            log: Arc<Mutex<Vec<u8>>>,
            id: u8,
        }
        impl Wake for OrderWake {
            fn wake(self: Arc<Self>) {
                self.log.lock().unwrap().push(self.id);
            }
        }

        let clock = TestClock::new(0);
        let timers = TimerQueue::new();
        let log = Arc::new(Mutex::new(Vec::new()));

        let mut s300 = pin!(timers.sleep_until(&clock, 300).unwrap());
        let mut s100 = pin!(timers.sleep_until(&clock, 100).unwrap());
        let mut s200 = pin!(timers.sleep_until(&clock, 200).unwrap());

        for (s, id) in [
            (s300.as_mut(), 30u8),
            (s100.as_mut(), 10u8),
            (s200.as_mut(), 20u8),
        ] {
            let waker = Waker::from(Arc::new(OrderWake {
                log: Arc::clone(&log),
                id,
            }));
            let mut cx = Context::from_waker(&waker);
            assert!(s.poll(&mut cx).is_pending());
        }

        clock.set_us(500);
        let (fired, _) = timers.fire_expired(500);
        assert_eq!(fired, 3);
        assert_eq!(log.lock().unwrap().as_slice(), &[10, 20, 30]);
    }

    #[test]
    fn run_until_idle_stops_at_max_rounds() {
        let clock = TestClock::new(0);
        let timers = TimerQueue::new();
        let counter = Cell::new(0usize);

        let mut exec = pin!(Executor::<TestTask<'_>>::new());
        exec.as_mut()
            .spawn(TestTask::SelfWakeForever(&counter))
            .unwrap();
        let rounds = exec.as_mut().run_until_idle(&clock, &timers, 5);
        assert_eq!(rounds, 5);
        assert_eq!(counter.get(), 5);
        assert_eq!(PollSummary::default().polled, 0);
    }
}
