use std::cell::UnsafeCell;
use std::mem::{ManuallyDrop, forget, offset_of};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull, null, null_mut, replace};
use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::fence;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8};

#[cfg(feature = "loom")]
use loom::sync::atomic::fence;

use super::arena;
use super::link::Link;
use super::{Epoch, Tag};

/// [`Collector`] is a garbage collector that reclaims retired memory chunks in the thread
/// when they are globally unreachable.
#[repr(align(128))]
pub(super) struct Collector {
    /// The current state of the collector.
    state: AtomicU8,
    /// The last known epoch value for this collector.
    epoch: Epoch,
    /// Number of operations to trigger an attempt to update the global epoch.
    next_epoch_update: u8,
    /// Slot in the arena allocator.
    arena_slot: u8,
    /// Number of active readers.
    num_readers: u32,
    /// Garbage bag.
    bag: GarbageBag,
    /// Pointer to the next [`Collector`].
    next: AtomicPtr<Self>,
    /// Link to the next memory chunk.
    link: Link,
}

/// Global epoch, thread-local collector chain, and shared private retirement chain.
#[derive(Default)]
pub(super) struct CollectorRoot {
    /// Global epoch.
    epoch: AtomicU8,
    /// Linked list head.
    collectors: AtomicPtr<Collector>,
    /// Private-state list head. Insertion is lock-free; removal uses the collector-chain lock.
    private_states: AtomicPtr<PrivateState>,
}

/// Private retirement is thread-confined until accepted by multiple collectors or orphaned.
#[repr(align(128))]
pub(super) struct PrivateState {
    /// Exclusive reclaiming collector, or null once cross-thread reclamation is allowed.
    collector: AtomicPtr<Collector>,
    /// Retired links grouped by epoch.
    garbage_bags: [AtomicPtr<Link>; 4],
    /// Detached ready chains, kept separate to avoid tail walks under the chain lock.
    queues: Mutex<[*mut Link; 4]>,
    /// Whether ready links or their reclamation callbacks remain; updated under the queue mutex.
    has_queued: AtomicBool,
    /// Slot in the private-state arena, or `u8::MAX` for a heap allocation.
    arena_slot: u8,
    /// Published after synchronous close completes; a scanner then retires this state.
    closed: AtomicBool,
    /// Pointer to the next private state; separate from the retirement link.
    next: AtomicPtr<Self>,
    /// Retires the state itself through the scanning collector.
    link: Link,
}

/// [`Defer`] executes a closure when the scope exits.
struct Defer<T, F: FnOnce(T)> {
    /// Captured value and scope-exit callback.
    drop_callback: ManuallyDrop<(T, F)>,
}

/// Garbage bag that temporarily stores memory chunks that are potentially accessible.
struct GarbageBag {
    /// Pointer to the previous garbage queue.
    prev: *mut Link,
    /// Pointer to the current garbage queue.
    current: *mut Link,
    /// Pointer to the next garbage queue.
    next: *mut Link,
}

/// [`CollectorAnchor`] helps allocate and clean up the thread-local [`Collector`].
struct CollectorAnchor;

impl Collector {
    /// The number of quiescent states before triggering an epoch update.
    const CADENCE: u8 = 1_u8 << 7;

    /// Represents a quiescent state.
    const INACTIVE: u8 = Epoch::NUM_EPOCHS;

    /// Represents a terminated or invalid thread state.
    const INVALID: u8 = Epoch::NUM_EPOCHS << 1;

