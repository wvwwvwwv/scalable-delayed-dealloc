use std::mem::forget;
use std::panic::catch_unwind;
use std::ptr::null_mut;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use super::collector::{Collector, PrivateState};
use super::link::Link;
use super::ref_counted::RefCounted;
use super::{Guard, Owned, Shared};

/// Private garbage collector to limit the lifetime of allocated memory chunks.
///
/// When the [`PrivateCollector`] is dropped, it performs aggressive reclamation: it deallocates
/// all remaining memory chunks that it has collected without checking for active
/// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) pointers to those chunks.
/// Queued instances become eligible for periodic reclamation after three global epoch
/// advances from their retirement epoch; contention may delay reclamation further. Retirement state
/// is shared across threads and allocated lazily; subsequent publication uses lock-free insertion.
///
/// Dropping the collector acquires the queue mutex, waits for ongoing destruction, and drains
/// remaining instances.
/// Destructors run under that mutex, but never under the collector-chain lock; scanners use `try_lock`.
/// Unwinding destructor panics are caught, but may leave the affected allocation unreclaimed.
///
/// # Recursive reclamation
///
/// Destructors may collect additional instances and drop other private collectors, provided their
/// synchronous destruction dependencies are acyclic. A destructor must not drop its own collecting
/// private collector (including its last owning `Arc`), directly or through other destructors.
/// For example, an X-collected instance dropping Y, whose collected instance drops X, deadlocks when
/// X waits for the original destructor to finish. Waiting for a thread whose private-collector
/// drop waits for the current destructor likewise deadlocks. These cycles are not detected.
/// Ordering between destructors executing on different threads is unspecified.
///
/// # Safety
///
/// Types that do not implement [`Send`] may be collected only if this private collector is
/// used and dropped exclusively on the collecting thread, before its thread-local collector shuts
/// down. Periodic reclamation stays on that thread until another thread collects an instance or
/// the collecting thread shuts down; afterward, any thread may reclaim the collected instances.
/// A thread-confined container must therefore prevent this private collector from escaping its
/// thread. A private collector surviving thread termination must contain only instances safe to
/// drop on another thread.
///
/// Thread-local destructor ordering is not deterministic. A private collector stored in a
/// thread-local variable may be dropped after the thread-local collector has shut down, so that
/// arrangement does not guarantee thread-confined reclamation.
/// See [`collect_owned`](Self::collect_owned) and [`collect_shared`](Self::collect_shared).
#[derive(Debug)]
pub struct PrivateCollector {
    /// Lazily acquired arena state, closed on drop and retired by a scanner.
    state: AtomicPtr<PrivateState>,
    /// Backup garbage bag used if retirement-state initialization unwinds.
    backup_garbage_bag: AtomicPtr<Link>,
}

