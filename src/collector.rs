use std::cell::UnsafeCell;
use std::mem::{ManuallyDrop, offset_of};
use std::panic::catch_unwind;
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
    head: AtomicPtr<Collector>,
    /// Private-state list head. Insertion is lock-free; removal uses the collector-chain lock.
    private_states: AtomicPtr<PrivateState>,
}

/// Private retirement ownership is independent of the thread accepting an object.
#[repr(align(128))]
pub(super) struct PrivateState {
    /// Retired links grouped by epoch.
    garbage_bags: [AtomicPtr<Link>; 4],
    /// Ready links and callback completion state.
    queues: Mutex<PrivateQueue>,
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

#[derive(Debug)]
struct PrivateQueue {
    /// First link ready for reclamation.
    head: *mut Link,
    /// Number of callbacks currently running.
    in_flight: usize,
    /// Whether close owns draining.
    closing: bool,
}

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

    /// Returns the slot ID in the arena allocator.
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

    /// Notifies the collector that a new [`Guard`](super::Guard) is being created.
    ///
    /// # Panics
    ///
    /// The method may panic if the number of readers has reached `u32::MAX`.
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
                    || Tag::into_tag(GLOBAL_ROOT.head.load(Relaxed)) == Tag::Second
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

    /// Deallocates the [`Link`].
    ///
    /// Returns the number of deallocated memory chunks.
    pub(super) fn dealloc(mut link: *mut Link) -> usize {
        let mut link_len = 0;
        while !link.is_null() {
            link_len += 1;
            unsafe {
                let next_ptr = (*link).next_ptr(Relaxed);
                let _result: Result<(), _> = catch_unwind(|| {
                    // Silently ignore any errors.
                    let dealloc_fn = (*link).dealloc_fn();
                    dealloc_fn(link);
                });
                link = next_ptr;
            }
        }
        link_len
    }

