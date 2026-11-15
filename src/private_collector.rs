use std::mem::{align_of, forget};
use std::panic::catch_unwind;
use std::ptr::null_mut;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use super::collector::{Collector, PrivateState};
use super::link::Link;
use super::ref_counted::RefCounted;
use super::utils::drop_panic_error;
use super::{Guard, Owned, Shared};

/// Private garbage collector to limit the lifetime of allocated memory chunks.
///
/// When the [`PrivateCollector`] is dropped, it performs aggressive reclamation: it deallocates
/// all remaining memory chunks that it has collected without checking for active
/// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) pointers to those chunks.
/// Queued instances become eligible for periodic reclamation after three global epoch
/// advances from their retirement epoch; contention may delay reclamation further.
/// Periodic reclamation requires that each thread that first pushes into an empty epoch bucket
/// continues creating and dropping guards, or shuts down. Guards on other threads alone need not
/// drive reclamation while that first pushing thread remains alive but idle.
///
/// # Recursive reclamation
///
/// Destructors may collect additional instances and drop other private collectors, provided their
/// synchronous destruction dependencies are acyclic. A destructor must not drop its own collecting
/// [`PrivateCollector`] directly or through other destructors.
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
    /// Lazily acquired arena states, closed on drop and retired by a scanner.
    states: [AtomicPtr<PrivateState>; 4],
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
            states: [const { AtomicPtr::new(null_mut()) }; 4],
            backup_garbage_bag: AtomicPtr::new(null_mut()),
        }
    }

    /// Collects the memory owned by the supplied [`Owned`].
    ///
    /// # Safety
    ///
    /// This method is unsafe because it manually manages the lifetime of the underlying memory. The
    /// caller must ensure that the [`PrivateCollector`] is not dropped while any
    /// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) pointers still point to the memory held by the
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
    /// [`Ptr`](super::Ptr) or [`RawPtr`](super::RawPtr) pointers still point to the memory held by the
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
        if let Err(payload) = catch_unwind(|| {
            // Ignore alignment bits and mix higher bits for a stable per-thread shard.
            let address = guard.collector_ptr().as_ptr().addr() / align_of::<Collector>();
            let slot = &self.states[(address ^ (address >> 4)) & 3];
            let mut state = slot.load(Acquire);
            if state.is_null() {
                let candidate = PrivateState::register(guard.collector_ptr());
                match slot.compare_exchange(null_mut(), candidate, Release, Acquire) {
                    Ok(_) => state = candidate,
                    Err(actual) => {
                        PrivateState::close(candidate);
                        state = actual;
                    }
                }
            }
            // Safe borrowing excludes concurrent PrivateCollector::drop; the active
            // guard also protects any registered state encountered during initialization.
            unsafe {
                (*state).register_collector(guard.collector_ptr());
                if (*state).push(head, tail, guard.epoch()) {
                    // The first pusher drives scanning until this bucket is reclaimed.
                    guard.set_has_garbage();
                }
            }
        }) {
            self.fallback(head, tail);
            drop_panic_error(payload);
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
        for slot in &self.states {
            let state = slot.swap(null_mut(), Acquire);
            if !state.is_null() {
                PrivateState::close(state);
            }
        }
        let link = self.backup_garbage_bag.swap(null_mut(), Acquire);
        Collector::dealloc(link);
    }
}
