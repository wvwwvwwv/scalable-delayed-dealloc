//! Shared utilities.

use std::any::Any;
use std::mem::{ManuallyDrop, forget};
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Executes a callback with its captured value when the scope exits.
pub(super) struct Defer<T, F: FnOnce(T)> {
    /// Captured value and callback.
    drop_callback: ManuallyDrop<(T, F)>,
}

impl<T, F: FnOnce(T)> Defer<T, F> {
    /// Creates a [`Defer`].
    #[inline]
    pub(super) const fn new(captured: T, drop_callback: F) -> Self {
        Self {
            drop_callback: ManuallyDrop::new((captured, drop_callback)),
        }
    }

    /// Returns a mutable reference to the captured value.
    #[inline]
    pub(super) fn val(&mut self) -> &mut T {
        &mut self.drop_callback.0
    }
}

impl<T, F: FnOnce(T)> Drop for Defer<T, F> {
    #[inline]
    fn drop(&mut self) {
        let (captured, callback) = unsafe { ManuallyDrop::take(&mut self.drop_callback) };
        callback(captured);
    }
}

/// Runs cleanup without propagating panics or panic-payload destruction failures.
#[inline]
pub(super) fn ignore_panic<F: FnOnce()>(cleanup: F) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(cleanup)) {
        drop_panic_error(payload);
    }
}

/// Drops a panic payload, leaking any new payload if its destructor also panics.
#[inline]
pub(super) fn drop_panic_error(payload: Box<dyn Any + Send>) {
    let _ = catch_unwind(AssertUnwindSafe(|| drop(payload))).map_err(forget);
}

