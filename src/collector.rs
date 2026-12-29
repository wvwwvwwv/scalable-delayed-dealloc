use std::cell::UnsafeCell;
use std::mem::{forget, offset_of};
use std::num::NonZeroUsize;
use std::ptr::{self, NonNull, null, null_mut, replace};
use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::fence;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize};

#[cfg(feature = "loom")]
use loom::sync::atomic::fence;

use super::arena;
use super::link::Link;
use super::utils::{Defer, ignore_panic};
use super::{Epoch, Guard, Tag};

/// [`Collector`] reclaims retired memory chunks when they are globally unreachable.
#[repr(align(128))]
pub(super) struct Collector {
    /// The current state of the collector.
    state: AtomicU8,
    /// The epoch announced by this collector on its most recent guard creation.
    epoch: Epoch,
    /// The global epoch observed after the announcement; the garbage bags are rotated if it
    /// changes.
    bag_epoch: Epoch,
    /// Countdown of quiescent guard drops remaining before an epoch update is attempted.
    next_epoch_update: u8,
    /// Whether a private publication or exclusively owned pending work requires this thread to scan.
    ///
    /// Prevents delegation on incomplete scans: the first publisher into an empty private bucket
    /// must complete a scan after publication, since another scanner may have missed the new work.
    /// A scan that observed a stale collector also leaves this obligation in place.
    scan_obliged: bool,
    /// Whether the last completed scan observed private work that still needs progress.
    ///
    /// Preserves the countdown during rotation but permits delegation on incomplete scans; it
    /// cannot replace `scan_obliged` in `push`, which must ensure a post-publication scan.
    has_pending_work: bool,
    /// Slot in the arena allocator.
    arena_slot: u8,
    /// Number of active readers.
    num_readers: usize,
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
    /// Flag indicating if there was a private state change.
    private_dirty: AtomicBool,
    /// Flag indicating that the last private state scan left unfinished work.
    private_pending: AtomicBool,
    /// Fallback linked list of retired instances.
    fallback_link: AtomicPtr<Link>,
    /// Fallback reader counter.
    fallback_reader_counter: AtomicUsize,
}

/// Private retirement state, confined to one collector until it is shared or orphaned.
#[repr(align(128))]
pub(super) struct PrivateState {
    /// Exclusive reclaiming collector, or null once cross-thread reclamation is allowed.
    collector: AtomicPtr<Collector>,
    /// Retired links grouped by epoch modulo 4.
    garbage_bags: [AtomicPtr<Link>; 4],
    /// Detached ready chains.
    ///
    /// It is kept separate from `garbage_bags` to avoid tail walks under the chain lock.
    queues: Mutex<[*mut Link; 4]>,
    /// Whether ready links remain in `queues`.
    ///
    /// It is set under the queue mutex, cleared by the drainer.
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

/// Garbage bag that temporarily stores retired links that may still be accessible.
struct GarbageBag {
    /// Pointer to the previous garbage queue.
    prev: *mut Link,
    /// Pointer to the current garbage queue.
    current: *mut Link,
    /// Pointer to the garbage queue for links retired after the next epoch update.
    ahead: *mut Link,
    /// Pointer to the next garbage queue.
    next: *mut Link,
}

/// [`CollectorAnchor`] helps allocate and clean up the thread-local [`Collector`].
struct CollectorAnchor;

impl Collector {
    /// Number of quiescent guard drops before triggering an epoch update.
    const CADENCE: u8 = 1_u8 << 7;

    /// Shorter retry countdown when an active reader blocks epoch advancement.
    const BACKOFF: u8 = Self::CADENCE / 8;

    /// State bit marking a quiescent collector.
    const INACTIVE: u8 = Epoch::NUM_EPOCHS;

    /// Represents a shutting-down collector, reclaimable only when also inactive.
    const INVALID: u8 = Epoch::NUM_EPOCHS << 1;

