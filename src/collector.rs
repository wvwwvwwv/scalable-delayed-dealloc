use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasherDefault, Hasher};
use std::mem::{ManuallyDrop, offset_of, take};
use std::panic::catch_unwind;
use std::ptr::{self, NonNull, null, null_mut, replace};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
#[cfg(not(feature = "loom"))]
use std::sync::atomic::fence;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize};

#[cfg(feature = "loom")]
use loom::sync::atomic::fence;
use saa::Lock;

use super::arena;
use super::link::Link;
use super::private_collector::SharedGarbageBag;
use super::{Epoch, Tag};

/// [`Collector`] is a garbage collector that reclaims retired memory chunks in the thread.
/// when they are globally unreachable.
#[repr(align(128))]
pub(super) struct Collector {
    /// Its state.
    state: AtomicU8,
    /// Its announcement of the epoch value for other threads.
    announcement: Epoch,
    /// Number of operations to trigger an attempt to update the global epoch.
    next_epoch_update: u8,
    /// Slot in the arena allocator.
    arena_slot: u8,
    /// Number of active readers.
    num_readers: u32,
    /// Garbage bag,
    bag: GarbageBag,
    /// Number of retired memory chunks in private garbage bags.
    private_bag_len: AtomicUsize,
    /// Private garbage bags.
    private_bags: HashMap<*const SharedGarbageBag, GarbageBag, BuildHasherDefault<PointerHasher>>,
    /// Private garbage bag lock.
    private_bag_lock: Lock,
    /// Either links to the next [`Collector`] if not obsolete, or links to the next garbage.
    link: Link,
}

/// The global epoch value and the head of the linked list of [`Collector`] instances.[]
#[derive(Default)]
pub(super) struct CollectorRoot {
    /// Global epoch.
    epoch: AtomicU8,
    /// Linked list head.
    head: AtomicPtr<Collector>,
}

/// [`Hasher`] for [`SharedGarbageBag`] pointers.
#[derive(Default)]
struct PointerHasher(u64);

/// [`Defer`] executes the closure when the scope exits.
struct Defer<T, F: FnOnce(T)> {
    drop_callback: ManuallyDrop<(T, F)>,
}

/// Garbage bag, temporarily storing memory chunks that are potentially accessible.
struct GarbageBag {
    /// Previous garbage queue.
    prev: *mut Link,
    /// Current garbage queue.
    current: *mut Link,
    /// Next garbage queue.
    next: *mut Link,
}

/// [`CollectorAnchor`] helps allocate and cleanup the thread-local [`Collector`].
struct CollectorAnchor;

impl Collector {
    /// The number of quiescent states before an epoch update is triggered.
    const CADENCE: u8 = 1_u8 << 7;

    /// Represents a quiescent state.
    const INACTIVE: u8 = Epoch::NUM_EPOCHS;

    /// Represents a terminated thread state.
    const INVALID: u8 = Epoch::NUM_EPOCHS << 1;

    /// Creates a new [`Collector`].
    #[inline]
    pub(super) const fn new() -> Collector {
        Collector {
            state: AtomicU8::new(Self::INACTIVE),
            announcement: Epoch::from_u8(0),
            next_epoch_update: Self::CADENCE,
            arena_slot: u8::MAX,
            num_readers: 0,
            bag: GarbageBag::new(),
            private_bag_len: AtomicUsize::new(0),
            private_bags: HashMap::with_hasher(BuildHasherDefault::new()),
            private_bag_lock: Lock::new(),
            link: Link::new_unique(|ptr: *mut Link| {
                arena::release(Link::cast::<Self>(ptr, offset_of!(Self, link)));
            }),
        }
    }

    /// Recycles the [`Collector`] for reuse.
    #[inline]
    pub(super) fn init(&mut self, arena_slot: u8) {
        debug_assert!(self.bag.is_empty());

        self.state.store(Self::INACTIVE, Relaxed);
        self.next_epoch_update = Self::CADENCE;
        self.arena_slot = arena_slot;
    }

