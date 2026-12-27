use std::panic::{RefUnwindSafe, UnwindSafe};
use std::ptr::NonNull;

use super::Epoch;
use super::collector::Collector;
use super::link::DeferredClosure;

/// [`Guard`] protects memory accessed through atomic pointers in the current thread.
///
/// It allows reading [`AtomicOwned`](super::AtomicOwned), [`AtomicShared`](super::AtomicShared),
/// and [`AtomicRaw`](super::AtomicRaw) while keeping the underlying instance pinned.
///
/// An active guard pins the epoch announced by its thread. The global epoch may advance once,
/// but cannot advance again until that thread drops all its guards and becomes quiescent.
/// This prevents reclamation of retired memory still reachable through the guard.
#[derive(Debug)]
pub struct Guard {
    /// Thread-local collector pinned by this guard.
    collector_ptr: NonNull<Collector>,
}

impl Guard {
    /// Creates a new [`Guard`].
    ///
    /// If the thread-local garbage collector cannot be allocated, the guard is registered with an
    /// atomic global fallback reader counter instead.
    ///
    /// # Panics
    ///
    /// Panics if the maximum number of [`Guard`] instances in a thread, `u32::MAX`, is exceeded.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    /// ```
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        let collector_ptr = Collector::current();
        Collector::new_guard(collector_ptr);
        Self { collector_ptr }
    }

    /// Returns the current global epoch while this guard keeps the thread pinned.
    ///
    /// The returned epoch can be one advance ahead of the thread's announced epoch.
    /// Normal garbage bags require three rotations across observed epochs before reclamation;
    /// the value returned here does not itself guarantee destruction.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::{Guard, Owned};
    /// use std::sync::atomic::AtomicBool;
    /// use std::sync::atomic::Ordering::Relaxed;
    ///
    /// static DROPPED: AtomicBool = AtomicBool::new(false);
    ///
    /// struct D(&'static AtomicBool);
    ///
    /// impl Drop for D {
    ///     fn drop(&mut self) {
    ///         self.0.store(true, Relaxed);
    ///     }
    /// }
    ///
    /// let owned = Owned::new(D(&DROPPED));
    ///
    /// let epoch_before = Guard::new().epoch();
    ///
    /// drop(owned);
    /// assert!(!DROPPED.load(Relaxed));
    ///
    /// while Guard::new().epoch() == epoch_before {
    ///     assert!(!DROPPED.load(Relaxed));
    /// }
    ///
    /// while Guard::new().epoch() == epoch_before.next() {
    ///     assert!(!DROPPED.load(Relaxed));
    /// }
    ///
    /// while Guard::new().epoch() == epoch_before.next().next() {
    ///     assert!(!DROPPED.load(Relaxed));
    /// }
    ///
    /// assert!(DROPPED.load(Relaxed));
    /// assert_eq!(Guard::new().epoch(), epoch_before.next().next().next());
    /// ```
    #[inline]
    #[must_use]
    pub fn epoch(&self) -> Epoch {
        Collector::current_epoch()
    }

    /// Returns `true` if the thread-local garbage collector may contain garbage.
    ///
    /// This method may return `true` even when no garbage exists if
    /// [`set_has_garbage`](Self::set_has_garbage) was recently called.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::{Guard, Shared};
    ///
    /// let guard = Guard::new();
    ///
    /// assert!(!guard.has_garbage());
    ///
    /// drop(Shared::new(1_usize));
    /// assert!(guard.has_garbage());
    /// ```
    #[inline]
    #[must_use]
    pub fn has_garbage(&self) -> bool {
        Collector::has_garbage(self.collector_ptr)
    }

    /// Sets the garbage flag to allow the thread to advance the global epoch.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    ///
    /// assert!(!guard.has_garbage());
    /// guard.set_has_garbage();
    /// assert!(guard.has_garbage());
    /// ```
    #[inline]
    pub fn set_has_garbage(&self) {
        Collector::set_has_garbage(self.collector_ptr);
    }

    /// Signals to the [`Guard`] that it should try to advance to a new epoch when dropped.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    ///
    /// let epoch = guard.epoch();
    /// guard.accelerate();
    ///
    /// drop(guard);
    ///
    /// assert_ne!(epoch, Guard::new().epoch());
    /// ```
    #[inline]
    pub fn accelerate(&self) {
        Collector::accelerate(self.collector_ptr);
    }

    /// Executes the supplied closure at a later point in time.
    ///
    /// The closure is guaranteed to execute after all [`Guard`] instances present when the method
    /// was invoked have been dropped, though the exact timing is non-deterministic.
    ///
    /// The closure may execute on a different thread, so it must implement [`Send`] and must not
    /// contain non-static references.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    /// guard.defer_execute(|| println!("deferred"));
    /// ```
    #[inline]
    pub fn defer_execute<F: Send + 'static + FnOnce()>(&self, f: F) {
        Collector::collect(self.collector_ptr, DeferredClosure::alloc(f));
    }

    /// Returns a pointer to the [`Collector`].
    #[inline]
    pub(super) const fn collector_ptr(&self) -> NonNull<Collector> {
        self.collector_ptr
    }
}

impl Default for Guard {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Guard {
    #[inline]
    fn drop(&mut self) {
        Collector::end_guard(self.collector_ptr);
    }
}

impl RefUnwindSafe for Guard {}

impl UnwindSafe for Guard {}
