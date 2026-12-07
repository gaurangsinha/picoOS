use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{RawWaker, RawWakerVTable, Waker};

static VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref, drop_waker);

/// Creates a `Waker` backed by an `AtomicBool` ready flag owned by a pinned `Executor`.
pub(crate) fn make_waker(flag: &AtomicBool) -> Waker {
    let ptr = core::ptr::from_ref(flag).cast::<()>();
    // SAFETY: `ptr` points to an `AtomicBool` inside a pinned `Executor` slot whose lifetime
    // outlives normal polls, and `wake_by_ref` only performs an atomic store without moving data.
    unsafe { Waker::from_raw(RawWaker::new(ptr, &VTABLE)) }
}

#[allow(unsafe_code)]
unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
    RawWaker::new(ptr, &VTABLE)
}

#[allow(unsafe_code)]
unsafe fn wake_waker(ptr: *const ()) {
    // SAFETY: Caller upholds the `make_waker` contract for `ptr`.
    unsafe { wake_by_ref(ptr) };
}

#[allow(unsafe_code)]
unsafe fn wake_by_ref(ptr: *const ()) {
    // SAFETY: `ptr` was produced by `core::ptr::from_ref::<AtomicBool>` in `make_waker`.
    let flag = unsafe { &*ptr.cast::<AtomicBool>() };
    flag.store(true, Ordering::Release);
}

#[allow(unsafe_code)]
unsafe fn drop_waker(_ptr: *const ()) {}