    /// Returns the slot data.
    #[inline]
    pub(super) const fn slot(&self) -> u8 {
        self.arena_slot
    }

    /// Accelerates garbage collection.
    #[inline]
    pub(super) const fn accelerate(this_ptr: NonNull<Collector>) {
        unsafe {
            (*this_ptr.as_ptr()).next_epoch_update = 0;
        }
    }

    /// Returns the [`Collector`] attached to the current thread.
    #[inline]
    pub(super) fn current() -> NonNull<Collector> {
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

    /// Acknowledges a new [`Guard`](super::Guard) being instantiated.
    ///
    /// # Panics
    ///
    /// The method may panic if the number of readers has reached `u32::MAX`.
    #[inline]
    pub(super) fn new_guard(this_ptr: NonNull<Collector>) {
        unsafe {
            if (*this_ptr.as_ptr()).num_readers == 0 {
                debug_assert_eq!(
                    (*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE,
                    Self::INACTIVE
                );
                (*this_ptr.as_ptr()).num_readers = 1;

                // The epoch value can be any number between the last time a guard was created in
                // the thread and the most recent value of `GLOBAL_TOOR.epoch`.
                let new_epoch = Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed));

                // Every epoch update, pointer loading, memory retirement, and memory
                // reclamation event is always placed between a pair `SeqCst` memory barrier events
                // (one in this method, and the other one in `scan`) where those `SeqCst` memory
                // barriers are globally ordered by definition. This property ensures that a retired
                // memory region cannot be reclaimed until any threads holding a pointer to the
                // region turn inactive, because, the reclaimer needs to wait for at least two
                // `SeqCst` barrier events in `scan` to reclaim the memory region, and the fact that
                // the other threads were able to load a valid pointer means that the thread was in
                // between the same `SeqCst` barrier event pair or an older one; if the former, one
                // of the two `scan` events must have observed that the thread was active (this
                // cannot be achieved by `Release-Acquire` relationships), preventing the global
                // epoch from advancing more than once; if the latter, trivial.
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
                    // The rationale behind the code is, it compiles to `lock xchg` that practically
                    // acts as a full memory barrier which is generally faster than `mfence`.
                    (*this_ptr.as_ptr()).state.swap(new_epoch.into(), SeqCst);
                }

                if (*this_ptr.as_ptr()).announcement != new_epoch {
                    (*this_ptr.as_ptr()).announcement = new_epoch;
                    if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE {
                        Collector::rotate(this_ptr);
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

    /// Acknowledges an existing [`Guard`](super::Guard) being dropped.
    #[inline]
    pub(super) fn end_guard(this_ptr: NonNull<Collector>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);
            debug_assert_eq!(
                (*this_ptr.as_ptr()).state.load(Relaxed),
                u8::from((*this_ptr.as_ptr()).announcement)
            );

            if (*this_ptr.as_ptr()).num_readers == 1 {
                (*this_ptr.as_ptr()).num_readers = 0;
                if (*this_ptr.as_ptr()).next_epoch_update == 0 {
                    Collector::scan(this_ptr);
                    (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
                } else if (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE
                    || Tag::into_tag(GLOBAL_ROOT.head.load(Relaxed)) == Tag::Second
                {
                    (*this_ptr.as_ptr()).next_epoch_update -= 1;
                }

                // `Release` is needed to prevent any previous load operations in this thread from
                // passing through.
                (*this_ptr.as_ptr()).state.store(
                    u8::from((*this_ptr.as_ptr()).announcement) | Self::INACTIVE,
                    Release,
                );
            } else {
                (*this_ptr.as_ptr()).num_readers -= 1;
            }
        }
    }

    /// Returns the current epoch.
    #[inline]
    pub(super) fn current_epoch() -> Epoch {
        // It is called by an active `Guard` therefore it is after a `SeqCst` memory barrier. Each
        // epoch update is preceded by another `SeqCst` memory barrier, therefore those two events
        // are globally ordered. If the `SeqCst` event during the `Guard` creation happened before
        // the other `SeqCst` event, this will either load the last previous epoch value, or the
        // current value. If not, it is guaranteed that it reads the latest global epoch value.
        //
        // It is not possible to return the announced epoch here since the global epoch value is
        // rotated and the announced epoch may be outdated; this may lead to a situation where the
        // caller thinks that a new generation has been witnessed.
        Epoch::from_u8(GLOBAL_ROOT.epoch.load(Relaxed))
    }

    /// Returns `true` if the [`Collector`] has garbage.
    #[inline]
    pub(super) const fn has_garbage(this_ptr: NonNull<Collector>) -> bool {
        unsafe { (*this_ptr.as_ptr()).next_epoch_update != Self::CADENCE }
    }

    /// Sets the garbage flag to allow this thread to advance the global epoch.
    #[inline]
    pub(super) const fn set_has_garbage(this_ptr: NonNull<Collector>) {
        unsafe {
            let next_epoch_update = (*this_ptr.as_ptr()).next_epoch_update;
            if next_epoch_update == Self::CADENCE {
                (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
            }
        }
    }

    /// Collects retired memory chunks.
    #[inline]
    pub(super) fn collect(
        this_ptr: NonNull<Collector>,
        ptr: *mut Link,
        shared_garbage_bag: *const SharedGarbageBag,
    ) {
        unsafe {
            if shared_garbage_bag.is_null() {
                (*this_ptr.as_ptr()).bag.push(ptr);
            } else {
                (*this_ptr.as_ptr()).private_bag_lock.lock_sync();
                let _lock_guard = Defer::new((), |()| {
                    (*this_ptr.as_ptr()).private_bag_lock.release_lock();
                });
                let mut garbage_bag =
                    match (*this_ptr.as_ptr()).private_bags.entry(shared_garbage_bag) {
                        Entry::Vacant(vacant_entry) => vacant_entry.insert_entry(GarbageBag::new()),
                        Entry::Occupied(occupied_entry) => occupied_entry,
                    };
                garbage_bag.get_mut().push(ptr);
                let (head, tail, link_len) = (*shared_garbage_bag).export();
                if !head.is_null() {
                    (*tail).set_next_ptr(garbage_bag.get().current, Relaxed);
                    garbage_bag.get_mut().current = head;
                }
                (*this_ptr.as_ptr())
                    .private_bag_len
                    .fetch_add(link_len + 1, Relaxed);
            }
            Self::set_has_garbage(this_ptr);
        }
    }

    /// Purges retired memory chunks in the specified private garbage collector.
    #[inline]
    pub(super) fn purge(this_ptr: NonNull<Collector>, shared_garbage_bag: *const SharedGarbageBag) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INACTIVE, 0);

            let mut current_ptr = Tag::unset_tag(GLOBAL_ROOT.head.load(Acquire)).cast_mut();
            while !current_ptr.is_null() {
                let next_ptr = Link::cast::<Self>((*current_ptr).link.next_ptr(Acquire), 0);
                (*current_ptr).private_bag_lock.lock_sync();
                let lock_guard = Defer::new(current_ptr, |current_ptr| {
                    (*current_ptr).private_bag_lock.release_lock();
                });
                if let Some(mut garbage_bag) =
                    (*current_ptr).private_bags.remove(&shared_garbage_bag)
                {
                    (*current_ptr).private_bags.shrink_to_fit();
                    drop(lock_guard);

                    let mut link_len = 0;
                    for link in garbage_bag.pop_all() {
                        link_len += Self::dealloc(link);
                    }
                    (*current_ptr).private_bag_len.fetch_sub(link_len, Relaxed);
                }
                current_ptr = next_ptr;
            }
        }
    }

    /// Suspends itself.
    #[inline]
    pub(super) fn suspend() -> bool {
        LOCAL_COLLECTOR.with(|local_collector| {
            let local_ptr = local_collector.get();
            let this_ptr = unsafe { *local_ptr };
            if this_ptr.is_null() {
                return true;
            }
            let collector = unsafe { &*this_ptr };
            if collector.num_readers != 0 {
                return false;
            }
            if !collector.bag.is_empty() || collector.private_bag_len.load(Relaxed) != 0 {
                // In case the thread state is marked `Invalid`, a `Release` guard is required since
                // any remaining garbage may be reclaimed by other threads.
                collector.state.fetch_or(Collector::INVALID, Release);
                unsafe {
                    *local_ptr = null_mut();
                }
                mark_scan_enforced();
            }
            true
        })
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
                    let dealloc_fn = (*link).dealloc_fn();
                    dealloc_fn(link);
                });
                // Silently ignore the any errors.
                link = next_ptr;
            }
        }
        link_len
    }

    /// Clears all the retired memory chunks for dropping or recycling the [`Collector`].
    #[inline]
    pub(super) fn clear<const TRY_COMPLETE_CLEANUP: bool>(this_ptr: *mut Collector) -> bool {
        if TRY_COMPLETE_CLEANUP && !Tag::unset_tag(GLOBAL_ROOT.head.load(Acquire)).is_null() {
            // Complete cleanup failed due to a newly spawned thread.
            return false;
        }

        unsafe {
            while !(*this_ptr).bag.is_empty() || (*this_ptr).private_bag_len.load(Relaxed) != 0 {
                let garbage_queues = (*this_ptr).bag.pop_all();
                for link in garbage_queues {
                    Self::dealloc(link);
                }

                (*this_ptr).private_bag_lock.lock_sync();
                let lock_guard = Defer::new(this_ptr, |this_ptr| {
                    (*this_ptr).private_bag_lock.release_lock();
                });
                let mut private_bags = take(&mut (*this_ptr).private_bags);
                drop(lock_guard);

                for garbage_bag in private_bags.values_mut() {
                    for link in garbage_bag.pop_all() {
                        let link_len = Self::dealloc(link);
                        (*this_ptr).private_bag_len.fetch_sub(link_len, Relaxed);
                    }
                }

                std::sync::atomic::compiler_fence(Acquire);

                if TRY_COMPLETE_CLEANUP && !Tag::unset_tag(GLOBAL_ROOT.head.load(Acquire)).is_null()
                {
                    // A thread was spawned and the thread may hold a reference to a memory
                    // chunk in this `Collector`.
                    return false;
                }
            }

            let lock_guard = Defer::new(this_ptr, |this_ptr| {
                (*this_ptr).private_bag_lock.release_lock();
            });
            (*this_ptr).private_bags.clear();
            (*this_ptr).private_bags.shrink_to_fit();
            drop(lock_guard);
        }

        true
    }

    /// Allocates a new [`Collector`].
    fn alloc() -> NonNull<Collector> {
        let ptr = arena::acquire();
        let mut current = GLOBAL_ROOT.head.load(Relaxed);
        loop {
            unsafe {
                (*ptr)
                    .link
                    .set_next_ptr(Tag::unset_tag(current).cast_mut().cast::<Link>(), Relaxed);
            }

            // It keeps the tag intact.
            let tag = Tag::into_tag(current);
            let new = Tag::update_tag(ptr, tag).cast_mut();
            if let Err(actual) = GLOBAL_ROOT
                .head
                .compare_exchange(current, new, Release, Relaxed)
            {
                current = actual;
            } else {
                break;
            }
        }
        unsafe { NonNull::new_unchecked(ptr) }
    }

    /// Rotates garbage bags.
    fn rotate(this_ptr: NonNull<Collector>) {
        unsafe {
            let (mut link, empty) = (*this_ptr.as_ptr()).bag.rotate();
            Self::dealloc(link);

            if (*this_ptr.as_ptr()).private_bag_len.load(Relaxed) != 0 {
                (*this_ptr.as_ptr()).private_bag_lock.lock_sync();
                let lock_guard = Defer::new((), |()| {
                    (*this_ptr.as_ptr()).private_bag_lock.release_lock();
                });

                link = null_mut();
                for garbage_bag in (*this_ptr.as_ptr()).private_bags.values_mut() {
                    let head = garbage_bag.rotate().0;
                    if link.is_null() {
                        link = head;
                        continue;
                    }
                    if !head.is_null() {
                        let mut tail = head;
                        loop {
                            let next = (*tail).next_ptr(Relaxed);
                            if next.is_null() {
                                break;
                            }
                            tail = next;
                        }
                        (*tail).set_next_ptr(link, Relaxed);
                        link = head;
                    }
                }
                drop(lock_guard);

                let link_len = Self::dealloc(link);
                (*this_ptr.as_ptr())
                    .private_bag_len
                    .fetch_sub(link_len, Relaxed);
            }

            if empty && (*this_ptr.as_ptr()).private_bag_len.load(Relaxed) == 0 {
                (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE;
            } else {
                (*this_ptr.as_ptr()).next_epoch_update = Self::CADENCE - 1;
            }
        }
    }

    /// Scans the [`Collector`] linked list to update the global epoch.
    fn scan(this_ptr: NonNull<Collector>) {
        unsafe {
            debug_assert_eq!((*this_ptr.as_ptr()).state.load(Relaxed) & Self::INVALID, 0);

            if u8::from((*this_ptr.as_ptr()).announcement) != GLOBAL_ROOT.epoch.load(Relaxed) {
                // No need for further processing if the announcement is not up-to-date.
                return;
            }

            // Only one thread that acquires the chain lock is allowed to scan the thread-local
            // collectors.
            let lock_result = Self::lock_chain();
            let Ok(mut current_ptr) = lock_result else {
                return;
            };
            let _guard = Defer::new((), |()| Self::unlock_chain());

            let known_epoch = (*this_ptr.as_ptr()).state.load(Relaxed);
            let mut prev_ptr: *mut Collector = null_mut();
            while !current_ptr.is_null() {
                if this_ptr.as_ptr() == current_ptr {
                    prev_ptr = current_ptr;
                    current_ptr =
                        Link::cast::<Self>((*this_ptr.as_ptr()).link.next_ptr(Acquire), 0);
                    continue;
                }

                // `Acquire` is needed in case the other thread is inactive so that this thread
                // needs to reclaim memory for the thread.
                let collector_state = (*current_ptr).state.load(Acquire);
                let next_ptr = Link::cast::<Self>((*current_ptr).link.next_ptr(Acquire), 0);
                if (collector_state & Self::INVALID) != 0
                    && ((*current_ptr).private_bag_len.load(Relaxed) == 0
                        || Collector::try_rotate(current_ptr, known_epoch))
                {
                    // The collector is obsolete.
                    let result = if prev_ptr.is_null() {
                        GLOBAL_ROOT
                            .head
                            .fetch_update(
                                Release,
                                Acquire,
                                #[inline]
                                |p| {
                                    let tag = Tag::into_tag(p);
                                    debug_assert!(tag == Tag::First || tag == Tag::Both);
                                    if ptr::eq(Tag::unset_tag(p), current_ptr) {
                                        Some(Tag::update_tag(next_ptr, tag).cast_mut())
                                    } else {
                                        None
                                    }
                                },
                            )
                            .is_ok()
                    } else {
                        (*prev_ptr)
                            .link
                            .set_next_ptr(next_ptr.cast::<Link>(), Release);
                        true
                    };
                    if result {
                        Self::collect(
                            this_ptr,
                            current_ptr
                                .cast::<Link>()
                                .map_addr(|addr| addr + offset_of!(Self, link)),
                            null(),
                        );
                        current_ptr = next_ptr;
                        continue;
                    }
                } else if (collector_state & Self::INACTIVE) == 0 && collector_state != known_epoch
                {
                    // Not ready for an epoch update.
                    return;
                }
                prev_ptr = current_ptr;
                current_ptr = next_ptr;
            }

            // A memory region can be retired after a `SeqCst` barrier in a `Guard`, and the memory
            // region can only be deallocated after the thread has observed three times of epoch
            // updates. This `SeqCst` fence ensures that the epoch update is strictly sequenced
            // after/before a `Guard`, enabling the event of the retirement of the memory region is
            // also globally ordered with epoch updates.
            fence(SeqCst);
            GLOBAL_ROOT
                .epoch
                .store(Epoch::from_u8(known_epoch).next().into(), Relaxed);
        }
    }

    /// Locks the chain.
    fn lock_chain() -> Result<*mut Collector, *mut Collector> {
        GLOBAL_ROOT
            .head
            .fetch_update(
                Acquire,
                Acquire,
                #[inline]
                |p| {
                    let tag = Tag::into_tag(p);
                    if tag == Tag::First || tag == Tag::Both {
                        None
                    } else {
                        Some(Tag::update_tag(p, Tag::First).cast_mut())
                    }
                },
            )
            .map(|p| Tag::unset_tag(p).cast_mut())
    }

    /// Unlocks the chain.
    fn unlock_chain() {
        loop {
            let result = GLOBAL_ROOT.head.fetch_update(
                Release,
                Relaxed,
                #[inline]
                |p| {
                    let tag = Tag::into_tag(p);
                    debug_assert!(tag == Tag::First || tag == Tag::Both);
                    let new_tag = if tag == Tag::First {
                        Tag::None
                    } else {
                        // Retain the mark.
                        Tag::Second
                    };
                    Some(Tag::update_tag(p, new_tag).cast_mut())
                },
            );
            if result.is_ok() {
                break;
            }
        }
    }

    /// Tries to rotate garbage bags.
    #[inline]
    fn try_rotate(current_ptr: *mut Collector, epoch: u8) -> bool {
        unsafe {
            if u8::from((*current_ptr).announcement) == epoch {
                return false;
            }
            Epoch::try_from(epoch)
                .ok()
                .and_then(|epoch| {
                    (*current_ptr).announcement = epoch;
                    NonNull::new(current_ptr)
                })
                .is_some_and(|collector_ptr| {
                    Collector::rotate(collector_ptr);
                    (*collector_ptr.as_ptr()).private_bag_len.load(Relaxed) == 0
                })
        }
    }
}