    /// Clears all retired memory chunks for dropping or recycling the [`Collector`].
    ///
    /// Returns `false` if the cleanup failed.
    pub(super) fn clear<const COMPLETE_CLEANUP: bool>(this_ptr: *mut Self) -> bool {
        if COMPLETE_CLEANUP && !GLOBAL_ROOT.head().is_null() {
            // Complete cleanup failed due to a newly spawned thread.
            return false;
        }

        unsafe {
            loop {
                // Only complete cleanup may immediately free newly unlinked states.
                // Ordinary clear runs after epoch reclamation and must not retire new
                // states into the bags it is about to free while readers may be active.
                if COMPLETE_CLEANUP && !GLOBAL_ROOT.private_states.load(Acquire).is_null() {
                    while Self::lock_chain().is_err() {
                        std::hint::spin_loop();
                    }
                    let unlock_guard = Defer::new((), |()| Self::unlock_chain());
                    if !GLOBAL_ROOT.head().is_null() {
                        return false;
                    }
                    GLOBAL_ROOT.scan_private(NonNull::new_unchecked(this_ptr), None);
                    drop(unlock_guard);
                    if !GLOBAL_ROOT.head().is_null() {
                        return false;
                    }
                }
                // Scan even with an empty bag: close only publishes a flag, and
                // callbacks in the preceding batch may have closed more states.
                if (*this_ptr).bag.is_empty() {
                    break;
                }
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
        let mut current = GLOBAL_ROOT.head.load(Relaxed);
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
                .head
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
                            .head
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
            // Age every registered private state once per successful advance. No callbacks
            // run here; publication/rotation is ordered by each state's metadata mutex.
            GLOBAL_ROOT.scan_private(this_ptr, Some(next_epoch));
            GLOBAL_ROOT.epoch.store(next_epoch.into(), Relaxed);
            drop(unlock_guard);
            // Local garbage still needs subsequent epoch observations and bag rotations.
            // This also covers collector links retired while scanning the chain.
            if !(*this_ptr.as_ptr()).bag.is_empty() {
                next_epoch_update = next_epoch_update.min(Self::CADENCE - 1);
            }
            // Publish the retry state before callbacks. A callback can schedule work in
            // a new private state absent from reclaim_private's traversal, or accelerate
            // collection; neither request may be overwritten after reclamation.
            (*this_ptr.as_ptr()).next_epoch_update = next_epoch_update;
            if GLOBAL_ROOT.reclaim_private() {
                Self::set_has_garbage(this_ptr);
            }
            *retry_guard.val() = false;
        }
    }

    /// Acquires the lock on the collector chain.
    #[inline]
    fn lock_chain() -> Result<*mut Self, *mut Self> {
        #[allow(deprecated)]
        GLOBAL_ROOT
            .head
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
            let result = GLOBAL_ROOT.head.fetch_update(Release, Relaxed, |p| {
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

    /// Visits the private chain under the collector-chain lock, unlinking and retiring
    /// closed states into `this_ptr`. An epoch is supplied only for a global advance.
    /// Complete cleanup uses `None` when no other collectors remain.
    fn scan_private(&self, this_ptr: NonNull<Collector>, epoch: Option<Epoch>) {
        debug_assert!(
            matches!(
                Tag::into_tag(self.head.load(Relaxed)),
                Tag::First | Tag::Both
            ),
            "private chain scan requires the collector-chain lock"
        );
        let mut current = self.private_states.load(Acquire);
        let mut prev: *mut PrivateState = null_mut();
        while !current.is_null() {
            // SAFETY: only this chain-lock owner can remove and retire nodes.
            // Registration only prepends initialized states; readers hold active Guards.
            let state = unsafe { &*current };
            let next = state.next.load(Acquire);
            if state.closed.load(Acquire) {
                if prev.is_null() {
                    if let Err(actual) = self
                        .private_states
                        .compare_exchange(current, next, Release, Acquire)
                    {
                        // An insertion changed the head. Restart so no closed head is
                        // left reachable across this epoch update.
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
            prev = current;
            current = next;
        }
    }

    /// Called by a pinned collector after releasing the collector-chain lock.
    /// Atomic next links allow traversal without a registry lock or allocated snapshot.
    fn reclaim_private(&self) -> bool {
        let mut current = self.private_states.load(Acquire);
        let mut pending = false;
        while !current.is_null() {
            // SAFETY: scan keeps its collector active throughout traversal, callbacks,
            // and metadata inspection, including when another scan unlinks this node.
            let state = unsafe { &*current };
            state.drain(false);
            let queues = state.queues.lock().unwrap();
            pending |= queues.in_flight != 0
                || !queues.head.is_null()
                || state
                    .garbage_bags
                    .iter()
                    .any(|bucket| !bucket.load(Relaxed).is_null());
            current = state.next.load(Acquire);
        }
        pending
    }

    /// Gets the head of the [`Collector`] linked list.
    #[inline]
    fn head(&self) -> *mut Collector {
        Tag::unset_tag(self.head.load(Acquire)).cast_mut()
    }
}

impl PrivateState {
    /// Creates an unused arena state.
    pub(super) const fn new() -> Self {
        Self {
            garbage_bags: [const { AtomicPtr::new(null_mut()) }; 4],
            queues: Mutex::new(PrivateQueue {
                head: null_mut(),
                in_flight: 0,
                closing: false,
            }),
            arena_slot: u8::MAX,
            closed: AtomicBool::new(false),
            next: AtomicPtr::new(null_mut()),
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release_private(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Resets an exclusively owned state for arena reuse.
    pub(super) fn reset(&mut self, arena_slot: u8) {
        debug_assert!(
            self.garbage_bags
                .iter()
                .all(|bucket| bucket.load(Relaxed).is_null())
        );
        self.queues.clear_poison();
        let queues = self.queues.get_mut().unwrap();
        debug_assert!(queues.head.is_null());
        debug_assert_eq!(queues.in_flight, 0);
        queues.closing = false;
        self.closed.store(false, Relaxed);
        self.next.store(null_mut(), Relaxed);
        self.arena_slot = arena_slot;
    }

    /// Returns the arena block containing this state.
    pub(super) const fn slot(&self) -> u8 {
        self.arena_slot
    }

    pub(super) fn register() -> *mut Self {
        let ptr = arena::acquire_private();
        // Until registration succeeds, this state is exclusively owned and may be
        // returned directly to the arena if primitive initialization or insertion panics.
        let cleanup = Defer::new(ptr, arena::release_private);
        let state = unsafe { &*ptr };
        // On platforms such as macOS the mutex allocates native storage lazily.
        // Initialize before publication, not during close or callback completion.
        {
            let _queues = state.queues.lock().unwrap();
        }
        GLOBAL_ROOT.push_private(ptr);
        std::mem::forget(cleanup);
        ptr
    }

    /// Publish an intrusive chain without taking the ready/completion lock.
    /// The caller's live Guard prevents bucket reuse while a publisher is paused.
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

    fn advance(&self, epoch: Epoch) {
        // At newly reached epoch g, bucket (g + 1) % 4 contains retirement g - 3.
        // Lock BEFORE detaching: close must not miss a transfer in a scanner's local variable.
        let mut queues = self.queues.lock().unwrap();
        let bucket = (usize::from(u8::from(epoch)) + 1) % 4;
        queues.prepend(self.garbage_bags[bucket].swap(null_mut(), Acquire));
    }

    /// Claim only one object. All remaining objects stay discoverable.
    fn drain(&self, wait: bool) {
        loop {
            let link = {
                let mut queues = self.queues.lock().unwrap();
                // Closing owns draining; scanners only finish already claimed callbacks.
                if queues.closing && !wait {
                    return;
                }
                let link = queues.pop();
                if !link.is_null() {
                    queues.in_flight += 1;
                } else if !wait || queues.in_flight == 0 {
                    return;
                }
                link
            };
            if link.is_null() {
                // An empty queue does not imply completion: callbacks run outside the
                // mutex. Release it before yielding so they can decrement in_flight,
                // then acquire it again to observe completion before close returns.
                #[cfg(feature = "loom")]
                loom::thread::yield_now();
                #[cfg(not(feature = "loom"))]
                std::thread::yield_now();
                continue;
            }
            // Account for callback completion even if internal reclamation unwinds.
            let completion = Defer::new(self, |state| {
                state.queues.lock().unwrap().in_flight -= 1;
            });
            let len = Collector::dealloc(link);
            debug_assert_eq!(len, 1);
            drop(completion);
        }
    }

    /// Drains retirement and publishes completion for a scanner to retire this state.
    /// The caller must own the state and hold an active Guard until this returns.
    pub(super) fn close(&self) {
        {
            let mut queues = self.queues.lock().unwrap();
            queues.closing = true;
            // Safe borrowing excludes concurrent push during PrivateCollector::drop.
            // The same lock used by advance makes each bucket-to-ready transfer indivisible.
            for bucket in &self.garbage_bags {
                queues.prepend(bucket.swap(null_mut(), Acquire));
            }
        }
        self.drain(true);
        self.closed.store(true, Release);
    }
}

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
    fn alloc(&self) -> NonNull<Collector> {
        let _: &CollectorAnchor = self;
        Collector::alloc()
    }

    /// Attempts to clean up the entire [`Collector`] chain if all entries are invalid.
    ///
    /// Returns `false` if a new `Collector` was added to the chain or if a `Collector` in a valid
    /// state was found.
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
            let result = GLOBAL_ROOT.head.fetch_update(Release, Relaxed, |p| {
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

                if Self::cleanup_chain(*local_ptr) {
                    if Collector::clear::<true>(*local_ptr) {
                        // No thread collectors remain. Private states created even by
                        // cleanup callbacks need a global mark for the next collector.
                        if !GLOBAL_ROOT.private_states.load(Acquire).is_null() {
                            mark_scan_enforced();
                        }
                        let this_ptr = *local_ptr;
                        *local_ptr = null_mut();
                        arena::release(this_ptr);
                        return;
                    }
                    Collector::push(*local_ptr);
                }

                (**local_ptr).state.fetch_or(Collector::INVALID, Release);
                *local_ptr = null_mut();
                mark_scan_enforced();
            });
        }
    }
}

// SAFETY: the queue owns retired links and is accessed under PrivateState::queues.
// PrivateCollector's unsafe collection contract permits destruction on another thread.
unsafe impl Send for PrivateQueue {}

impl PrivateQueue {
    /// Prepend a detached chain while holding the ready/completion lock.
    fn prepend(&mut self, head: *mut Link) {
        if head.is_null() {
            return;
        }
        if self.head.is_null() {
            self.head = head;
            return;
        }
        unsafe {
            let mut tail = head;
            while !(*tail).next_ptr(Relaxed).is_null() {
                tail = (*tail).next_ptr(Relaxed);
            }
            (*tail).set_next_ptr(self.head, Relaxed);
            self.head = head;
        }
    }

    fn pop(&mut self) -> *mut Link {
        let link = self.head;
        if !link.is_null() {
            unsafe {
                self.head = (*link).next_ptr(Relaxed);
                (*link).set_next_ptr(null_mut(), Relaxed);
            }
        }
        link
    }
}

/// Marks the head of the chain to indicate that there is a potentially unreachable `Collector`.
fn mark_scan_enforced() {
    // `Tag::Second` indicates that there is a garbage `Collector`.
    #[allow(deprecated)]
    let _result = GLOBAL_ROOT.head.fetch_update(Release, Relaxed, |p| {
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
    head: AtomicPtr::new(null_mut()),
    private_states: AtomicPtr::new(null_mut()),
};

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    fn retired_count(this_ptr: NonNull<Collector>) -> usize {
        let mut count = 0;
        // The test exclusively owns this collector and all its retired states.
        for mut link in unsafe { (*this_ptr.as_ptr()).bag.pop_all() } {
            while !link.is_null() {
                count += 1;
                link = unsafe { (*link).next_ptr(Relaxed) };
            }
        }
        count
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "private chain scan requires the collector-chain lock")]
    fn private_chain_scan_requires_lock() {
        let root = CollectorRoot::default();
        let mut collector = Collector::new();
        root.scan_private(NonNull::from(&mut collector), None);
    }

    #[test]
    fn private_close_waits_for_in_flight_completion() {
        let state = PrivateState::new();
        // Model a scanner that claimed a callback and released the queue mutex.
        state.queues.lock().unwrap().in_flight = 1;
        state.drain(false);
        std::thread::scope(|scope| {
            // Complete on unwind too, so a failed assertion cannot strand the closer.
            let completion = Defer::new(&state, |state| {
                state.queues.lock().unwrap().in_flight -= 1;
            });
            let closer = scope.spawn(|| state.close());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !state.queues.lock().unwrap().closing {
                assert!(std::time::Instant::now() < deadline, "close did not start");
                std::thread::yield_now();
            }
            // close must neither hold the mutex while waiting nor publish closed
            // just because the ready queue is empty. Scanners must not wait either.
            state.drain(false);
            assert!(!state.closed.load(Acquire));
            assert_eq!(state.queues.lock().unwrap().in_flight, 1);
            drop(completion);
            closer.join().unwrap();
        });
        assert!(state.closed.load(Acquire));
        assert_eq!(state.queues.lock().unwrap().in_flight, 0);
    }

    #[test]
    fn private_close_leaves_retirement_to_scan() {
        let root = CollectorRoot::default();
        root.head.store(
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
        root.scan_private(this_ptr, None);
        assert!(root.private_states.load(Acquire).is_null());
        assert_eq!(retired_count(this_ptr), 1);
        root.scan_private(this_ptr, None);
        assert_eq!(retired_count(this_ptr), 0);
    }

    #[test]
    fn private_chain_unlinks_closed_nodes() {
        // An isolated, locked root makes ordering deterministic. The states and
        // collector are owned by this test; retired links are inspected, not freed.
        let root = CollectorRoot::default();
        root.head.store(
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
        // Remove head, interior, and tail, leaving the two live states linked.
        for index in [0, 2, 4] {
            states[index].closed.store(true, Release);
        }
        root.scan_private(this_ptr, Some(Epoch::from_u8(1)));
        assert_eq!(root.private_states.load(Acquire), pointers[3]);
        assert_eq!(states[3].next.load(Acquire), pointers[1]);
        assert!(states[1].next.load(Acquire).is_null());
        // Removed nodes keep their old next links for already pinned traversals.
        assert_eq!(states[4].next.load(Acquire), pointers[3]);
        assert_eq!(states[2].next.load(Acquire), pointers[1]);
        assert_eq!(retired_count(this_ptr), 3);

        states[3].closed.store(true, Release);
        root.scan_private(this_ptr, None);
        assert_eq!(root.private_states.load(Acquire), pointers[1]);
        states[1].closed.store(true, Release);
        root.scan_private(this_ptr, None);
        assert!(root.private_states.load(Acquire).is_null());
        assert_eq!(retired_count(this_ptr), 2);
        root.scan_private(this_ptr, None);
        assert_eq!(retired_count(this_ptr), 0);
    }

    #[test]
    fn private_chain_reset_and_republish() {
        let root = CollectorRoot::default();
        root.head.store(
            Tag::update_tag(null::<Collector>(), Tag::First).cast_mut(),
            Relaxed,
        );
        let mut collector = Collector::new();
        let this_ptr = NonNull::from(&mut collector);
        let mut state = PrivateState::new();
        state.queues.get_mut().unwrap().closing = true;
        root.push_private(ptr::from_ref(&state).cast_mut());
        state.closed.store(true, Release);
        root.scan_private(this_ptr, None);
        assert!(root.private_states.load(Acquire).is_null());
        assert_eq!(retired_count(this_ptr), 1);

        state.reset(0);
        assert!(!state.closed.load(Relaxed));
        assert!(!state.queues.get_mut().unwrap().closing);
        assert!(state.next.load(Relaxed).is_null());
        let pointer = ptr::from_ref(&state).cast_mut();
        root.push_private(pointer);
        root.scan_private(this_ptr, Some(Epoch::from_u8(1)));
        assert_eq!(root.private_states.load(Acquire), pointer);
        assert!(!root.reclaim_private());
        state.closed.store(true, Release);
        root.scan_private(this_ptr, None);
        assert!(root.private_states.load(Acquire).is_null());
    }
}
