use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::mem::{ManuallyDrop, offset_of};
use std::panic::catch_unwind;
use std::ptr::{self, NonNull, null, null_mut, replace};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::fence;
use std::sync::atomic::{AtomicPtr, AtomicU8};
use std::sync::{Condvar, Mutex, MutexGuard};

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

/// Global epoch, thread-local collector chain, and shared private retirement registry.
#[derive(Default)]
pub(super) struct CollectorRoot {
    /// Global epoch.
    epoch: AtomicU8,
    /// Linked list head.
    head: AtomicPtr<Collector>,
    /// Arena-backed states remain discoverable until synchronous close completes.
    /// Lock order is registry -> state queues; neither lock survives a callback.
    private_states: Mutex<BTreeMap<usize, PrivateStatePtr>>,
}

/// Non-owning registry pointer; removal retires the state through epoch reclamation.
#[derive(Clone, Copy)]
struct PrivateStatePtr(*mut PrivateState);

// SAFETY: PrivateState is synchronized internally. Registry snapshots are accessed
// only by a pinned collector, and close retires states instead of freeing them.
unsafe impl Send for PrivateStatePtr {}

/// [`Defer`] executes a closure when the scope exits.
struct Defer<T, F: FnOnce(T)> {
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

/// Private retirement ownership is independent of the thread accepting an object.
#[repr(align(128))]
pub(super) struct PrivateState {
    aging: [AtomicPtr<Link>; 4],
    queues: Mutex<PrivateQueues>,
    completed: Condvar,
    /// Slot in the private-state arena, or `u8::MAX` for a heap allocation.
    arena_slot: u8,
    /// Retires the state itself after removal from the registry.
    link: Link,
}

#[derive(Debug, Default)]
struct PrivateQueues {
    ready: PrivateQueue,
    in_flight: usize,
    closing: bool,
}

#[derive(Debug, Default)]
struct PrivateQueue {
    head: *mut Link,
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

impl PrivateState {
    /// Creates an unused arena state.
    pub(super) const fn new() -> Self {
        Self {
            aging: [const { AtomicPtr::new(null_mut()) }; 4],
            queues: Mutex::new(PrivateQueues {
                ready: PrivateQueue { head: null_mut() },
                in_flight: 0,
                closing: false,
            }),
            completed: Condvar::new(),
            arena_slot: u8::MAX,
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release_private(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Resets an exclusively owned state for arena reuse.
    pub(super) fn reset(&mut self, arena_slot: u8) {
        debug_assert!(
            self.aging
                .iter()
                .all(|bucket| bucket.load(Relaxed).is_null())
        );
        self.queues.clear_poison();
        let queues = self.queues.get_mut().unwrap();
        debug_assert!(queues.ready.head.is_null());
        debug_assert_eq!(queues.in_flight, 0);
        queues.closing = false;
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
        // On platforms such as macOS these primitives allocate native storage lazily.
        // Initialize before publication, not during close or callback completion.
        {
            let _queues = state.queues.lock().unwrap();
            state.completed.notify_all();
        }
        GLOBAL_ROOT
            .private_states()
            .insert(ptr.addr(), PrivateStatePtr(ptr));
        std::mem::forget(cleanup);
        ptr
    }

    /// Publish an intrusive chain without taking the ready/completion or registry lock.
    /// The caller's live Guard prevents bucket reuse while a publisher is paused.
    pub(super) fn push(&self, head: *mut Link, tail: *mut Link, epoch: Epoch) {
        let bucket = &self.aging[usize::from(u8::from(epoch)) % 4];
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
        queues
            .ready
            .prepend(self.aging[bucket].swap(null_mut(), Acquire));
    }

    /// Claim only one object. All remaining objects stay discoverable.
    fn drain(&self, wait: bool) {
        loop {
            let link = {
                let mut queues = self.queues.lock().unwrap();
                loop {
                    // Closing owns draining; scanners only finish already claimed callbacks.
                    if queues.closing && !wait {
                        return;
                    }
                    let link = queues.ready.pop();
                    if !link.is_null() {
                        queues.in_flight += 1;
                        break link;
                    }
                    if !wait || queues.in_flight == 0 {
                        return;
                    }
                    queues = self.completed.wait(queues).unwrap();
                }
            };
            let completion = PrivateCompletion(self);
            let len = Collector::dealloc(link);
            debug_assert_eq!(len, 1);
            drop(completion);
        }
    }

    /// Drains retirement and schedules this state for epoch-safe arena release.
    /// The caller must own the state and hold an active Guard until this returns.
    pub(super) fn close(&self, this_ptr: NonNull<Collector>) {
        {
            let mut queues = self.queues.lock().unwrap();
            queues.closing = true;
            // Safe borrowing excludes concurrent push during PrivateCollector::drop.
            // The same lock used by advance makes each bucket-to-ready transfer indivisible.
            for bucket in &self.aging {
                queues.ready.prepend(bucket.swap(null_mut(), Acquire));
            }
        }
        self.drain(true);
        let ptr = ptr::from_ref(self).cast_mut();
        GLOBAL_ROOT.private_states().remove(&ptr.addr());
        // Snapshot readers may still hold this pointer. Return the arena slot only
        // after they have left their guards, using the ordinary garbage bag.
        Collector::collect(
            this_ptr,
            ptr.cast::<Link>()
                .map_addr(|addr| addr + offset_of!(Self, link)),
        );
    }
}

/// Accounts for callback completion even if internal reclamation unwinds.
struct PrivateCompletion<'a>(&'a PrivateState);

impl Drop for PrivateCompletion<'_> {
    fn drop(&mut self) {
        let mut queues = self.0.queues.lock().unwrap();
        queues.in_flight -= 1;
        self.0.completed.notify_all();
    }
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
            GLOBAL_ROOT.advance_private(next_epoch);
            GLOBAL_ROOT.epoch.store(next_epoch.into(), Relaxed);
            drop(unlock_guard);
            // Local garbage still needs subsequent epoch observations and bag rotations.
            // This also covers collector links retired while scanning the chain.
            if !(*this_ptr.as_ptr()).bag.is_empty() {
                next_epoch_update = next_epoch_update.min(Self::CADENCE - 1);
            }
            // Publish the retry state before callbacks. A callback can schedule work in
            // a new private state absent from reclaim_private's snapshot, or accelerate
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
    /// Allocation failure can unwind during `BTreeMap` insertion or snapshot creation.
    /// The map remains valid, so poisoning must not disable all future reclamation.
    fn private_states(&self) -> MutexGuard<'_, BTreeMap<usize, PrivateStatePtr>> {
        self.private_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Called once per successful global advance, while the epoch-chain lock is held.
    /// Visiting every state handles each eligible bucket before its next reuse.
    fn advance_private(&self, epoch: Epoch) {
        for state in self.private_states().values() {
            // SAFETY: registration publishes initialized arena states; removal
            // requires this same lock and release is delayed through an epoch bag.
            unsafe { (*state.0).advance(epoch) };
        }
    }

    /// Called by a pinned collector after releasing the epoch-chain lock.
    /// Snapshot pointers remain valid even if close removes and retires a state.
    fn reclaim_private(&self) -> bool {
        let states: Vec<_> = self.private_states().values().copied().collect();
        let mut pending = false;
        for state in states {
            // SAFETY: scan keeps its collector active throughout callbacks and
            // metadata inspection; no retired state can be released in that interval.
            let state = unsafe { &*state.0 };
            state.drain(false);
            let queues = state.queues.lock().unwrap();
            pending |= queues.in_flight != 0
                || !queues.ready.head.is_null()
                || state
                    .aging
                    .iter()
                    .any(|bucket| !bucket.load(Relaxed).is_null());
        }
        pending
    }

    /// Gets the head of the [`Collector`] linked list.
    #[inline]
    fn head(&self) -> *mut Collector {
        Tag::unset_tag(self.head.load(Acquire)).cast_mut()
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
        let _guard = Defer::new((), |()| Collector::unlock_chain());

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
                        if !GLOBAL_ROOT.private_states().is_empty() {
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
    private_states: Mutex::new(BTreeMap::new()),
};