impl Hasher for PointerHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write_usize(&mut self, addr: usize) {
        self.0 = (addr / align_of::<SharedGarbageBag>()) as u64;
    }

    #[inline]
    fn write(&mut self, _bytes: &[u8]) {
        unimplemented!();
    }
}

impl<T, F: FnOnce(T)> Defer<T, F> {
    /// Creates a new [`Defer`] with the specified variables captured.
    #[inline]
    pub(crate) const fn new(captured: T, drop_callback: F) -> Self {
        Self {
            drop_callback: ManuallyDrop::new((captured, drop_callback)),
        }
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

    /// Returns `true` if the [`GarbageBag`] is empty.
    #[inline]
    const fn is_empty(&self) -> bool {
        self.prev.is_null() && self.current.is_null() && self.next.is_null()
    }

    /// Pushes a pointer to the current queue.
    #[inline]
    fn push(&mut self, ptr: *mut Link) {
        unsafe {
            (*ptr).set_next_ptr(self.current, Relaxed);
            self.current = ptr;
        }
    }

    /// Pops all the retired memory chunks from its queues.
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

    /// Rotates garbage queues.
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
    fn alloc(&self) -> NonNull<Collector> {
        let _: &CollectorAnchor = self;
        Collector::alloc()
    }

    /// Tries to clean up the entire [`Collector`] chain if all are invalid.
    fn try_cleanup(temp_collector: *mut Collector) -> bool {
        let lock_result = Collector::lock_chain();
        let Ok(collector_head) = lock_result else {
            return false;
        };
        let _guard = Defer::new((), |()| Collector::unlock_chain());
        if collector_head != temp_collector {
            return false;
        }

        unsafe {
            let mut current_ptr =
                Link::cast::<Collector>((*collector_head).link.next_ptr(Acquire), 0);
            while !current_ptr.is_null() {
                if ((*current_ptr).state.load(Acquire) & Collector::INVALID) == 0
                    || (*current_ptr).private_bag_len.load(Relaxed) != 0
                {
                    return false;
                }
                current_ptr = Link::cast::<Collector>((*current_ptr).link.next_ptr(Acquire), 0);
            }

            // Reaching here means that there is no `Ptr` that possibly sees any retired memory
            // chunks in those `Collector` instances in the chain.
            let result = GLOBAL_ROOT.head.fetch_update(
                Release,
                Relaxed,
                #[inline]
                |p| {
                    if Tag::unset_tag(p) == collector_head {
                        let tag = Tag::into_tag(p);
                        debug_assert!(tag == Tag::First || tag == Tag::Both);
                        Some(Tag::update_tag(null::<Collector>(), tag).cast_mut())
                    } else {
                        None
                    }
                },
            );

            if result.is_ok() {
                let mut current_ptr =
                    Link::cast::<Collector>((*collector_head).link.next_ptr(Acquire), 0);
                while !current_ptr.is_null() {
                    let next_ptr =
                        Link::cast::<Collector>((*current_ptr).link.next_ptr(Acquire), 0);
                    arena::release(current_ptr);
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
    #[inline]
    fn drop(&mut self) {
        unsafe {
            // `LOCAL_COLLECTOR` is the last thread-local variable to be dropped.
            LOCAL_COLLECTOR.with(|local_collector| {
                let local_ptr = local_collector.get();
                let this_ptr = *local_ptr;
                if !this_ptr.is_null() {
                    (*this_ptr).state.fetch_or(Collector::INVALID, Release);
                }

                let Ok(temp_collector) = catch_unwind(Collector::alloc) else {
                    mark_scan_enforced();
                    return;
                };
                *local_ptr = temp_collector.as_ptr();
                if Self::try_cleanup(temp_collector.as_ptr())
                    && Collector::clear::<true>(temp_collector.as_ptr())
                {
                    *local_ptr = null_mut();
                    arena::release(temp_collector.as_ptr());
                } else {
                    (*temp_collector.as_ptr())
                        .state
                        .fetch_or(Collector::INVALID, Release);
                    *local_ptr = null_mut();
                    mark_scan_enforced();
                }
            });
        }
    }
}

/// Marks the head of a chain to indicate that there is a potentially unreachable `Collector` in the
/// chain.
fn mark_scan_enforced() {
    // `Tag::Second` indicates that there is a garbage `Collector`.
    let _result = GLOBAL_ROOT.head.fetch_update(
        Release,
        Relaxed,
        #[inline]
        |p| {
            let new_tag = match Tag::into_tag(p) {
                Tag::None => Tag::Second,
                Tag::First => Tag::Both,
                Tag::Second | Tag::Both => return None,
            };
            Some(Tag::update_tag(p, new_tag).cast_mut())
        },
    );
}

thread_local! {
    static LOCAL_COLLECTOR: UnsafeCell<*mut Collector> = const { UnsafeCell::new(null_mut()) };
    static COLLECTOR_ANCHOR: CollectorAnchor = const { CollectorAnchor };
}

/// The global and default [`CollectorRoot`].
static GLOBAL_ROOT: CollectorRoot = CollectorRoot {
    epoch: AtomicU8::new(0),
    head: AtomicPtr::new(null_mut()),
};
