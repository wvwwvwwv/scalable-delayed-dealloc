use std::ops::Deref;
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
    /// Thread-local collector associated with this guard.
    collector_ptr: NonNull<Collector>,
}

/// A [`Guard`] that can be sent to another thread.
///
/// [`SendGuard`] protects memory accessed through atomic pointers, like [`Guard`]; however, its
/// protection is not tied to the thread that created it. It is backed by a [`Guard`] registered
/// with the global reader counter, which may experience contention when many threads create or drop
/// [`SendGuard`] concurrently.
///
/// Apart from contention on the atomic counter, as long as any [`SendGuard`] exists, the global
/// epoch cannot advance and no values in garbage queues become reclaimable. Keep the [`SendGuard`]
/// alive only for a short time.
#[derive(Debug)]
pub struct SendGuard {
    /// Global [`Guard`] owned by this [`SendGuard`].
    guard: Guard,
}

impl Guard {
    /// Creates a new [`Guard`].
    ///
    /// If the thread-local garbage collector cannot be allocated, the [`Guard`] is instead
    /// registered with the global reader counter.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    /// assert!(!guard.is_global());
    /// ```
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        let collector_ptr = Collector::current();
        Collector::new_guard(collector_ptr);
        Self { collector_ptr }
    }

    /// Creates a new [`Guard`] registered with the global reader counter.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new_global();
    /// assert!(guard.is_global());
    /// ```
    #[inline]
    #[must_use]
    pub fn new_global() -> Self {
        let collector_ptr = Collector::invalid();
        Collector::new_guard(collector_ptr);
        Self { collector_ptr }
    }

    /// Returns `true` if the [`Guard`] is registered with the global reader counter.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Guard;
    ///
    /// let guard = Guard::new();
    /// assert!(!guard.is_global());
    /// ```
    #[inline]
    #[must_use]
    pub fn is_global(&self) -> bool {
        self.collector_ptr == Collector::invalid()
    }

    /// Returns the current global epoch while this [`Guard`] is active.
    ///
    /// The returned epoch can be ahead of the thread's announced epoch. A retired value can be
    /// safely dropped once the global epoch advances by three.
    ///
    /// The same [`Guard`] can return different epoch values. In this case, this thread may not be
    /// adequately synchronized with other producer threads, so dropping a retired value may need
    /// additional synchronization.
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
    /// let mut current_epoch = epoch_before;
    ///
    /// for _ in 0..4 {
    ///     while Guard::new().epoch() == current_epoch {
    ///         assert!(!DROPPED.load(Relaxed));
    ///     }
    ///     current_epoch = current_epoch.next();
    /// }
    ///
    /// assert!(DROPPED.load(Relaxed));
    /// assert_eq!(Guard::new().epoch(), current_epoch);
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
    /// This method always returns `false` if the [`Guard`] is registered with the global reader
    /// counter.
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

    /// Marks the thread as having garbage.
    ///
    /// The countdown for epoch advancement begins even if the garbage bags are empty. If it is a
    /// global [`Guard`], this forces every normal [`Guard`] to try epoch advancement.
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
    /// If it is a global [`Guard`], this forces every normal [`Guard`] to try epoch advancement.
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
    /// The closure may execute on a different thread, so it must be [`Send`] and `'static`.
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

impl SendGuard {
    /// Creates a new [`SendGuard`] registered with the global reader counter.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::SendGuard;
    ///
    /// let send_guard = SendGuard::new();
    /// assert!(send_guard.is_global());
    /// ```
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            guard: Guard::new_global(),
        }
    }
}

impl Default for SendGuard {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl AsRef<Guard> for SendGuard {
    #[inline]
    fn as_ref(&self) -> &Guard {
        &self.guard
    }
}

impl Deref for SendGuard {
    type Target = Guard;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

unsafe impl Send for SendGuard {}