    /// Creates a new [`Collector`].
    #[inline]
    pub(super) const fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::INACTIVE),
            epoch: Epoch::from_u8(0),
            next_epoch_update: Self::CADENCE,
            arena_slot: u8::MAX,
            num_readers: 0,
            bag: GarbageBag::new(),
            next: AtomicPtr::new(null_mut()),
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Resets the [`Collector`] for reuse.
    #[inline]
    pub(super) fn reset(&mut self, arena_slot: u8) {
        debug_assert!(self.bag.is_empty());

        self.state.store(Self::INACTIVE, Relaxed);
        self.next_epoch_update = Self::CADENCE;
        self.arena_slot = arena_slot;
    }

    /// Returns the arena block index, or `u8::MAX` for a heap allocation.
    #[inline]
    pub(super) const fn slot(&self) -> u8 {
        self.arena_slot
    }

    /// Accelerates garbage collection.
    #[inline]
    pub(super) const fn accelerate(this_ptr: NonNull<Self>) {
        unsafe {
            (*this_ptr.as_ptr()).next_epoch_update = 0;
        }
    }

    /// Returns the [`Collector`] attached to the current thread.
    #[inline]
    pub(super) fn current() -> NonNull<Self> {
        LOCAL_COLLECTOR.with(|local_collector| {
            let local_ptr = local_collector.get();
            unsafe {
                NonNull::new(*local_ptr).unwrap_or_else(|| {
                    let this_ptr = COLLECTOR_ANCHOR.with(CollectorAnchor::alloc);
                    (*local_ptr) = this_ptr.as_ptr();
                    this_ptr
                })
            }
        })
    }

    /// Registers a guard, panicking if the reader count is already `u32::MAX`.
    #[inline]
    pub(super) fn new_guard(this_ptr: NonNull<Self>) {
        unsafe {
            if (*this_ptr.as_ptr()).num_readers == 0 {
                debug_assert_eq!(
                    (*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE,
                    Self::INACTIVE
                );
                (*this_ptr.as_ptr()).num_readers = 1;

                // The epoch value may be any value from the last guard creation in this thread
                // to the most recent value of `GLOBAL_ROOT.epoch`.
                let new_epoch = Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed));

                // Every epoch update, pointer loading, memory retirement, and memory reclamation
                // event is always placed between a pair of `SeqCst` memory barrier events (one in
                // this method, and the other one in `scan`), where those `SeqCst` memory barriers are
                // globally ordered by definition. This property ensures that a retired memory
                // region cannot be reclaimed until any threads holding a pointer to the region turn
                // inactive, because the reclaimer needs to wait for at least two `SeqCst` barrier
                // events in `scan` to reclaim the memory region, and the fact that the other
                // threads were able to load a valid pointer means that the thread was between
                // the same `SeqCst` barrier event pair or an older one; if the former, one of the
                // two `scan` events must have observed that the thread was active (this cannot be
                // achieved by `Release-Acquire` relationships), preventing the global epoch from
                // advancing more than once; if the latter, trivial.
                if cfg!(feature = "loom")
                    || cfg!(miri)
                    || cfg!(not(any(target_arch = "x86", target_arch = "x86_64")))
                {
                    (*this_ptr.as_ptr()).state.store(new_epoch.into(), Relaxed);
                    fence(SeqCst);
                } else {
                    // This special optimization is excerpted from
                    // [`crossbeam_epoch`](https://docs.rs/crossbeam-epoch/).
                    //
                    // The rationale behind the code is that it compiles to `lock xchg` that practically
                    // acts as a full memory barrier which is generally faster than `mfence`.
                    (*this_ptr.as_ptr()).state.swap(new_epoch.into(), SeqCst);
                }

                if (*this_ptr.as_ptr()).epoch != new_epoch {
                    (*this_ptr.as_ptr()).epoch = new_epoch;
                    if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE {
                        Self::rotate_bags(this_ptr);
                    }
                }
            } else {
                debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);
                assert_ne!(
                    (*this_ptr.as_ptr()).num_readers,
                    u32::MAX,
                    "Too many EBR guards"
                );
                (*this_ptr.as_ptr()).num_readers += 1;
            }
        }
    }

    /// Notifies the collector that an existing [`Guard`](super::Guard) is being dropped.
    #[inline]
    pub(super) fn end_guard(this_ptr: NonNull<Self>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);
            debug_assert_eq!(
                (*this_ptr.as_ptr()).state.load(Relaxed),
                u8::from((*this_ptr.as_ptr()).epoch)
            );

            if (*this_ptr.as_ptr()).num_readers == 1 {
                if (*this_ptr.as_ptr()).next_epoch_update == 0 {
                    Self::scan(this_ptr);
                } else if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE
                    || Tag::into_tag(GLOBAL_ROOT.collectors.load(Relaxed)) == Tag::Second
                {
                    (*this_ptr.as_ptr()).next_epoch_update -= 1;
                }
                (*this_ptr.as_ptr()).num_readers = 0;

                // `Release` is needed to prevent any previous load operations in this thread from
                // passing through.
                (*this_ptr.as_ptr()).state.store(
                    u8::from((*this_ptr.as_ptr()).epoch) | Self::INACTIVE,
                    Release,
                );
            } else {
                (*this_ptr.as_ptr()).num_readers -= 1;
            }
        }
    }

    /// Returns the current global epoch value.
    #[inline]
    pub(super) fn current_epoch() -> Epoch {
        // It is called by an active `Guard`, therefore it is after a `SeqCst` memory barrier. Each
        // epoch update is preceded by another `SeqCst` memory barrier, therefore those two events
        // are globally ordered. If the `SeqCst` event during the `Guard` creation happened before
        // the other `SeqCst` event, this will either load the last previous epoch value, or the
        // current value. If not, it is guaranteed that it reads the latest global epoch value.
        //
        // It is not possible to return the known epoch here since the global epoch value is rotated
        // and the local epoch may be outdated; this may lead to a situation where the caller thinks
        // that a new generation has been witnessed.
        Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed))
    }

    /// Returns `true` if the [`Collector`] potentially contains garbage.
    #[inline]
    pub(super) const fn has_garbage(this_ptr: NonNull<Self>) -> bool {
        unsafe { (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE }
    }

    /// Sets the flag indicating this thread has garbage, allowing epoch advancement.
    #[inline]
    pub(super) const fn set_has_garbage(this_ptr: NonNull<Self>) {
        unsafe {
            let next_epoch_update = (*this_ptr.as_ptr()).next_epoch_update;
            if next_epoch_update == Self::CADENCE {
                (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
            }
        }
    }

    /// Collects retired memory chunks into appropriate garbage bags.
    #[inline]
    pub(super) fn collect(this_ptr: NonNull<Self>, ptr: *mut Link) {
        unsafe {
            (*this_ptr.as_ptr()).bag.push(ptr);
            Self::set_has_garbage(this_ptr);
        }
    }

    /// Attempts reclamation of a link chain and returns the number of processed links.
    pub(super) fn dealloc(mut link: *mut Link) -> usize {
        let mut link_len = 0;
        while !link.is_null() {
            link_len += 1;
            unsafe {
                let next_ptr = (*link).next_ptr(Relaxed);
                if let Err(payload) = catch_unwind(|| {
                    // Silently ignore any errors.
                    let dealloc_fn = (*link).dealloc_fn();
                    dealloc_fn(link);
                }) {
                    // Payload destruction can also panic; never drop that second payload.
                    let _ = catch_unwind(AssertUnwindSafe(|| drop(payload))).map_err(forget);
                }
                link = next_ptr;
            }
        }
        link_len
    }

    /// Clears retired chunks for collector reuse, returning `false` if cleanup is interrupted.
    pub(super) fn clear<const COMPLETE_CLEANUP: bool>(this_ptr: *mut Self) -> bool {
        if COMPLETE_CLEANUP && !GLOBAL_ROOT.head().is_null() {
            // Complete cleanup failed due to a newly spawned thread.
            return false;
        }

        unsafe {
            while !(*this_ptr).bag.is_empty() {
                let garbage_queues = (*this_ptr).bag.pop_all();

                // This can be executed on process termination without proper synchronization
                // through the global epoch: `Acquire` prevents any loads in `Self::dealloc` from
                // passing through the fence.
                std::sync::atomic::fence(Acquire); // This cannot be a `loom` fence.

                for link in garbage_queues {
                    Self::dealloc(link);
                }

                // `Self::dealloc` may push more retired memory chunks into `bag`, and the fence
                // prevents the compiler from optimizing memory access to `bag`.
                std::sync::atomic::compiler_fence(Acquire);

                if COMPLETE_CLEANUP && !GLOBAL_ROOT.head().is_null() {
                    // A thread was spawned and the thread may hold a reference to a memory
                    // chunk in this `Collector`.
                    //
                    // - `drop` spawned a thread that has a pointer to a newly created instance.
                    // - The instance is pushed to this `Collector`.
                    // - The spawned thread may read the instance.
                    return false;
                }
            }
        }

        true
    }

    /// Allocates a new [`Collector`] instance.
    #[inline]
    fn alloc() -> NonNull<Self> {
        let ptr = arena::acquire();
        Self::push(ptr);
        unsafe { NonNull::new_unchecked(ptr) }
    }

    /// Pushes the [`Collector`] into the global linked list.
    #[inline]
    fn push(collector: *mut Self) {
        let mut current = GLOBAL_ROOT.collectors.load(Relaxed);
        loop {
            unsafe {
                // The head's release CAS publishes this link with the collector.
                (*collector)
                    .next
                    .store(Tag::unset_tag(current).cast_mut(), Release);
            }

            // Keep the tag.
            let tag = Tag::into_tag(current);
            let new = Tag::update_tag(collector, tag).cast_mut();
            if let Err(actual) = GLOBAL_ROOT
                .collectors
                .compare_exchange(current, new, Release, Relaxed)
            {
                current = actual;
            } else {
                break;
            }
        }
    }

    /// Rotates the garbage bags and deallocates the old ones.
    #[inline]
    fn rotate_bags(this_ptr: NonNull<Self>) {
        unsafe {
            let (link, _) = (*this_ptr.as_ptr()).bag.rotate();

            // An empty local bag says nothing about a newly scheduled private scan.
            // A completed scan decides whether we can go idle. Set the cadence before
            // callbacks so their retirement and acceleration requests are preserved.
            (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
            Self::dealloc(link);
        }
    }

    /// Scans the collector chain and updates the local retry state.
    fn scan(this_ptr: NonNull<Self>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INVALID, 0);

            let mut retry_guard = Defer::new(true, |retry| {
                if retry {
                    Self::set_has_garbage(this_ptr);
                }
            });
            if u8::from((*this_ptr.as_ptr()).epoch) != GLOBAL_ROOT.epoch.load(Relaxed) {
                // Refresh the known epoch on a later guard and retry at the normal cadence.
                return;
            }

            // Only one thread that acquires the chain lock is allowed to scan the thread-local
            // collectors.
            let lock_result = Self::lock_chain();
            let Ok(mut current_ptr) = lock_result else {
                return;
            };
            let unlock_guard = Defer::new((), |()| Self::unlock_chain());

            let known_epoch = (*this_ptr.as_ptr()).state.load(Relaxed);
            let mut next_epoch_update = Self::CADENCE;
            let mut prev_ptr: *mut Collector = null_mut();
            while !current_ptr.is_null() {
                if this_ptr.as_ptr() == current_ptr {
                    prev_ptr = current_ptr;
                    current_ptr = (*this_ptr.as_ptr()).next.load(Acquire);
                    continue;
                }

                // `Acquire` is needed in case the other thread is inactive, in which case this
                // thread must reclaim memory on its behalf.
                let state = (*current_ptr).state.load(Acquire);
                let next_ptr = (*current_ptr).next.load(Acquire);
                if (state & Self::INVALID) != 0 {
                    // Private retirement is owned by shared states, not terminated collectors.
                    let result = if prev_ptr.is_null() {
                        #[allow(deprecated)]
                        GLOBAL_ROOT
                            .collectors
                            .fetch_update(Release, Acquire, |p| {
                                let tag = Tag::into_tag(p);
                                debug_assert!(tag == Tag::First || tag == Tag::Both);
                                if ptr::eq(Tag::unset_tag(p), current_ptr) {
                                    Some(Tag::update_tag(next_ptr, tag).cast_mut())
                                } else {
                                    None
                                }
                            })
                            .is_ok()
                    } else {
                        (*prev_ptr).next.store(next_ptr, Release);
                        true
                    };
                    if result {
                        // INVALID's Acquire load makes the terminated owner's final flag visible.
                        next_epoch_update = next_epoch_update.min((*current_ptr).next_epoch_update);
                        Self::collect(
                            this_ptr,
                            current_ptr
                                .cast::<Link>()
                                .map_addr(|addr| addr + offset_of!(Self, link)),
                        );
                        current_ptr = next_ptr;
                        continue;
                    }
                } else if (state & Self::INACTIVE) == 0 && state != known_epoch {
                    // Not ready for an epoch update; retry at the normal cadence.
                    return;
                }
                prev_ptr = current_ptr;
                current_ptr = next_ptr;
            }

            // A memory region can be retired after a `SeqCst` barrier in a `Guard`, and the memory
            // region can only be deallocated after the thread has observed three epoch updates.
            // This `SeqCst` fence ensures that the epoch update is strictly sequenced after/before
            // a `Guard`, so that the retirement of the memory region is also globally ordered with
            // epoch updates.
            fence(SeqCst);
            let next_epoch = Epoch::from_u8(known_epoch).next();
            GLOBAL_ROOT.epoch.store(next_epoch.into(), Relaxed);

            // Capture the ready-state range and younger garbage while holding the chain lock.
            let (begin_ptr, end_ptr, has_pending) =
                GLOBAL_ROOT.scan_private(this_ptr, Some(next_epoch));

            drop(unlock_guard);

            // Local garbage still needs subsequent epoch observations and bag rotations.
            // This also covers collector links retired while scanning the chain.
            if !(*this_ptr.as_ptr()).bag.is_empty() || has_pending {
                next_epoch_update = next_epoch_update.min(Self::CADENCE - 1);
            }

            // Publish the retry state before callbacks.
            (*this_ptr.as_ptr()).next_epoch_update = next_epoch_update;
            if !begin_ptr.is_null() && CollectorRoot::reclaim_private(this_ptr, begin_ptr, end_ptr)
            {
                Self::set_has_garbage(this_ptr);
            }
            *retry_guard.val() = false;
        }
    }

    /// Tries to lock the collector chain, returning its untagged head on success.
    #[inline]
    fn lock_chain() -> Result<*mut Self, *mut Self> {
        #[allow(deprecated)]
        GLOBAL_ROOT
            .collectors
            .fetch_update(Acquire, Acquire, |p| {
                let tag = Tag::into_tag(p);
                if tag == Tag::First || tag == Tag::Both {
                    None
                } else {
                    Some(Tag::update_tag(p, Tag::First).cast_mut())
                }
            })
            .map(|p| Tag::unset_tag(p).cast_mut())
    }

    /// Releases the lock on the collector chain.
    #[inline]
    fn unlock_chain() {
        loop {
            #[allow(deprecated)]
            let result = GLOBAL_ROOT.collectors.fetch_update(Release, Relaxed, |p| {
                let tag = Tag::into_tag(p);
                debug_assert!(tag == Tag::First || tag == Tag::Both);
                let new_tag = if tag == Tag::First {
                    Tag::None
                } else {
                    // Retain the mark.
                    Tag::Second
                };
                Some(Tag::update_tag(p, new_tag).cast_mut())
            });
            if result.is_ok() {
                break;
            }
        }
    }
}