impl PrivateCollector {
    /// Creates a new [`PrivateCollector`].
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::PrivateCollector;
    ///
    /// let private_collector = PrivateCollector::new();
    /// ```
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: AtomicPtr::new(null_mut()),
            backup_garbage_bag: AtomicPtr::new(null_mut()),
        }
    }

    /// Collects the memory owned by the supplied [`Owned`].
    ///
    /// # Safety
    ///
    /// This method is unsafe because it manually manages the lifetime of the underlying memory. The
    /// caller must ensure that the [`PrivateCollector`] is not dropped while any
    /// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) still point to the memory held by the
    /// [`Owned`].
    ///
    /// Additionally, `T` must implement [`Send`] unless this private collector is used and dropped
    /// exclusively on the collecting thread, before that thread's collector shuts down. Collecting
    /// from another thread or surviving thread termination permits arbitrary threads to reclaim
    /// all collected instances. These requirements are intentionally not enforced at compile time.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::{Guard, Owned, PrivateCollector};
    ///
    /// let private_collector = PrivateCollector::new();
    /// let owned = Owned::new(10);
    ///
    /// unsafe { private_collector.collect_owned(owned, &Guard::new()); }
    /// ```
    #[inline]
    pub unsafe fn collect_owned<T>(&self, owned: Owned<T>, guard: &Guard) {
        let ptr = RefCounted::link_ptr(owned.underlying_ptr()).cast_mut();
        forget(owned);
        self.push(ptr, guard);
    }

    /// Collects the supplied [`Shared`].
    ///
    /// Returns `true` if the last reference was dropped and the memory was successfully collected.
    ///
    /// # Safety
    ///
    /// This method is unsafe because it manually manages the lifetime of the underlying memory. The
    /// caller must ensure that the [`PrivateCollector`] is not dropped while any
    /// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) still point to the memory held by the
    /// [`Shared`].
    ///
    /// Additionally, `T` must implement [`Send`] unless this private collector is used and dropped
    /// exclusively on the collecting thread, before that thread's collector shuts down. Collecting
    /// from another thread or surviving thread termination permits arbitrary threads to reclaim
    /// all collected instances. These requirements are intentionally not enforced at compile time.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::{Guard, PrivateCollector, Shared};
    ///
    /// let private_collector = PrivateCollector::new();
    /// let shared = Shared::new(10);
    ///
    /// let collected = unsafe { private_collector.collect_shared(shared, &Guard::new()) };
    /// assert!(collected);
    /// ```
    #[inline]
    #[must_use]
    pub unsafe fn collect_shared<T>(&self, shared: Shared<T>, guard: &Guard) -> bool {
        let ptr = shared.underlying_ptr();
        forget(shared);

        if unsafe { (*ptr).drop_ref() } {
            self.push(RefCounted::link_ptr(ptr).cast_mut(), guard);
            true
        } else {
            false
        }
    }

    /// Pushes a [`Link`] into the garbage collector.
    #[inline]
    fn push(&self, ptr: *mut Link, guard: &Guard) {
        let (head, tail) = if self.backup_garbage_bag.load(Relaxed).is_null() {
            (ptr, ptr)
        } else {
            self.export_then_splice(ptr)
        };
        if catch_unwind(|| {
            let mut state = self.state.load(Acquire);
            if state.is_null() {
                let candidate = PrivateState::register(guard.collector_ptr());
                match self
                    .state
                    .compare_exchange(null_mut(), candidate, Release, Acquire)
                {
                    Ok(_) => state = candidate,
                    Err(actual) => {
                        // A concurrent first retirement won publication. The private-state
                        // chain may already expose our candidate, so close it and let a
                        // scanner retire it instead of returning its slot immediately.
                        unsafe { (*candidate).close() };
                        state = actual;
                    }
                }
            }
            // Safe borrowing excludes concurrent PrivateCollector::drop; the active
            // guard also protects any registered state encountered during initialization.
            unsafe {
                (*state).register_collector(guard.collector_ptr());
                (*state).push(head, tail, guard.epoch());
            }
            guard.set_has_garbage();
        })
        .is_err()
        {
            self.fallback(head, tail);
        }
    }

    /// Falls back to using the backup garbage bag.
    #[cold]
    #[inline(never)]
    fn fallback(&self, head: *mut Link, tail: *mut Link) {
        #[allow(deprecated)]
        let result = self
            .backup_garbage_bag
            .fetch_update(Release, Relaxed, |ptr| unsafe {
                (*tail).set_next_ptr(ptr, Relaxed);
                Some(head)
            })
            .is_ok();
        debug_assert!(result);
    }

    /// Detaches backup garbage, appends the supplied link, and returns the chain's head and tail.
    #[cold]
    #[inline(never)]
    fn export_then_splice(&self, ptr: *mut Link) -> (*mut Link, *mut Link) {
        #[allow(deprecated)]
        let Ok(head) = self
            .backup_garbage_bag
            .fetch_update(Relaxed, Acquire, |ptr| {
                if ptr.is_null() {
                    None
                } else {
                    Some(null_mut())
                }
            })
        else {
            return (ptr, ptr);
        };

        let mut tail = head;
        loop {
            let next = unsafe { (*tail).next_ptr(Relaxed) };
            if next.is_null() {
                break;
            }
            tail = next;
        }
        unsafe {
            (*tail).set_next_ptr(ptr, Relaxed);
            (head, ptr)
        }
    }
}

impl Default for PrivateCollector {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PrivateCollector {
    #[inline]
    fn drop(&mut self) {
        let state = self.state.swap(null_mut(), Acquire);
        if !state.is_null() {
            let _guard = Guard::new();
            // This collector exclusively owns close. Existing scanners are protected
            // until epoch reclamation invokes the arena-release callback.
            unsafe { (*state).close() };
        }
        let link = self.backup_garbage_bag.swap(null_mut(), Acquire);
        Collector::dealloc(link);
    }
}