    /// Creates a new [`Collector`].
    #[inline]
    pub(super) const fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::INACTIVE),
            epoch: Epoch::from_u8(0),
            bag_epoch: Epoch::from_u8(0),
            next_epoch_update: Self::CADENCE,
            scan_obliged: false,
            has_pending_work: false,
            arena_slot: u8::MAX,
            num_readers: 0,
            bag: GarbageBag::new(),
            next: AtomicPtr::new(null_mut()),
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release_collector(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Invalid [`Collector`] pointer.
    #[inline]
    pub(super) fn invalid() -> NonNull<Self> {
        NonNull::dangling().map_addr(|_| NonZeroUsize::MIN)
    }

    /// Resets the [`Collector`] for reuse.
    #[inline]
    pub(super) fn reset(&mut self, arena_slot: u8) {
        debug_assert!(self.bag.is_empty());

        self.state.store(Self::INACTIVE, Relaxed);
        self.next_epoch_update = Self::CADENCE;
        self.scan_obliged = false;
        self.has_pending_work = false;
        self.arena_slot = arena_slot;
    }

    /// Returns the arena block index, or `u8::MAX` for a heap allocation.
    #[inline]
    pub(super) const fn slot(&self) -> u8 {
        self.arena_slot
    }

    /// Accelerates garbage collection.
    #[inline]
    pub(super) fn accelerate(this_ptr: NonNull<Self>) {
        if this_ptr == Self::invalid() {
            Self::accelerate_fallback();
            return;
        }

        unsafe {
            (*this_ptr.as_ptr()).next_epoch_update = 0;
        }
    }

    /// Returns the [`Collector`] attached to the current thread, or [`Collector::invalid`]
    /// if allocation failed or thread-local storage is unavailable.
    #[inline]
    pub(super) fn current() -> NonNull<Self> {
        LOCAL_COLLECTOR
            .try_with(|local_collector| unsafe {
                NonNull::new(*local_collector.get()).unwrap_or_else(Self::try_alloc)
            })
            .unwrap_or_else(|_| Self::invalid())
    }

    /// Registers a guard, or increments the global fallback reader counter.
    #[inline]
    pub(super) fn new_guard(this_ptr: NonNull<Self>) {
        unsafe {
            if this_ptr == Self::invalid() {
                Self::new_guard_fallback();
                return;
            }

            if (*this_ptr.as_ptr()).num_readers == 0 {
                debug_assert_eq!(
                    (*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE,
                    Self::INACTIVE
                );
                (*this_ptr.as_ptr()).num_readers = 1;

                // The epoch value may be any value from the last guard creation on this thread
                // to the most recent value of `GLOBAL_ROOT.epoch`.
                let new_epoch = Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed));

                // Every epoch update, pointer loading, memory retirement, and memory reclamation
                // event is always placed between a pair of `SeqCst` memory barrier events (one in
                // this method, and the other one in `scan`), where those `SeqCst` memory barriers are
                // globally ordered by definition. This property ensures that a retired memory
                // region cannot be reclaimed until any threads holding a pointer to the region turn
                // inactive, because the reclaimer needs to wait for at least two `SeqCst` barrier
                // events in `scan` to reclaim the memory region, and the fact that the other
                // threads were able to load a valid pointer means that those threads were between
                // the same `SeqCst` barrier event pair or an older one; if the former, one of the
                // two `scan` events must have observed that the thread was active (this cannot be
                // achieved by `Release-Acquire` relationships), preventing the global epoch from
                // advancing more than once; if the latter, trivial.
                if cfg!(feature = "loom")
                    || cfg!(miri)
                    || cfg!(not(any(target_arch = "x86", target_arch = "x86_64")))
                {
                    // `Release`: a scanner that observes this epoch instead of the end of the
                    // previous guard also has to observe everything that happened before that.
                    (*this_ptr.as_ptr()).state.store(new_epoch.into(), Release);
                    fence(SeqCst);
                } else {
                    // This special optimization is excerpted from
                    // [`crossbeam_epoch`](https://docs.rs/crossbeam-epoch/).
                    //
                    // The rationale behind the code is that it compiles to `lock xchg` that practically
                    // acts as a full memory barrier, which is generally faster than `mfence`.
                    (*this_ptr.as_ptr()).state.swap(new_epoch.into(), SeqCst);
                }

                if (*this_ptr.as_ptr()).epoch != new_epoch {
                    (*this_ptr.as_ptr()).epoch = new_epoch;
                }

                // `new_epoch` was loaded before the memory barrier, and may be older than the epoch
                // in which this thread retired a link. The garbage bags must not be rotated for
                // such an epoch: three epoch updates have to be observed after the retirement.
                let current_epoch = Self::current_epoch();
                if (*this_ptr.as_ptr()).bag_epoch != current_epoch {
                    (*this_ptr.as_ptr()).bag_epoch = current_epoch;
                    if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE {
                        Self::rotate_bags(this_ptr);
                    }
                }
            } else {
                debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);
                (*this_ptr.as_ptr()).num_readers += 1;
            }
        }
    }

    /// Notifies the collector that a [`Guard`] is being dropped, or decrements the global
    /// fallback reader counter.
    #[inline]
    pub(super) fn end_guard(this_ptr: NonNull<Self>) {
        unsafe {
            if this_ptr == Self::invalid() {
                Self::end_guard_fallback();
                return;
            }

            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);
            debug_assert_eq!(
                (*this_ptr.as_ptr()).state.load(Relaxed) & !Self::INVALID,
                u8::from((*this_ptr.as_ptr()).epoch)
            );

            if (*this_ptr.as_ptr()).num_readers == 1 {
                if (*this_ptr.as_ptr()).state.load(Relaxed) & Self::INVALID != 0 {
                    Self::finish_shutdown(this_ptr);
                    return;
                }
                if (*this_ptr.as_ptr()).next_epoch_update == 0 {
                    Self::scan(this_ptr);
                    return;
                }
                if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE
                    || Tag::into_tag(GLOBAL_ROOT.collectors.load(Relaxed)) == Tag::Second
                {
                    (*this_ptr.as_ptr()).next_epoch_update -= 1;
                }
                (*this_ptr.as_ptr()).num_readers = 0;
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
    ///
    /// The returned value is the global epoch observed by the calling thread. It may be one
    /// advance ahead of the epoch announced by this thread.
    #[inline]
    pub(super) fn current_epoch() -> Epoch {
        // It is called by an active `Guard`; therefore, it is after a `SeqCst` memory barrier. Each
        // epoch update is preceded by another `SeqCst` memory barrier; therefore, those two events
        // are globally ordered. If the `SeqCst` event during the `Guard` creation happened before
        // the other `SeqCst` event, this will either load the last previous epoch value or the
        // current value. If not, it is guaranteed that it reads the latest global epoch value.
        //
        // `Acquire`: the caller may reclaim memory based on the returned value, therefore the last
        // accesses of the readers observed in `scan` must happen before that.
        Epoch::from_u8(GLOBAL_ROOT.epoch.load(Acquire))
    }

    /// Returns `true` if the [`Collector`] potentially contains garbage.
    #[inline]
    pub(super) fn has_garbage(this_ptr: NonNull<Self>) -> bool {
        if this_ptr == Self::invalid() {
            return false;
        }
        unsafe { (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE }
    }

    /// Starts the epoch-advancement countdown, or marks the chain for scanning.
    #[inline]
    pub(super) fn set_has_garbage(this_ptr: NonNull<Self>) {
        if this_ptr == Self::invalid() {
            Self::accelerate_fallback();
            return;
        }
        unsafe {
            let next_epoch_update = (*this_ptr.as_ptr()).next_epoch_update;
            if next_epoch_update == Self::CADENCE {
                (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
            }
        }
    }

    /// Sets the retry countdown after an incomplete scan without clearing local obligations.
    #[inline]
    fn backoff_scan(this_ptr: NonNull<Self>, found_stale_collector: bool) {
        unsafe {
            (*this_ptr.as_ptr()).next_epoch_update = if !found_stale_collector
                && (*this_ptr.as_ptr()).bag.is_empty()
                && !(*this_ptr.as_ptr()).scan_obliged
            {
                // Another scanner may take over shared work; do not retain a stale snapshot.
                (*this_ptr.as_ptr()).has_pending_work = false;
                Self::CADENCE
            } else {
                Self::BACKOFF
            };
        }
    }

    /// Pushes a retired link onto the garbage queue for the current global epoch, or onto the global
    /// fallback list.
    #[inline]
    pub(super) fn collect(this_ptr: NonNull<Self>, ptr: *mut Link) {
        if this_ptr == Self::invalid() {
            GLOBAL_ROOT.push_fallback(ptr);
            return;
        }
        unsafe {
            if (*this_ptr.as_ptr()).bag_epoch == Self::current_epoch() {
                (*this_ptr.as_ptr()).bag.push(ptr);
            } else {
                // The global epoch was updated after the `Guard` had been created: another reader
                // may already be in that epoch, and three updates have to be observed after that.
                (*this_ptr.as_ptr()).bag.push_ahead(ptr);
            }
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
                ignore_panic(|| {
                    let dealloc_fn = (*link).dealloc_fn();
                    dealloc_fn(link);
                });
                link = next_ptr;
            }
        }
        link_len
    }

    /// Deallocates all retired chunks in the bag.
    ///
    /// Returns `false` if a complete cleanup is interrupted by a new guard or a new chain head.
    pub(super) fn clear<const COMPLETE_CLEANUP: bool>(this_ptr: *mut Self) -> bool {
        if COMPLETE_CLEANUP && !Self::is_only_reader(this_ptr) {
            return false;
        }

        unsafe {
            // Fallback links may be published concurrently by newly active threads.
            // Only a normal scan may ingest them, so they receive full epoch aging.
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

                // Callbacks may have spawned readers or retained a new guard.
                if COMPLETE_CLEANUP && !Self::is_only_reader(this_ptr) {
                    return false;
                }
            }
        }

        true
    }

    /// Returns `true` if there are no readers other than the one that is cleaning up the collector.
    fn is_only_reader(this_ptr: *mut Self) -> bool {
        // The head of the chain must be loaded after the memory barrier.
        if Self::has_fallback_readers() {
            return false;
        }
        let head = GLOBAL_ROOT.head();
        (head.is_null() || head == this_ptr) && unsafe { (*this_ptr).num_readers == 1 }
    }

    /// Returns `true` if there are fallback readers.
    ///
    /// It issues a `SeqCst` memory barrier: either a new reader observes the retirement of a value,
    /// or this thread observes the new reader.
    fn has_fallback_readers() -> bool {
        std::sync::atomic::fence(SeqCst);
        GLOBAL_ROOT.fallback_reader_counter.load(Acquire) != 0
    }

    /// Tries to allocate a new [`Collector`] or returns [`Collector::invalid`] if allocation
    /// failed or panicked.
    #[cold]
    #[inline(never)]
    fn try_alloc() -> NonNull<Self> {
        LOCAL_COLLECTOR.with(|local_collector| {
            let mut this_ptr = Self::invalid();
            ignore_panic(|| {
                if let Ok(ptr) = COLLECTOR_ANCHOR.try_with(CollectorAnchor::alloc) {
                    this_ptr = ptr;
                    unsafe {
                        (*local_collector.get()) = this_ptr.as_ptr();
                    }
                }
            });
            this_ptr
        })
    }

    /// Fallback for [`Collector::new_guard`].
    #[cold]
    #[inline(never)]
    fn new_guard_fallback() {
        GLOBAL_ROOT.fallback_reader_counter.fetch_add(1, Relaxed);
        std::sync::atomic::fence(SeqCst);
    }

    /// Fallback for [`Collector::end_guard`].
    #[cold]
    #[inline(never)]
    fn end_guard_fallback() {
        if GLOBAL_ROOT.fallback_reader_counter.fetch_sub(1, Release) == 1 {
            mark_scan_enforced();
        }
    }

    /// Fallback for [`Collector::accelerate`] and [`Collector::set_has_garbage`].
    #[cold]
    #[inline(never)]
    fn accelerate_fallback() {
        mark_scan_enforced();
    }

    /// Finishes shutdown when only the cleanup pin or the last guard remains, detaching the
    /// collector from the global chain if it is the sole remaining collector.
    #[cold]
    #[inline(never)]
    fn finish_shutdown(this_ptr: NonNull<Self>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).num_readers, 1);
            LOCAL_COLLECTOR.with(|local| *local.get() = this_ptr.as_ptr());
            if CollectorAnchor::cleanup_chain(this_ptr.as_ptr())
                && Self::clear::<true>(this_ptr.as_ptr())
                && (*this_ptr.as_ptr()).num_readers == 1
                && CollectorAnchor::detach_current(this_ptr.as_ptr())
            {
                LOCAL_COLLECTOR.with(|local| *local.get() = null_mut());
                (*this_ptr.as_ptr()).num_readers = 0;
                arena::release_collector(this_ptr.as_ptr());
                if !GLOBAL_ROOT.private_states.load(Acquire).is_null()
                    || !GLOBAL_ROOT.fallback_link.load(Acquire).is_null()
                {
                    mark_scan_enforced();
                }
                return;
            }
            (*this_ptr.as_ptr()).num_readers -= 1;
            let inactive = if (*this_ptr.as_ptr()).num_readers == 0 {
                Self::INACTIVE
            } else {
                0
            };
            let state = u8::from((*this_ptr.as_ptr()).epoch) | Self::INVALID | inactive;
            LOCAL_COLLECTOR.with(|local| *local.get() = null_mut());
            (*this_ptr.as_ptr()).state.store(state, Release);
            mark_scan_enforced();
        }
    }

    /// Pushes the [`Collector`] onto the head of the global collector chain.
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

    /// Rotates the garbage bags, deallocating the oldest queue.
    #[cold]
    #[inline(never)]
    fn rotate_bags(this_ptr: NonNull<Self>) {
        unsafe {
            let (link, empty) = (*this_ptr.as_ptr()).bag.rotate();
            // An observed epoch advance satisfies a bare epoch-driving request, but young
            // private work and mandatory local scans must retain their countdowns.
            (*this_ptr.as_ptr()).next_epoch_update = if empty
                && !(*this_ptr.as_ptr()).scan_obliged
                && !(*this_ptr.as_ptr()).has_pending_work
            {
                Self::CADENCE
            } else {
                (*this_ptr.as_ptr())
                    .next_epoch_update
                    .min(Self::CADENCE - 1)
            };
            // Publish the countdown before callbacks so new retirement and acceleration win.
            Self::dealloc(link);
        }
    }

    /// Scans the collector chain, updates retry state, and releases the ending reader.
    #[cold]
    fn scan(this_ptr: NonNull<Self>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INVALID, 0);
            debug_assert_eq!((*this_ptr.as_ptr()).num_readers, 1);
            let _reader_guard = Defer::new(this_ptr, |collector| {
                (*collector.as_ptr()).num_readers -= 1;
                if (*collector.as_ptr()).num_readers == 0 {
                    (*collector.as_ptr()).state.store(
                        u8::from((*collector.as_ptr()).epoch) | Self::INACTIVE,
                        Release,
                    );
                }
            });

            if u8::from((*this_ptr.as_ptr()).epoch) != GLOBAL_ROOT.epoch.load(Relaxed)
                || GLOBAL_ROOT.fallback_reader_counter.load(Relaxed) != 0
            {
                // The known epoch is outdated, or there are fallback readers: there is no need to
                // lock the chain. The counter is checked again below.
                Self::backoff_scan(this_ptr, false);
                return;
            }

            // Only one thread is allowed to scan collectors.
            let lock_result = Self::lock_chain();
            let Ok(mut current_ptr) = lock_result else {
                Self::backoff_scan(this_ptr, false);
                return;
            };

            let unlock_guard = Defer::new((), |()| Self::unlock_chain());

            // `lock_chain` clears the mark: links pushed before the chain was marked must be
            // visible.
            GLOBAL_ROOT.collect_pending(this_ptr);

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
                if (state & (Self::INVALID | Self::INACTIVE)) == (Self::INVALID | Self::INACTIVE) {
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
                } else if (state & Self::INACTIVE) == 0 && (state & !Self::INVALID) != known_epoch {
                    Self::backoff_scan(this_ptr, true);
                    return;
                }
                prev_ptr = current_ptr;
                current_ptr = next_ptr;
            }

            // A memory region can be retired after a `SeqCst` barrier in a `Guard`, and the memory
            // region can only be deallocated after three epoch updates have been observed. This
            // `SeqCst` fence ensures that the epoch update is strictly sequenced relative to a
            // `Guard`, so that the retirement of the memory region is also globally ordered with
            // epoch updates.
            fence(SeqCst);

            // The increase of the fallback reader counter is globally sequenced with the `SeqCst`
            // fence in `new_guard_fallback`, so either the fallback reader observes the retirement
            // of a value or this thread observes the fallback reader. It has to be checked after
            // the other readers: if a fallback reader takes over from another reader, at least one
            // of them is observed.
            if GLOBAL_ROOT.fallback_reader_counter.load(Acquire) != 0 {
                Self::backoff_scan(this_ptr, false);
                return;
            }

            // `Release`: the check above is not covered by the memory barrier.
            let next_epoch = Epoch::from_u8(known_epoch).next();
            GLOBAL_ROOT.epoch.store(next_epoch.into(), Release);

            // Capture the pending-state range, including younger garbage, under the chain lock.
            let (begin_ptr, end_ptr, has_pending) =
                GLOBAL_ROOT.scan_private(this_ptr, Some(next_epoch));

            drop(unlock_guard);

            // Local garbage still needs subsequent epoch observations and bag rotations.
            // This also covers collector links retired while scanning the chain.
            if !(*this_ptr.as_ptr()).bag.is_empty() || has_pending {
                next_epoch_update = next_epoch_update.min(Self::CADENCE - 1);
            }

            // Publish the scan snapshot before callbacks, then merge the reclamation result.
            (*this_ptr.as_ptr()).scan_obliged = false;
            (*this_ptr.as_ptr()).has_pending_work = has_pending;
            (*this_ptr.as_ptr()).next_epoch_update = next_epoch_update;
            if !begin_ptr.is_null() {
                let (pending, has_owned_pending) =
                    CollectorRoot::reclaim_private(this_ptr, begin_ptr, end_ptr);
                (*this_ptr.as_ptr()).scan_obliged |= has_owned_pending;
                (*this_ptr.as_ptr()).has_pending_work |= pending || has_owned_pending;
                if pending {
                    Self::set_has_garbage(this_ptr);
                }
            }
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
    /// Pushes a link onto the global fallback list, marking the chain for scanning.
    #[cold]
    #[inline(never)]
    fn push_fallback(&self, ptr: *mut Link) {
        let mut current = self.fallback_link.load(Relaxed);
        loop {
            unsafe { (*ptr).set_next_ptr(current, Relaxed) };
            match self
                .fallback_link
                .compare_exchange_weak(current, ptr, Release, Relaxed)
            {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        mark_scan_enforced();
    }

    /// Transfers fallback links into the retirement bag.
    #[inline]
    fn collect_pending(&self, collector: NonNull<Collector>) {
        #[cfg(all(test, not(feature = "loom")))]
        tests::run_scan_hook();

        let mut current = self.fallback_link.load(Acquire);
        while !current.is_null() {
            match self
                .fallback_link
                .compare_exchange_weak(current, null_mut(), Acquire, Acquire)
            {
                Ok(mut head) => {
                    while !head.is_null() {
                        let next = unsafe { (*head).next_ptr(Relaxed) };
                        Collector::collect(collector, head);
                        head = next;
                    }
                }
                Err(actual) => current = actual,
            }
        }
    }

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
                Ok(_) => {
                    self.private_dirty.fetch_or(true, Release);
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Processes private states under the chain lock.
    ///
    /// Returns the inclusive pending-state range and whether garbage remains.
    fn scan_private(
        &self,
        this_ptr: NonNull<Collector>,
        epoch: Option<Epoch>,
    ) -> (*mut PrivateState, *mut PrivateState, bool) {
        debug_assert!(matches!(
            Tag::into_tag(self.collectors.load(Relaxed)),
            Tag::First | Tag::Both
        ));

        let is_dirty = self.private_dirty.load(Acquire);
        if epoch.is_some() && !is_dirty && !self.private_pending.load(Relaxed) {
            // Return early if there is nothing to reclaim.
            return (null_mut(), null_mut(), false);
        }
        if is_dirty {
            self.private_dirty.swap(false, Acquire);
        }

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
            let state_has_pending = state.has_queued.load(Relaxed)
                || state
                    .garbage_bags
                    .iter()
                    .any(|bucket| !bucket.load(Relaxed).is_null());
            if state_has_pending {
                // Include younger buckets so reclamation can also identify owned work that
                // still needs epoch advancement, without checking ownership under the lock.
                if begin_ptr.is_null() {
                    begin_ptr = current;
                }
                end_ptr = current;
                has_pending = true;
            }
            prev = current;
            current = next;
        }
        self.private_pending.store(has_pending, Relaxed);
        (begin_ptr, end_ptr, has_pending)
    }

    /// Drains ready queues in the captured pending-state range under a [`Guard`].
    ///
    /// Returns whether queued garbage needs another attempt and whether owned garbage remains.
    fn reclaim_private(
        this_ptr: NonNull<Collector>,
        begin_ptr: *mut PrivateState,
        end_ptr: *mut PrivateState,
    ) -> (bool, bool) {
        let mut current = begin_ptr;
        let mut pending = false;
        let mut has_owned_pending = false;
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
            has_owned_pending |= state.is_owned_by(this_ptr)
                && (state.has_queued.load(Relaxed)
                    || state
                        .garbage_bags
                        .iter()
                        .any(|bucket| !bucket.load(Relaxed).is_null()));
            if current == end_ptr {
                break;
            }
            current = state.next.load(Acquire);
        }
        (pending, has_owned_pending)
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
                arena::release_private_state(Link::cast::<Self>(ptr, offset_of!(Self, link)));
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
        debug_assert_ne!(collector, Collector::invalid());

        #[cfg(all(test, not(feature = "loom")))]
        crate::tests::unit_tests::emulate_panic();
        let ptr = arena::acquire_private_state();
        let cleanup = Defer::new(ptr, arena::release_private_state);
        let state = unsafe { &*ptr };
        // The mutex may allocate native storage lazily on some platforms.
        {
            let _queues = state.queues.lock().unwrap();
        }
        let owner = COLLECTOR_ANCHOR
            .try_with(|_| collector.as_ptr())
            .unwrap_or(null_mut());
        state.collector.store(owner, Relaxed);
        GLOBAL_ROOT.push_private(ptr);
        forget(cleanup);
        ptr
    }

    /// Returns whether this state is exclusively owned by the supplied collector.
    #[inline]
    fn is_owned_by(&self, collector: NonNull<Collector>) -> bool {
        self.collector.load(Acquire) == collector.as_ptr()
    }

    /// Publishes a retired chain under a [`Guard`] and notifies its collector when needed.
    #[inline]
    pub(super) fn push(&self, head: *mut Link, tail: *mut Link, guard: &Guard) {
        let collector = guard.collector_ptr();
        let owner = self.collector.load(Relaxed);
        if !owner.is_null() && owner != collector.as_ptr() {
            self.collector.store(null_mut(), Release);
        }
        if self.push_internal(head, tail, guard.epoch()) {
            // Let future scanners see the new work.
            GLOBAL_ROOT.private_dirty.fetch_or(true, Release);
            if collector != Collector::invalid() {
                // The first pusher must complete a scan even if this state is already shared.
                unsafe { (*collector.as_ptr()).scan_obliged = true };
            }
            Collector::set_has_garbage(collector);
        }
    }

    /// Synchronously deallocates all garbage in the state and marks it closed.
    pub(super) fn close(state: *mut Self) {
        {
            let state = unsafe { &*state };
            // It may wait for `advance` to finish.
            let mut queues = state.queues.lock().unwrap();
            let garbage = state
                .garbage_bags
                .each_ref()
                .map(|bucket| bucket.swap(null_mut(), Acquire));
            for head in garbage.into_iter().rev() {
                Collector::dealloc(head);
            }
            Self::drain_queues(&mut queues);
            state.has_queued.store(false, Release);
        }
        unsafe { (*state).closed.store(true, Release) };
        GLOBAL_ROOT.private_dirty.fetch_or(true, Release);
        mark_scan_enforced();
    }

    /// Inserts a retired chain into an epoch bucket without locking.
    ///
    /// Returns whether the bucket changed from empty to nonempty.
    #[inline]
    fn push_internal(&self, head: *mut Link, tail: *mut Link, epoch: Epoch) -> bool {
        let bucket = &self.garbage_bags[usize::from(u8::from(epoch)) % 4];
        let mut current = bucket.load(Relaxed);
        loop {
            unsafe {
                (*tail).set_next_ptr(current, Relaxed);
            }
            match bucket.compare_exchange_weak(current, head, Release, Relaxed) {
                Ok(_) => return current.is_null(),
                Err(actual) => current = actual,
            }
        }
    }

    /// Drains separate ready chains while holding the queue mutex throughout callbacks.
    #[inline]
    fn drain_queues(queues: &mut [*mut Link; 4]) {
        for head in std::mem::replace(queues, [null_mut(); 4]) {
            Collector::dealloc(head);
        }
    }

    /// Moves the epoch bucket that becomes eligible at `epoch` into a ready queue, without
    /// waiting for the queue mutex.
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

impl GarbageBag {
    /// Creates a new [`GarbageBag`].
    #[inline]
    const fn new() -> Self {
        Self {
            prev: null_mut(),
            current: null_mut(),
            ahead: null_mut(),
            next: null_mut(),
        }
    }

    /// Returns `true` if the [`GarbageBag`] contains no items.
    #[inline]
    const fn is_empty(&self) -> bool {
        self.prev.is_null() && self.current.is_null() && self.ahead.is_null() && self.next.is_null()
    }

    /// Pushes a pointer onto the current queue.
    #[inline]
    fn push(&mut self, ptr: *mut Link) {
        unsafe {
            (*ptr).set_next_ptr(self.current, Relaxed);
            self.current = ptr;
        }
    }

    /// Pushes a pointer onto the queue for the epoch after the current one.
    #[cold]
    fn push_ahead(&mut self, ptr: *mut Link) {
        unsafe {
            (*ptr).set_next_ptr(self.ahead, Relaxed);
            self.ahead = ptr;
        }
    }

    /// Pops all retired memory chunks from its queues.
    #[inline]
    const fn pop_all(&mut self) -> [*mut Link; 4] {
        unsafe {
            [
                replace(&raw mut self.prev, null_mut()),
                replace(&raw mut self.current, null_mut()),
                replace(&raw mut self.ahead, null_mut()),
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
        self.current = self.ahead;
        self.ahead = null_mut();

        let empty = self.next.is_null() && self.prev.is_null() && self.current.is_null();
        (link, empty)
    }
}

impl CollectorAnchor {
    /// Allocates a new [`Collector`] instance.
    #[inline]
    fn alloc(&self) -> NonNull<Collector> {
        let _: &CollectorAnchor = self;
        #[cfg(all(test, not(feature = "loom")))]
        crate::tests::unit_tests::emulate_panic();
        let ptr = arena::acquire_collector();
        Collector::push(ptr);
        unsafe { NonNull::new_unchecked(ptr) }
    }

    /// Removes other quiescent shutdown collectors while keeping the current collector linked.
    fn cleanup_chain(this_ptr: *mut Collector) -> bool {
        let Ok(head_ptr) = Collector::lock_chain() else {
            return false;
        };
        let guard = Defer::new((), |()| Collector::unlock_chain());
        unsafe {
            let mut current_ptr = head_ptr;
            let mut found = false;
            while !current_ptr.is_null() {
                if current_ptr == this_ptr {
                    found = true;
                } else if ((*current_ptr).state.load(Acquire)
                    & (Collector::INVALID | Collector::INACTIVE))
                    != (Collector::INVALID | Collector::INACTIVE)
                {
                    return false;
                }
                current_ptr = (*current_ptr).next.load(Acquire);
            }
            if !found || Collector::has_fallback_readers() {
                return false;
            }
            let next_ptr = (*this_ptr).next.load(Acquire);
            #[allow(deprecated)]
            let result = GLOBAL_ROOT
                .collectors
                .fetch_update(Release, Relaxed, |head| {
                    if Tag::unset_tag(head) == head_ptr {
                        Some(Tag::update_tag(this_ptr, Tag::into_tag(head)).cast_mut())
                    } else {
                        None
                    }
                });
            if result.is_err() {
                return false;
            }
            (*this_ptr).next.store(null_mut(), Release);
            GLOBAL_ROOT.scan_private(NonNull::new_unchecked(this_ptr), None);
            drop(guard);
            current_ptr = head_ptr;
            while !current_ptr.is_null() {
                let next_ptr = if current_ptr == this_ptr {
                    next_ptr
                } else {
                    (*current_ptr).next.load(Acquire)
                };
                if current_ptr != this_ptr {
                    arena::release_collector(current_ptr);
                }
                current_ptr = next_ptr;
            }
            true
        }
    }

    /// Detaches the current collector if it is the only linked [`Collector`].
    fn detach_current(this_ptr: *mut Collector) -> bool {
        let Ok(head) = Collector::lock_chain() else {
            return false;
        };
        let _guard = Defer::new((), |()| Collector::unlock_chain());
        if head != this_ptr || unsafe { !(*this_ptr).next.load(Acquire).is_null() } {
            return false;
        }
        #[allow(deprecated)]
        GLOBAL_ROOT
            .collectors
            .fetch_update(Release, Relaxed, |head| {
                if Tag::unset_tag(head) == this_ptr {
                    Some(Tag::update_tag(null::<Collector>(), Tag::into_tag(head)).cast_mut())
                } else {
                    None
                }
            })
            .is_ok()
    }
}

impl Drop for CollectorAnchor {
    /// Marks the local collector as shutting down when dropped, finishing shutdown
    /// immediately if no guards remain.
    #[inline]
    fn drop(&mut self) {
        unsafe {
            LOCAL_COLLECTOR.with(|local_collector| {
                let local_ptr = local_collector.get();
                let Some(this_ptr) = NonNull::new(*local_ptr) else {
                    return;
                };

                let has_guards = (*this_ptr.as_ptr()).num_readers != 0;
                if !has_guards {
                    let epoch = Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed));
                    (*this_ptr.as_ptr()).epoch = epoch;
                    (*this_ptr.as_ptr()).num_readers = 1;
                    (*this_ptr.as_ptr()).state.store(epoch.into(), Relaxed);
                    std::sync::atomic::fence(SeqCst);
                }

                let mut current = GLOBAL_ROOT.private_states.load(Acquire);
                while !current.is_null() {
                    let state = &*current;
                    if state.collector.load(Relaxed) == *local_ptr {
                        state.collector.store(null_mut(), Release);
                    }
                    current = state.next.load(Acquire);
                }

                (*this_ptr.as_ptr())
                    .state
                    .fetch_or(Collector::INVALID, Release);
                *local_ptr = null_mut();
                if has_guards {
                    mark_scan_enforced();
                } else {
                    Collector::finish_shutdown(this_ptr);
                }
            });
        }
    }
}

/// Marks the head of the chain to indicate that a scan is enforced.
#[inline]
fn mark_scan_enforced() {
    // `Tag::Second` indicates that there is a garbage `Collector`.
    #[allow(deprecated)]
    let _result = GLOBAL_ROOT.collectors.fetch_update(Release, Relaxed, |p| {
        // It is written even if the chain is already marked: the thread that clears the mark has to
        // observe everything that happened before this call.
        let new_tag = match Tag::into_tag(p) {
            Tag::None | Tag::Second => Tag::Second,
            Tag::First | Tag::Both => Tag::Both,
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
    private_dirty: AtomicBool::new(false),
    private_pending: AtomicBool::new(false),
    fallback_link: AtomicPtr::new(null_mut()),
    fallback_reader_counter: AtomicUsize::new(0),
};

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use std::cell::RefCell;
    use std::panic::panic_any;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::link::DeferredClosure;
    use crate::{AtomicOwned, AtomicShared, Bag, Guard, Owned, Queue, Shared, Stack};

    thread_local! {
        static SCAN_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Runs the hook of this thread between the two checks of the fallback reader counter in
    /// `scan`.
    pub(super) fn run_scan_hook() {
        if let Ok(Some(hook)) = SCAN_HOOK.try_with(RefCell::take) {
            hook();
        }
    }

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
    fn collector_scan_state() {
        struct Callback {
            collector: NonNull<Collector>,
            link: Link,
        }

        for local_garbage in [false, true] {
            for scan_obliged in [false, true] {
                for has_pending_work in [false, true] {
                    for countdown in [0, 1, Collector::BACKOFF, Collector::CADENCE] {
                        let mut collector = Collector::new();
                        let this_ptr = NonNull::from(&mut collector);
                        if local_garbage {
                            Collector::collect(this_ptr, DeferredClosure::alloc(|| {}));
                        }
                        collector.scan_obliged = scan_obliged;
                        collector.has_pending_work = has_pending_work;
                        collector.next_epoch_update = countdown;
                        let this_ptr = NonNull::from(&mut collector);
                        Collector::rotate_bags(this_ptr);
                        assert_eq!(
                            collector.next_epoch_update,
                            if local_garbage || scan_obliged || has_pending_work {
                                countdown.min(Collector::CADENCE - 1)
                            } else {
                                Collector::CADENCE
                            }
                        );
                        assert_eq!(collector.scan_obliged, scan_obliged);
                        assert_eq!(collector.has_pending_work, has_pending_work);

                        for found_stale_collector in [false, true] {
                            collector.has_pending_work = has_pending_work;
                            let this_ptr = NonNull::from(&mut collector);
                            Collector::backoff_scan(this_ptr, found_stale_collector);
                            let must_retry = local_garbage || scan_obliged || found_stale_collector;
                            assert_eq!(collector.has_pending_work, has_pending_work && must_retry);
                            assert_eq!(collector.scan_obliged, scan_obliged);
                            assert_eq!(
                                collector.next_epoch_update,
                                if must_retry {
                                    Collector::BACKOFF
                                } else {
                                    Collector::CADENCE
                                }
                            );
                        }
                        for head in collector.bag.pop_all() {
                            Collector::dealloc(head);
                        }
                        collector.reset(0);
                        assert!(!collector.has_pending_work);
                        assert!(!collector.scan_obliged);
                        assert_eq!(collector.next_epoch_update, Collector::CADENCE);
                    }
                }
            }
        }

        let mut collector = Collector::new();
        collector.next_epoch_update = Collector::BACKOFF;
        let this_ptr = NonNull::from(&mut collector);
        let mut callback = Callback {
            collector: this_ptr,
            link: Link::new_unique(|link| {
                let callback =
                    unsafe { &*Link::cast::<Callback>(link, offset_of!(Callback, link)) };
                assert_eq!(
                    unsafe { (*callback.collector.as_ptr()).next_epoch_update },
                    Collector::CADENCE
                );
                Collector::collect(callback.collector, DeferredClosure::alloc(|| {}));
                Collector::accelerate(callback.collector);
            }),
        };
        let link = ptr::from_mut(&mut callback)
            .map_addr(|addr| addr + offset_of!(Callback, link))
            .cast::<Link>();
        unsafe { (*this_ptr.as_ptr()).bag.next = link };
        Collector::rotate_bags(this_ptr);
        assert_eq!(collector.next_epoch_update, 0);
        assert!(!collector.bag.is_empty());
        for head in collector.bag.pop_all() {
            Collector::dealloc(head);
        }
    }

    #[test]
    fn private_scan_idle_notifications() {
        let root = CollectorRoot::default();
        root.collectors.store(
            Tag::update_tag(null::<Collector>(), Tag::First).cast_mut(),
            Relaxed,
        );
        let mut collector = Collector::new();
        let this_ptr = NonNull::from(&mut collector);
        let state = PrivateState::new();
        root.push_private(ptr::from_ref(&state).cast_mut());
        assert!(root.private_dirty.load(Relaxed));
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(0))),
            (null_mut(), null_mut(), false)
        );
        assert!(!root.private_dirty.load(Relaxed));
        assert!(!root.private_pending.load(Relaxed));

        let dropped = Arc::new(AtomicUsize::new(0));
        let count = dropped.clone();
        let link = DeferredClosure::alloc(move || {
            count.fetch_add(1, Relaxed);
        });
        state.push_internal(link, link, Epoch::from_u8(0));
        // Local test roots receive the same post-publication notification as GLOBAL_ROOT.
        root.private_dirty.store(true, Release);
        for epoch in [1, 2, 3] {
            let (begin, end, pending) = root.scan_private(this_ptr, Some(Epoch::from_u8(epoch)));
            assert!(pending);
            assert!(root.private_pending.load(Relaxed));
            assert!(!root.private_dirty.load(Relaxed));
            assert_eq!(
                CollectorRoot::reclaim_private(this_ptr, begin, end),
                (false, false)
            );
            assert_eq!(dropped.load(Relaxed), usize::from(epoch == 3));
        }
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(4))),
            (null_mut(), null_mut(), false)
        );
        assert!(!root.private_pending.load(Relaxed));
        // Idle scans preserve the registered empty state and need no traversal.
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(5))),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(
            root.private_states.load(Relaxed),
            ptr::from_ref(&state).cast_mut()
        );

        PrivateState::close(ptr::from_ref(&state).cast_mut());
        // Without a notification, the cached idle fast path must not walk the list.
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(6))),
            (null_mut(), null_mut(), false)
        );
        assert!(!root.private_states.load(Relaxed).is_null());
        root.private_dirty.store(true, Release);
        assert_eq!(
            root.scan_private(this_ptr, Some(Epoch::from_u8(7))),
            (null_mut(), null_mut(), false)
        );
        assert!(root.private_states.load(Relaxed).is_null());
        assert_eq!(retired_count(this_ptr), 1);
    }

    #[test]
    fn garbage_bag_ahead() {
        let mut bag = GarbageBag::new();
        bag.push_ahead(DeferredClosure::alloc(|| ()));
        for _ in 0..3 {
            let (link, empty) = bag.rotate();
            assert!(link.is_null() && !empty);
        }
        let (link, empty) = bag.rotate();
        assert!(!link.is_null() && empty);
        Collector::dealloc(link);
    }

    #[test]
    fn rotate_bags_preserves_young_shared_work() {
        let root = CollectorRoot::default();
        root.collectors.store(
            Tag::update_tag(null::<Collector>(), Tag::First).cast_mut(),
            Relaxed,
        );
        let mut collector = Collector::new();
        let this_ptr = NonNull::from(&mut collector);
        let state = PrivateState::new();
        root.push_private(ptr::from_ref(&state).cast_mut());
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let link = DeferredClosure::alloc(move || {
            count.fetch_add(1, Relaxed);
        });
        state.push_internal(link, link, Epoch::from_u8(0));
        let (begin, end, has_pending) = root.scan_private(this_ptr, Some(Epoch::from_u8(1)));
        assert!(has_pending);
        let (pending, owned) = CollectorRoot::reclaim_private(this_ptr, begin, end);
        assert!(!pending && !owned);
        collector.has_pending_work = has_pending || pending || owned;
        collector.next_epoch_update = Collector::CADENCE - 1;
        let this_ptr = NonNull::from(&mut collector);
        Collector::rotate_bags(this_ptr);
        assert!(collector.bag.is_empty());
        assert!(!collector.scan_obliged);
        assert_eq!(collector.next_epoch_update, Collector::CADENCE - 1);
        assert_eq!(completed.load(Relaxed), 0);

        let (begin, end, _) = root.scan_private(this_ptr, Some(Epoch::from_u8(3)));
        assert_eq!(
            CollectorRoot::reclaim_private(this_ptr, begin, end),
            (false, false)
        );
        assert_eq!(completed.load(Relaxed), 1);
        let (_, _, has_pending) = root.scan_private(this_ptr, None);
        assert!(!has_pending);
        collector.has_pending_work = has_pending;
        Collector::rotate_bags(NonNull::from(&mut collector));
        assert_eq!(collector.next_epoch_update, Collector::CADENCE);
    }

    #[test]
    fn fallback() {
        let root = Arc::new(CollectorRoot::default());
        let completed = Arc::new(AtomicUsize::new(0));
        let finished = AtomicUsize::new(0);
        let count = completed.clone();
        root.push_fallback(DeferredClosure::alloc(move || {
            count.fetch_add(1, Relaxed);
        }));
        let mut collector = Collector::new();
        for _ in 0..4 {
            Collector::dealloc(collector.bag.rotate().0);
        }
        assert_eq!(completed.load(Relaxed), 0);
        thread::scope(|scope| {
            for _ in 0..4 {
                let root = root.clone();
                let completed = completed.clone();
                let finished = &finished;
                scope.spawn(move || {
                    for _ in 0..16 {
                        let completed = completed.clone();
                        root.push_fallback(DeferredClosure::alloc(move || {
                            completed.fetch_add(1, Relaxed);
                        }));
                    }
                    finished.fetch_add(1, Release);
                });
            }
            while finished.load(Acquire) != 4 {
                root.collect_pending(NonNull::from(&mut collector));
                thread::yield_now();
            }
        });
        root.collect_pending(NonNull::from(&mut collector));
        assert!(root.fallback_link.load(Acquire).is_null());
        for _ in 0..2 {
            Collector::dealloc(collector.bag.rotate().0);
            assert_eq!(completed.load(Relaxed), 0);
        }
        // The global epoch may be ahead of the one of `collector`.
        for _ in 0..2 {
            Collector::dealloc(collector.bag.rotate().0);
        }
        assert_eq!(completed.load(Relaxed), 65);
    }

    #[test]
    fn shutdown_preserve_fallback() {
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let guard = Guard::new();
        GLOBAL_ROOT.push_fallback(DeferredClosure::alloc(move || {
            count.fetch_add(1, Relaxed);
        }));

        Collector::clear::<true>(guard.collector_ptr().as_ptr());
        assert_eq!(completed.load(Relaxed), 0);
        drop(guard);

        while completed.load(Relaxed) != 1 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn shutdown_fallback_reader() {
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let guard = Guard::new();
        Collector::new_guard(Collector::invalid());
        let fallback_reader = Defer::new((), |()| Collector::end_guard(Collector::invalid()));
        thread::spawn(move || {
            Guard::new().defer_execute(move || {
                count.fetch_add(1, Relaxed);
            });
        })
        .join()
        .unwrap();

        // The fallback reader may still access the link retired by the other thread.
        CollectorAnchor::cleanup_chain(guard.collector_ptr().as_ptr());
        assert_eq!(completed.load(Relaxed), 0);
        drop(guard);
        drop(fallback_reader);

        while completed.load(Relaxed) != 1 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn shutdown_new_fallback_reader() {
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let guard = Guard::new();
        guard.defer_execute(move || {
            // A fallback reader appears during cleanup, and then another link is retired.
            Collector::new_guard(Collector::invalid());
            count.fetch_add(1, Relaxed);
            Guard::new().defer_execute(move || {
                count.fetch_add(1, Relaxed);
            });
        });
        Collector::clear::<true>(guard.collector_ptr().as_ptr());
        drop(guard);

        while completed.load(Relaxed) == 0 {
            Guard::new().accelerate();
            thread::yield_now();
        }
        let fallback_reader = Defer::new((), |()| Collector::end_guard(Collector::invalid()));
        for _ in 0..8 {
            Guard::new().accelerate();
        }
        assert_eq!(completed.load(Relaxed), 1);
        drop(fallback_reader);

        while completed.load(Relaxed) != 2 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn fallback_retire_after_shutdown() {
        struct Count(Arc<AtomicUsize>);
        impl Drop for Count {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        struct Late {
            _owned: Owned<Count>,
            _shared: Shared<Count>,
            _atomic_owned: AtomicOwned<Count>,
            _atomic_shared: AtomicShared<Count>,
            _stack: Stack<Count>,
            _queue: Queue<Count>,
            _bag: Bag<Count, 1>,
        }
        impl Drop for Late {
            fn drop(&mut self) {
                assert!(COLLECTOR_ANCHOR.try_with(|_| ()).is_err());
            }
        }
        thread_local! {
            static LATE: RefCell<Option<Late>> = const { RefCell::new(None) };
        }
        let completed = Arc::new(AtomicUsize::new(0));
        let worker_count = completed.clone();
        let guard = Guard::new();
        thread::spawn(move || {
            LATE.with(|late| {
                let stack = Stack::new();
                let queue = Queue::new();
                let bag = Bag::new();
                for _ in 0..2 {
                    stack.push(Count(worker_count.clone()));
                    queue.push(Count(worker_count.clone()));
                    bag.push(Count(worker_count.clone()));
                }
                *late.borrow_mut() = Some(Late {
                    _owned: Owned::new(Count(worker_count.clone())),
                    _shared: Shared::new(Count(worker_count.clone())),
                    _atomic_owned: AtomicOwned::new(Count(worker_count.clone())),
                    _atomic_shared: AtomicShared::new(Count(worker_count)),
                    _stack: stack,
                    _queue: queue,
                    _bag: bag,
                });
            });
            drop(Guard::new());
        })
        .join()
        .unwrap();
        for _ in 0..8 {
            Guard::new().accelerate();
        }
        assert_eq!(completed.load(Relaxed), 2);
        drop(guard);
        while completed.load(Relaxed) != 10 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn guard_survive_shutdown() {
        struct Late {
            guards: Vec<Guard>,
            ready: Sender<()>,
            resume: Receiver<()>,
        }
        impl Drop for Late {
            fn drop(&mut self) {
                assert!(COLLECTOR_ANCHOR.try_with(|_| ()).is_err());
                let collector = self.guards[0].collector_ptr();
                unsafe {
                    assert_eq!((*collector.as_ptr()).num_readers, 2);
                    assert_eq!(
                        (*collector.as_ptr()).state.load(Relaxed),
                        u8::from((*collector.as_ptr()).epoch) | Collector::INVALID
                    );
                }
                drop(self.guards.pop());
                self.guards[0].accelerate();
                self.ready.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(self.guards[0].has_garbage());
                drop(self.guards.pop());
            }
        }
        thread_local! {
            static LATE_GUARDS: RefCell<Option<Late>> = const { RefCell::new(None) };
        }
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            LATE_GUARDS.with(|late| {
                let guards = vec![Guard::new(), Guard::new()];
                guards[0].defer_execute(move || {
                    count.fetch_add(1, Relaxed);
                });
                *late.borrow_mut() = Some(Late {
                    guards,
                    ready: ready_tx,
                    resume: resume_rx,
                });
            });
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let count = completed.clone();
        thread::spawn(move || {
            Guard::new().defer_execute(move || {
                count.fetch_add(1, Relaxed);
            });
        })
        .join()
        .unwrap();
        assert_eq!(completed.load(Relaxed), 0);
        for _ in 0..8 {
            Guard::new().accelerate();
        }
        assert_eq!(completed.load(Relaxed), 0);
        resume_tx.send(()).unwrap();
        worker.join().unwrap();
        while completed.load(Relaxed) != 2 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    /// Returns the epoch announced by the thread that owns the [`Guard`].
    fn announced(guard: &Guard) -> Epoch {
        unsafe { (*guard.collector_ptr().as_ptr()).epoch }
    }

    /// Creates a [`Guard`] in the specified epoch.
    fn guard_at(epoch: Epoch) -> Guard {
        loop {
            let guard = Guard::new();
            if epoch.in_same_generation(announced(&guard)) {
                return guard;
            }
            guard.accelerate();
            drop(guard);
            thread::yield_now();
        }
    }

    /// Keeps a [`Guard`] in another thread until the returned closure is called.
    fn hold<F: FnOnce() -> Guard + Send + 'static>(guard: F) -> impl FnOnce() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _guard = guard();
            ready_tx.send(()).unwrap();
            assert!(release_rx.recv().is_err());
        });
        ready_rx.recv().unwrap();
        move || {
            drop(release_tx);
            thread.join().unwrap();
        }
    }

    #[test]
    fn guard_takeover() {
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let guard = Guard::new();
        let epoch = announced(&guard);
        let release_guard = hold(move || guard_at(epoch.next()));

        // The global epoch is ahead of the epoch announced by this thread.
        guard.defer_execute(move || {
            count.fetch_add(1, Relaxed);
        });
        drop(guard);
        drop(guard_at(epoch.next()));
        drop(guard_at(epoch.next().next()));

        // Another guard takes over: the global epoch advances once more.
        let release_second_guard = hold(move || guard_at(epoch.next().next()));
        release_guard();
        drop(guard_at(epoch.next().next().next()));
        assert_eq!(completed.load(Relaxed), 0);
        release_second_guard();

        while completed.load(Relaxed) != 1 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn fallback_guard_takeover() {
        let completed = Arc::new(AtomicUsize::new(0));
        let count = completed.clone();
        let guard = Guard::new();
        let epoch = announced(&guard);
        let release_guard = hold(move || guard_at(epoch.next()));

        // The global epoch is ahead of the epoch announced by this thread.
        guard.defer_execute(move || {
            count.fetch_add(1, Relaxed);
        });
        drop(guard);
        drop(guard_at(epoch.next()));
        drop(guard_at(epoch.next().next()));

        // Another guard takes over: the global epoch advances once more.
        let release_second_guard = hold(move || guard_at(epoch.next().next()));
        release_guard();
        drop(guard_at(epoch.next().next().next()));

        // The fallback guard takes over while this thread is scanning the chain.
        let (hook_tx, hook_rx) = mpsc::channel();
        SCAN_HOOK.set(Some(Box::new(move || {
            hook_tx.send(hold(Guard::new_fallback)).unwrap();
            release_second_guard();
        })));
        let release_fallback_guard = loop {
            Guard::new().accelerate();
            if let Ok(release) = hook_rx.try_recv() {
                break release;
            }
            thread::yield_now();
        };
        for _ in 0..8 {
            Guard::new().accelerate();
        }
        assert_eq!(completed.load(Relaxed), 0);
        release_fallback_guard();

        while completed.load(Relaxed) != 1 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    }

    #[test]
    fn stale_reader_scan_backoff() {
        let guard = Guard::new();
        let old_epoch = unsafe { (*guard.collector_ptr().as_ptr()).epoch };
        thread::spawn(move || {
            loop {
                let guard = Guard::new();
                if guard.epoch() != old_epoch {
                    break;
                }
                guard.accelerate();
                drop(guard);
                thread::yield_now();
            }

            let guard = Guard::new();
            let collector = guard.collector_ptr();
            let epoch = guard.epoch();
            drop(guard);
            loop {
                Guard::new().accelerate();
                if unsafe { (*collector.as_ptr()).next_epoch_update } == Collector::BACKOFF {
                    break;
                }
                thread::yield_now();
            }
            unsafe {
                assert_eq!((*collector.as_ptr()).num_readers, 0);
                assert_ne!(
                    (*collector.as_ptr()).state.load(Relaxed) & Collector::INACTIVE,
                    0
                );
            }
            for remaining in (0..Collector::BACKOFF).rev() {
                drop(Guard::new());
                assert_eq!(
                    unsafe { (*collector.as_ptr()).next_epoch_update },
                    remaining
                );
            }
            drop(Guard::new());
            assert_eq!(Guard::new().epoch(), epoch);
        })
        .join()
        .unwrap();
        drop(guard);
    }

    #[test]
    fn scan_obligations() {
        for kind in ["idle", "local", "shared", "owned", "cross_thread"] {
            thread::spawn(move || {
                let guard = Guard::new();
                let collector = guard.collector_ptr();
                assert!(!guard.has_garbage());
                let old_epoch = unsafe { (*collector.as_ptr()).epoch };
                let state = PrivateState::new();
                let mut other_collector = Collector::new();
                let (advanced_tx, advanced_rx) = mpsc::channel();
                let (resume_tx, resume_rx) = mpsc::channel();
                let scanner = thread::spawn(move || {
                    loop {
                        let guard = Guard::new();
                        if guard.epoch() != old_epoch {
                            break;
                        }
                        guard.accelerate();
                        drop(guard);
                        thread::yield_now();
                    }
                    advanced_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                });
                advanced_rx.recv_timeout(Duration::from_secs(10)).unwrap();

                if kind == "local" {
                    Collector::collect(collector, DeferredClosure::alloc(|| {}));
                    assert!(!unsafe { (*collector.as_ptr()).scan_obliged });
                } else if kind != "idle" {
                    if kind == "owned" {
                        state.collector.store(collector.as_ptr(), Relaxed);
                    } else if kind == "cross_thread" {
                        state.collector.store(&raw mut other_collector, Relaxed);
                    }
                    let link = DeferredClosure::alloc(|| {});
                    state.push(link, link, &guard);
                    assert!(guard.has_garbage());
                    assert!(unsafe { (*collector.as_ptr()).scan_obliged });
                    assert_eq!(state.is_owned_by(collector), kind == "owned");
                    if kind != "owned" {
                        assert!(state.collector.load(Relaxed).is_null());
                    }

                    unsafe {
                        (*collector.as_ptr()).scan_obliged = false;
                        (*collector.as_ptr()).next_epoch_update = Collector::CADENCE;
                    }
                    let link = DeferredClosure::alloc(|| {});
                    state.push(link, link, &guard);
                    assert!(!guard.has_garbage());
                    assert!(!unsafe { (*collector.as_ptr()).scan_obliged });
                    unsafe { (*collector.as_ptr()).scan_obliged = true };
                }
                assert_eq!(
                    unsafe {
                        !(*collector.as_ptr()).bag.is_empty() || (*collector.as_ptr()).scan_obliged
                    },
                    kind != "idle"
                );
                guard.accelerate();
                drop(guard);
                unsafe {
                    let can_idle = kind == "idle" && (*collector.as_ptr()).bag.is_empty();
                    assert_eq!(
                        (*collector.as_ptr()).next_epoch_update,
                        if can_idle {
                            Collector::CADENCE
                        } else {
                            Collector::BACKOFF
                        }
                    );
                }
                PrivateState::close(ptr::from_ref(&state).cast_mut());
                resume_tx.send(()).unwrap();
                scanner.join().unwrap();
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn private_push_notifies_only_for_empty_bucket() {
        let state = PrivateState::new();
        let notifications = AtomicUsize::new(0);
        let completed = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            for _ in 0..8 {
                let state = &state;
                let notifications = &notifications;
                let completed = completed.clone();
                scope.spawn(move || {
                    let link = DeferredClosure::alloc(move || {
                        completed.fetch_add(1, Relaxed);
                    });
                    if state.push_internal(link, link, Epoch::from_u8(0)) {
                        notifications.fetch_add(1, Relaxed);
                    }
                });
            }
        });
        assert_eq!(notifications.load(Relaxed), 1);
        state.advance(Epoch::from_u8(3));
        {
            let mut queues = state.queues.lock().unwrap();
            PrivateState::drain_queues(&mut queues);
            state.has_queued.store(false, Relaxed);
        }
        assert_eq!(completed.load(Relaxed), 8);

        let link = DeferredClosure::alloc(|| {});
        assert!(state.push_internal(link, link, Epoch::from_u8(0)));
        let link = DeferredClosure::alloc(|| {});
        assert!(state.push_internal(link, link, Epoch::from_u8(1)));
        let link = DeferredClosure::alloc(|| {});
        assert!(!state.push_internal(link, link, Epoch::from_u8(1)));
        PrivateState::close(ptr::from_ref(&state).cast_mut());
    }

    #[test]
    fn private_survive_nested_panic() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic_any(PanicOnDrop);
            }
        }

        let callbacks: [fn(*mut Link); 2] = [
            |_| panic!("retired instance destructor"),
            |_| panic_any(PanicOnDrop),
        ];
        for callback in callbacks {
            let completed = Arc::new(AtomicUsize::new(0));
            let tail_completed = completed.clone();
            let tail = DeferredClosure::alloc(move || {
                tail_completed.fetch_add(1, Relaxed);
            });
            let mut state = PrivateState::new();
            state.push_internal(tail, tail, Epoch::from_u8(0));
            let link = Link::new_unique(callback);
            let link_ptr = ptr::from_ref(&link).cast_mut();
            state.push_internal(link_ptr, link_ptr, Epoch::from_u8(0));
            PrivateState::close(ptr::from_ref(&state).cast_mut());
            assert_eq!(completed.load(Relaxed), 1);
            assert!(state.closed.load(Acquire));
            assert!(!state.queues.is_poisoned());
            state.reset(0);
            PrivateState::close(ptr::from_ref(&state).cast_mut());
            assert!(!state.queues.is_poisoned());
        }
    }

    #[test]
    fn private_close_and_scan() {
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
            PrivateState::close(pointers[index]);
            assert!(states[index].closed.load(Acquire));
        }
        assert_eq!(root.private_states.load(Acquire), pointers[4]);
        assert_eq!(retired_count(this_ptr), 0);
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

        PrivateState::close(pointers[3]);
        assert_eq!(
            root.scan_private(this_ptr, None),
            (null_mut(), null_mut(), false)
        );
        assert_eq!(root.private_states.load(Acquire), pointers[1]);
        PrivateState::close(pointers[1]);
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