impl CollectorRoot {
    /// Publishes an exclusively owned, initialized private state at the list head.
    #[inline]
    fn push_private(&self, ptr: *mut PrivateState) {
        let mut current = self.private_states.load(Relaxed);
        loop {
            // SAFETY: the caller exclusively owns this state until publication succeeds.
            unsafe { (*ptr).next.store(current, Relaxed) };
            match self
                .private_states
                .compare_exchange_weak(current, ptr, Release, Relaxed)
            {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Processes private states under the chain lock.
    ///
    /// Returns the inclusive ready-state range and whether queued or bucketed garbage remains.
    fn scan_private(
        &self,
        this_ptr: NonNull<Collector>,
        epoch: Option<Epoch>,
    ) -> (*mut PrivateState, *mut PrivateState, bool) {
        debug_assert!(matches!(
            Tag::into_tag(self.collectors.load(Relaxed)),
            Tag::First | Tag::Both
        ));

        let mut current = self.private_states.load(Acquire);
        let mut prev: *mut PrivateState = null_mut();
        let mut begin_ptr: *mut PrivateState = null_mut();
        let mut end_ptr: *mut PrivateState = null_mut();
        let mut has_pending = false;
        while !current.is_null() {
            // SAFETY: only this chain-lock owner can remove and retire nodes.
            let state = unsafe { &*current };
            let next = state.next.load(Acquire);
            if state.closed.load(Acquire) {
                if prev.is_null() {
                    if let Err(actual) = self
                        .private_states
                        .compare_exchange(current, next, Release, Acquire)
                    {
                        // An insertion changed the head.
                        current = actual;
                        continue;
                    }
                } else {
                    unsafe { (*prev).next.store(next, Release) };
                }
                // No state can be reclaimed while it is still reachable from the list.
                Collector::collect(
                    this_ptr,
                    current
                        .cast::<Link>()
                        .map_addr(|addr| addr + offset_of!(PrivateState, link)),
                );
                current = next;
                continue;
            }
            if let Some(epoch) = epoch {
                state.advance(epoch);
            }
            if state.has_queued.load(Relaxed) {
                if begin_ptr.is_null() {
                    begin_ptr = current;
                }
                end_ptr = current;
                has_pending = true;
            }

            has_pending = has_pending
                || state
                    .garbage_bags
                    .iter()
                    .any(|bucket| !bucket.load(Relaxed).is_null());
            prev = current;
            current = next;
        }
        (begin_ptr, end_ptr, has_pending)
    }

    /// Drains the captured ready-state range under a live guard, outside the chain lock.
    ///
    /// Returns whether queued garbage needs another attempt.
    fn reclaim_private(
        this_ptr: NonNull<Collector>,
        begin_ptr: *mut PrivateState,
        end_ptr: *mut PrivateState,
    ) -> bool {
        let mut current = begin_ptr;
        let mut pending = false;
        while !current.is_null() {
            let state = unsafe { &*current };
            if state.has_queued.load(Relaxed) {
                let owner = state.collector.load(Acquire);
                if owner.is_null() || owner == this_ptr.as_ptr() {
                    if let Ok(mut queues) = state.queues.try_lock() {
                        PrivateState::drain_queues(&mut queues);
                        state.has_queued.store(false, Relaxed);
                    } else {
                        pending = true;
                    }
                } else {
                    pending = true;
                }
            }
            if current == end_ptr {
                break;
            }
            current = state.next.load(Acquire);
        }
        pending
    }

    /// Resets its own pointers set to private states.
    fn release_private(&self, collector: *mut Collector) {
        debug_assert_eq!(
            unsafe { (*collector).state.load(Relaxed) }
                & (Collector::INACTIVE | Collector::INVALID),
            0
        );

        let mut current = self.private_states.load(Acquire);
        while !current.is_null() {
            let state = unsafe { &*current };
            if state.collector.load(Relaxed) == collector {
                state.collector.store(null_mut(), Release);
            }
            current = state.next.load(Acquire);
        }
    }

    /// Returns the untagged head of the collector chain.
    #[inline]
    fn head(&self) -> *mut Collector {
        Tag::unset_tag(self.collectors.load(Acquire)).cast_mut()
    }
}

impl PrivateState {
    /// Creates an unused arena state.
    #[inline]
    pub(super) const fn new() -> Self {
        Self {
            collector: AtomicPtr::new(null_mut()),
            garbage_bags: [const { AtomicPtr::new(null_mut()) }; 4],
            queues: Mutex::new([null_mut(); 4]),
            has_queued: AtomicBool::new(false),
            arena_slot: u8::MAX,
            closed: AtomicBool::new(false),
            next: AtomicPtr::new(null_mut()),
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release_private(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Resets an exclusively owned state for arena reuse.
    #[inline]
    pub(super) fn reset(&mut self, arena_slot: u8) {
        debug_assert!(
            self.garbage_bags
                .iter()
                .all(|bucket| bucket.load(Relaxed).is_null())
        );
        debug_assert!(!self.queues.is_poisoned());
        debug_assert!(
            self.queues
                .get_mut()
                .unwrap()
                .iter()
                .all(|head| head.is_null())
        );
        debug_assert!(!self.has_queued.load(Relaxed));

        self.collector.store(null_mut(), Relaxed);
        self.closed.store(false, Relaxed);
        self.next.store(null_mut(), Relaxed);
        self.arena_slot = arena_slot;
    }

    /// Returns the arena block index, or `u8::MAX` for a heap allocation.
    #[inline]
    pub(super) const fn slot(&self) -> u8 {
        self.arena_slot
    }

    /// Allocates and publishes a private state under the caller's live guard.
    pub(super) fn register(collector: NonNull<Collector>) -> *mut Self {
        let ptr = arena::acquire_private();
        let cleanup = Defer::new(ptr, arena::release_private);
        let state = unsafe { &*ptr };
        // The mutex may allocate native storage lazily on some platforms.
        {
            let _queues = state.queues.lock().unwrap();
        }
        // The anchor is inaccessible during its destructor. Cleanup callbacks may register
        // states after the collector is detached, so those states must never claim ownership.
        let owner = COLLECTOR_ANCHOR
            .try_with(|_| collector.as_ptr())
            .unwrap_or(null_mut());
        state.collector.store(owner, Relaxed);
        GLOBAL_ROOT.push_private(ptr);
        forget(cleanup);
        ptr
    }

    /// Permanently permits cross-thread reclamation when another collector accepts garbage.
    #[inline]
    pub(super) fn register_collector(&self, collector: NonNull<Collector>) {
        let owner = self.collector.load(Relaxed);
        if !owner.is_null() && owner != collector.as_ptr() {
            self.collector.store(null_mut(), Release);
        }
    }

    /// Publishes a retired chain without locking, relying on a live guard to prevent bucket reuse.
    #[inline]
    pub(super) fn push(&self, head: *mut Link, tail: *mut Link, epoch: Epoch) {
        let bucket = &self.garbage_bags[usize::from(u8::from(epoch)) % 4];
        let mut current = bucket.load(Relaxed);
        loop {
            unsafe {
                (*tail).set_next_ptr(current, Relaxed);
            }
            match bucket.compare_exchange_weak(current, head, Release, Relaxed) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Drains and marks an exclusively owned state closed while the caller holds a live guard.
    pub(super) fn close(&self) {
        // Acquiring this mutex may wait for scanner-owned callbacks to finish.
        let mut queues = self.queues.lock().unwrap();
        let garbage = self
            .garbage_bags
            .each_ref()
            .map(|bucket| bucket.swap(null_mut(), Acquire));
        for head in garbage.into_iter().rev() {
            Collector::dealloc(head);
        }
        Self::drain_queues(&mut queues);
        self.has_queued.store(false, Release);
        self.closed.store(true, Release);
    }

    /// Drains separate ready chains while holding the queue mutex throughout callbacks.
    #[inline]
    fn drain_queues(queues: &mut [*mut Link; 4]) {
        for head in std::mem::replace(queues, [null_mut(); 4]) {
            Collector::dealloc(head);
        }
    }

    /// Moves an eligible epoch bucket into the ready queue without waiting for its mutex.
    #[inline]
    fn advance(&self, epoch: Epoch) {
        let bucket = (usize::from(u8::from(epoch)) + 1) % 4;
        if self.garbage_bags[bucket].load(Relaxed).is_null() {
            return;
        }

        // A callback may wait for a scanner; never block on its queue mutex.
        let Ok(mut queues) = self.queues.try_lock() else {
            return;
        };
        let Some(ready) = queues.iter_mut().find(|head| head.is_null()) else {
            return;
        };
        let head = self.garbage_bags[bucket].swap(null_mut(), Acquire);
        if !head.is_null() {
            *ready = head;
            self.has_queued.store(true, Relaxed);
        }
    }
}

unsafe impl Send for PrivateState {}
unsafe impl Sync for PrivateState {}

impl<T, F: FnOnce(T)> Defer<T, F> {
    /// Creates a new [`Defer`] with the specified captured variables.
    #[inline]
    pub(crate) const fn new(captured: T, drop_callback: F) -> Self {
        Self {
            drop_callback: ManuallyDrop::new((captured, drop_callback)),
        }
    }

    /// Gets a mutable reference to the captured value.
    #[inline]
    pub(crate) fn val(&mut self) -> &mut T {
        &mut self.drop_callback.0
    }
}

impl<T, F: FnOnce(T)> Drop for Defer<T, F> {
    /// Invokes the scope-exit callback with its captured value.
    #[inline]
    fn drop(&mut self) {
        let (c, f) = unsafe { ManuallyDrop::take(&mut self.drop_callback) };
        f(c);
    }
}

impl GarbageBag {
    /// Creates a new [`GarbageBag`].
    #[inline]
    const fn new() -> Self {
        Self {
            prev: null_mut(),
            current: null_mut(),
            next: null_mut(),
        }
    }

    /// Returns `true` if the [`GarbageBag`] contains no items.
    #[inline]
    const fn is_empty(&self) -> bool {
        self.prev.is_null() && self.current.is_null() && self.next.is_null()
    }

    /// Pushes a pointer onto the current queue.
    #[inline]
    fn push(&mut self, ptr: *mut Link) {
        unsafe {
            (*ptr).set_next_ptr(self.current, Relaxed);
            self.current = ptr;
        }
    }

    /// Pops all retired memory chunks from its queues.
    #[inline]
    const fn pop_all(&mut self) -> [*mut Link; 3] {
        unsafe {
            [
                replace(&raw mut self.prev, null_mut()),
                replace(&raw mut self.current, null_mut()),
                replace(&raw mut self.next, null_mut()),
            ]
        }
    }

    /// Rotates the garbage queues.
    #[inline]
    const fn rotate(&mut self) -> (*mut Link, bool) {
        let link = self.next;
        self.next = self.prev;
        self.prev = self.current;
        self.current = null_mut();

        let empty = self.next.is_null() && self.prev.is_null();
        (link, empty)
    }
}

impl CollectorAnchor {
    /// Allocates a new [`Collector`] instance.
    #[inline]
    fn alloc(&self) -> NonNull<Collector> {
        let _: &CollectorAnchor = self;
        Collector::alloc()
    }

    /// Detaches an invalid collector chain, returning `false` on contention or a live collector.
    fn cleanup_chain(this_ptr: *mut Collector) -> bool {
        let lock_result = Collector::lock_chain();
        let Ok(collector_head) = lock_result else {
            return false;
        };
        let guard = Defer::new((), |()| Collector::unlock_chain());

        unsafe {
            let mut current_ptr = collector_head;
            while !current_ptr.is_null() {
                if current_ptr != this_ptr
                    && ((*current_ptr).state.load(Acquire) & Collector::INVALID) == 0
                {
                    return false;
                }
                current_ptr = (*current_ptr).next.load(Acquire);
            }

            // Shared private states do not belong to this chain.
            #[allow(deprecated)]
            let result = GLOBAL_ROOT.collectors.fetch_update(Release, Relaxed, |p| {
                if Tag::unset_tag(p) == collector_head {
                    let tag = Tag::into_tag(p);
                    debug_assert!(tag == Tag::First || tag == Tag::Both);
                    Some(Tag::update_tag(null::<Collector>(), tag).cast_mut())
                } else {
                    None
                }
            });

            if result.is_ok() {
                GLOBAL_ROOT.scan_private(NonNull::new_unchecked(this_ptr), None);
                // Detached collectors are exclusively owned. Release the chain lock
                // before callbacks, which may create or close more private states.
                drop(guard);
                let mut current_ptr = collector_head;
                while !current_ptr.is_null() {
                    let next_ptr = (*current_ptr).next.load(Acquire);
                    if current_ptr != this_ptr {
                        // Do not release the current `Collector` as it may collect more memory
                        // chunks.
                        arena::release(current_ptr);
                    }
                    current_ptr = next_ptr;
                }
                true
            } else {
                false
            }
        }
    }
}

impl Drop for CollectorAnchor {
    /// Cleans up the local collector when dropped.
    #[inline]
    fn drop(&mut self) {
        unsafe {
            LOCAL_COLLECTOR.with(|local_collector| {
                let local_ptr = local_collector.get();
                if (*local_ptr).is_null() {
                    return;
                }

                // Pin the epoch while this collector is still linked.
                let epoch = Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed));
                (**local_ptr).epoch = epoch;
                (**local_ptr).num_readers = 1;
                (**local_ptr).state.store(epoch.into(), Relaxed);
                std::sync::atomic::fence(SeqCst);

                GLOBAL_ROOT.release_private(*local_ptr);
                if Self::cleanup_chain(*local_ptr) {
                    if Collector::clear::<true>(*local_ptr) {
                        if !GLOBAL_ROOT.private_states.load(Acquire).is_null() {
                            mark_scan_enforced();
                        }
                        let this_ptr = *local_ptr;
                        (*this_ptr).num_readers = 0;
                        *local_ptr = null_mut();
                        arena::release(this_ptr);
                        return;
                    }
                    Collector::push(*local_ptr);
                }

                (**local_ptr).num_readers = 0;
                (**local_ptr).state.fetch_or(Collector::INVALID, Release);
                *local_ptr = null_mut();
                mark_scan_enforced();
            });
        }
    }
}

/// Marks the head of the chain to indicate that there is a potentially unreachable `Collector`.
#[inline]
fn mark_scan_enforced() {
    // `Tag::Second` indicates that there is a garbage `Collector`.
    #[allow(deprecated)]
    let _result = GLOBAL_ROOT.collectors.fetch_update(Release, Relaxed, |p| {
        let new_tag = match Tag::into_tag(p) {
            Tag::None => Tag::Second,
            Tag::First => Tag::Both,
            Tag::Second | Tag::Both => return None,
        };
        Some(Tag::update_tag(p, new_tag).cast_mut())
    });
}

thread_local! {
    static LOCAL_COLLECTOR: UnsafeCell<*mut Collector> = const { UnsafeCell::new(null_mut()) };
    static COLLECTOR_ANCHOR: CollectorAnchor = const { CollectorAnchor };
}

/// The global and default [`CollectorRoot`].
static GLOBAL_ROOT: CollectorRoot = CollectorRoot {
    epoch: AtomicU8::new(0),
    collectors: AtomicPtr::new(null_mut()),
    private_states: AtomicPtr::new(null_mut()),
};

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    fn retired_count(this_ptr: NonNull<Collector>) -> usize {
        let mut count = 0;
        for mut link in unsafe { (*this_ptr.as_ptr()).bag.pop_all() } {
            while !link.is_null() {
                count += 1;
                link = unsafe { (*link).next_ptr(Relaxed) };
            }
        }
        count
    }

    #[test]
    fn private_collector_ownership() {
        let root = CollectorRoot::default();
        let mut first = Collector::new();
        let mut second = Collector::new();
        first.state.store(0, Relaxed);
        let first_ptr = NonNull::from(&mut first);
        let second_ptr = NonNull::from(&mut second);
        let states = [const { PrivateState::new() }; 3];
        states[0].collector.store(first_ptr.as_ptr(), Relaxed);
        states[1].collector.store(first_ptr.as_ptr(), Relaxed);
        states[2].collector.store(second_ptr.as_ptr(), Relaxed);
        for state in &states {
            root.push_private(ptr::from_ref(state).cast_mut());
        }
        states[0].register_collector(first_ptr);
        assert_eq!(states[0].collector.load(Relaxed), first_ptr.as_ptr());
        states[0].register_collector(second_ptr);
        states[0].register_collector(first_ptr);
        assert!(states[0].collector.load(Relaxed).is_null());
        root.release_private(first_ptr.as_ptr());
        assert!(states[0].collector.load(Relaxed).is_null());
        assert!(states[1].collector.load(Relaxed).is_null());
        assert_eq!(states[2].collector.load(Relaxed), second_ptr.as_ptr());
    }

    #[test]
    fn private_queue_survives_panicking_payload_drop() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                std::panic::panic_any(PanicOnDrop);
            }
        }

        let callbacks: [fn(*mut Link); 2] = [
            |_| panic!("retired instance destructor"),
            |_| std::panic::panic_any(PanicOnDrop),
        ];
        for callback in callbacks {
            let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tail_completed = completed.clone();
            let tail = crate::link::DeferredClosure::alloc(move || {
                tail_completed.fetch_add(1, Relaxed);
            });
            let mut state = PrivateState::new();
            state.push(tail, tail, Epoch::from_u8(0));
            let link = Link::new_unique(callback);
            let link_ptr = ptr::from_ref(&link).cast_mut();
            state.push(link_ptr, link_ptr, Epoch::from_u8(0));
            state.close();
            // Reclamation must continue past the panic and leave the mutex usable.
            assert_eq!(completed.load(Relaxed), 1);
            assert!(state.closed.load(Acquire));
            assert!(!state.queues.is_poisoned());
            state.reset(0);
            state.close();
            assert!(!state.queues.is_poisoned());
        }
    }

    #[test]
    fn private_close_leaves_retirement_to_scan() {
        let root = CollectorRoot::default();
        root.collectors.store(
            Tag::update_tag(null::<Collector>(), Tag::First).cast_mut(),
            Relaxed,
        );
        let mut collector = Collector::new();
        let this_ptr = NonNull::from(&mut collector);
        let state = PrivateState::new();
        let state_ptr = ptr::from_ref(&state).cast_mut();
        root.push_private(state_ptr);
        state.close();
        assert!(state.closed.load(Acquire));
        assert_eq!(root.private_states.load(Acquire), state_ptr);
        assert_eq!(retired_count(this_ptr), 0);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert!(root.private_states.load(Acquire).is_null());
        assert_eq!(retired_count(this_ptr), 1);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(retired_count(this_ptr), 0);
    }

    #[test]
    fn private_chain_unlinks_closed_nodes() {
        let root = CollectorRoot::default();
        root.collectors.store(
            Tag::update_tag(null::<Collector>(), Tag::First).cast_mut(),
            Relaxed,
        );
        let mut collector = Collector::new();
        let this_ptr = NonNull::from(&mut collector);
        let states = [const { PrivateState::new() }; 5];
        let pointers = states
            .each_ref()
            .map(|state| ptr::from_ref(state).cast_mut());
        for pointer in pointers {
            root.push_private(pointer);
        }
        for index in [0, 2, 4] {
            states[index].closed.store(true, Release);
        }
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(1))),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(root.private_states.load(Acquire), pointers[3]);
        assert_eq!(states[3].next.load(Acquire), pointers[1]);
        assert!(states[1].next.load(Acquire).is_null());
        assert_eq!(states[4].next.load(Acquire), pointers[3]);
        assert_eq!(states[2].next.load(Acquire), pointers[1]);
        assert_eq!(retired_count(this_ptr), 3);

        states[3].closed.store(true, Release);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(root.private_states.load(Acquire), pointers[1]);
        states[1].closed.store(true, Release);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert!(root.private_states.load(Acquire).is_null());
        assert_eq!(retired_count(this_ptr), 2);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(retired_count(this_ptr), 0);
    }
}
