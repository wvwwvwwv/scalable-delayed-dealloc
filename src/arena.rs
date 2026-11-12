//! Arena allocators for [`Collector`] and [`PrivateState`].

use std::alloc::{Layout, alloc, dealloc};
use std::ptr::{addr_of_mut, null_mut};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicPtr, AtomicUsize};

use super::collector::{Collector, PrivateState};

/// Acquires or allocates a [`Collector`].
///
/// If the global arena is full, this function allocates a new [`Collector`] on the heap.
pub(super) fn acquire() -> *mut Collector {
    // Try to acquire a slot in the global arena.
    for (arena_slot, bitmap) in GLOBAL_COLLECTOR_ARENA.0.iter().enumerate() {
        let acquired_slot = bitmap.acquire_slot();
        if acquired_slot != u8::MAX {
            let collector_arena = &GLOBAL_COLLECTOR_ARENA.1[arena_slot];
            let mut ptr = collector_arena.load(Acquire);
            unsafe {
                if ptr.is_null() {
                    // Try to allocate a new `CollectorArena`.
                    let layout = Layout::new::<CollectorArena>();
                    #[allow(clippy::cast_ptr_alignment)]
                    let new_ptr = alloc(layout).cast::<CollectorArena>();
                    assert!(!new_ptr.is_null(), "memory allocation failed");
                    // Initialize in place: a page-aligned array temporary can overflow
                    // Loom's small coroutine stack in debug builds.
                    let slots = addr_of_mut!((*new_ptr).0).cast::<Collector>();
                    for index in 0..usize::BITS as usize {
                        slots.add(index).write(Collector::new());
                    }
                    match collector_arena.compare_exchange(null_mut(), new_ptr, AcqRel, Acquire) {
                        Ok(_) => ptr = new_ptr,
                        Err(actual_ptr) => {
                            ptr = actual_ptr;
                            new_ptr.drop_in_place();
                            dealloc(new_ptr.cast::<u8>(), Layout::new::<CollectorArena>());
                        }
                    }
                }
                let collector = &mut (*ptr).0[acquired_slot as usize];
                collector.reset(u8::try_from(arena_slot).unwrap_or(u8::MAX));
                return collector;
            }
        }
    }

    // Fallback to the heap.
    unsafe {
        let layout = Layout::new::<Collector>();
        #[allow(clippy::cast_ptr_alignment)]
        let ptr = alloc(layout).cast::<Collector>();
        assert!(!ptr.is_null(), "memory allocation failed");
        ptr.write(Collector::new());
        ptr
    }
}

/// Releases a [`Collector`].
pub(super) fn release(ptr: *mut Collector) {
    Collector::clear::<false>(ptr);
    let slot = unsafe { (*ptr).slot() };
    if slot == u8::MAX {
        unsafe {
            ptr.drop_in_place();
            dealloc(ptr.cast::<u8>(), Layout::new::<Collector>());
        }
    } else {
        let arena_slot = &GLOBAL_COLLECTOR_ARENA.0[slot as usize];
        let collector_arena_addr = GLOBAL_COLLECTOR_ARENA.1[slot as usize].load(Relaxed).addr();
        let collector_slot = (ptr.addr() - collector_arena_addr) / size_of::<Collector>();
        if arena_slot.release_slot(collector_slot) {
            let ptr = GLOBAL_COLLECTOR_ARENA.1[slot as usize].swap(null_mut(), Release);
            arena_slot.reset();
            unsafe {
                ptr.drop_in_place();
                dealloc(ptr.cast::<u8>(), Layout::new::<CollectorArena>());
            }
        }
    }
}

/// Acquires an exclusively owned [`PrivateState`], falling back to the heap.
pub(super) fn acquire_private() -> *mut PrivateState {
    for (arena_slot, bitmap) in GLOBAL_PRIVATE_ARENA.0.iter().enumerate() {
        let acquired_slot = bitmap.acquire_slot();
        if acquired_slot == u8::MAX {
            continue;
        }
        // Return the reserved bitmap bit if allocation unwinds before acquisition
        // completes. No registered state ever observes this reservation.
        let reservation = PrivateReservation {
            arena_slot,
            state_slot: usize::from(acquired_slot),
        };
        let block = &GLOBAL_PRIVATE_ARENA.1[arena_slot];
        let mut ptr = block.load(Acquire);
        unsafe {
            if ptr.is_null() {
                let layout = Layout::new::<PrivateArena>();
                #[allow(clippy::cast_ptr_alignment)]
                let new_ptr = alloc(layout).cast::<PrivateArena>();
                assert!(!new_ptr.is_null(), "memory allocation failed");
                // Avoid materializing the entire arena on a Loom coroutine's stack.
                let slots = addr_of_mut!((*new_ptr).0).cast::<PrivateState>();
                for index in 0..usize::BITS as usize {
                    slots.add(index).write(PrivateState::new());
                }
                match block.compare_exchange(null_mut(), new_ptr, AcqRel, Acquire) {
                    Ok(_) => ptr = new_ptr,
                    Err(actual) => {
                        ptr = actual;
                        new_ptr.drop_in_place();
                        dealloc(new_ptr.cast::<u8>(), layout);
                    }
                }
            }
            let state = &mut (*ptr).0[usize::from(acquired_slot)];
            state.reset(u8::try_from(arena_slot).unwrap_or(u8::MAX));
            std::mem::forget(reservation);
            return state;
        }
    }

    unsafe {
        let layout = Layout::new::<PrivateState>();
        #[allow(clippy::cast_ptr_alignment)]
        let ptr = alloc(layout).cast::<PrivateState>();
        assert!(!ptr.is_null(), "memory allocation failed");
        ptr.write(PrivateState::new());
        ptr
    }
}

/// Releases an exclusively owned, empty [`PrivateState`].
/// Registered states must first be closed and pass through epoch reclamation.
pub(super) fn release_private(ptr: *mut PrivateState) {
    let slot = unsafe { (*ptr).slot() };
    if slot == u8::MAX {
        unsafe {
            ptr.drop_in_place();
            dealloc(ptr.cast::<u8>(), Layout::new::<PrivateState>());
        }
    } else {
        let arena_slot = usize::from(slot);
        let arena_addr = GLOBAL_PRIVATE_ARENA.1[arena_slot].load(Relaxed).addr();
        let state_slot = (ptr.addr() - arena_addr) / size_of::<PrivateState>();
        release_private_slot(arena_slot, state_slot);
    }
}

/// Releases a bitmap reservation and frees an arena block when its last slot leaves.
fn release_private_slot(arena_slot: usize, state_slot: usize) {
    let bitmap = &GLOBAL_PRIVATE_ARENA.0[arena_slot];
    if bitmap.release_slot(state_slot) {
        let ptr = GLOBAL_PRIVATE_ARENA.1[arena_slot].swap(null_mut(), Release);
        if !ptr.is_null() {
            unsafe {
                ptr.drop_in_place();
                dealloc(ptr.cast::<u8>(), Layout::new::<PrivateArena>());
            }
        }
        bitmap.reset();
    }
}

/// An unpublished private-state slot, returned on allocation unwind.
struct PrivateReservation {
    arena_slot: usize,
    state_slot: usize,
}

impl Drop for PrivateReservation {
    fn drop(&mut self) {
        release_private_slot(self.arena_slot, self.state_slot);
    }
}

/// A fixed-size array of [`PrivateState`] instances.
#[repr(align(4096))]
struct PrivateArena([PrivateState; usize::BITS as usize]);

/// A fixed-size array of [`Collector`] instances.
#[repr(align(4096))]
struct CollectorArena([Collector; usize::BITS as usize]);

/// Bitmap representing slot occupancy.
struct Bitmap(AtomicUsize);

impl Bitmap {
    /// Acquires a slot.
    ///
    /// Returns `u8::MAX` if there are no free slots.
    #[inline]
    fn acquire_slot(&self) -> u8 {
        let mut free_slot = 0;
        #[allow(deprecated)]
        if self
            .0
            .fetch_update(
                AcqRel,
                Acquire,
                #[inline]
                |bitmap| {
                    free_slot = bitmap.trailing_ones();
                    if free_slot == usize::BITS {
                        None
                    } else {
                        Some(bitmap | (1_usize << free_slot))
                    }
                },
            )
            .is_ok()
        {
            return u8::try_from(free_slot).unwrap_or(u8::MAX);
        }
        u8::MAX
    }

    /// Releases the slot.
    ///
    /// Returns `true` if the bitmap has become empty; the bitmap is marked fully occupied instead
    /// to prevent other threads from acquiring slots until [`Self::reset`] is called.
    #[inline]
    fn release_slot(&self, slot: usize) -> bool {
        debug_assert!(slot < usize::BITS as usize);
        let mut is_empty = false;
        #[allow(deprecated)]
        let _result: bool = self
            .0
            .fetch_update(
                AcqRel,
                Acquire,
                #[inline]
                |mut bitmap| {
                    bitmap &= !(1usize << slot);
                    is_empty = bitmap == 0;
                    if is_empty {
                        Some(usize::MAX)
                    } else {
                        Some(bitmap)
                    }
                },
            )
            .is_ok();
        is_empty
    }

    /// Resets the state.
    #[inline]
    fn reset(&self) {
        debug_assert_eq!(self.0.load(Acquire), usize::MAX);
        self.0.store(0, Release);
    }
}

/// Number of [`CollectorArena`] slots in the global arena.
const ARENA_LEN: usize = 32;

/// Global arena of [`Collector`] instances.
///
/// The arena can manage up to `32 * 32` [`Collector`] instances on a 32-bit system, and `64 * 32`
/// on a 64-bit system. The arena itself is `8 * 32` bytes on a 32-bit system and `16 * 32` bytes on
/// a 64-bit system.
static GLOBAL_COLLECTOR_ARENA: ([Bitmap; ARENA_LEN], [AtomicPtr<CollectorArena>; ARENA_LEN]) = (
    [const { Bitmap(AtomicUsize::new(0)) }; ARENA_LEN],
    [const { AtomicPtr::new(null_mut()) }; ARENA_LEN],
);

/// Separate arena with the same capacity and occupancy protocol for private states.
static GLOBAL_PRIVATE_ARENA: ([Bitmap; ARENA_LEN], [AtomicPtr<PrivateArena>; ARENA_LEN]) = (
    [const { Bitmap(AtomicUsize::new(0)) }; ARENA_LEN],
    [const { AtomicPtr::new(null_mut()) }; ARENA_LEN],
);

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::{ARENA_LEN, acquire_private, release_private};

    #[test]
    fn private_arena_capacity_and_heap_fallback() {
        let capacity = ARENA_LEN * usize::BITS as usize;
        let states: Vec<_> = (0..=capacity).map(|_| acquire_private()).collect();
        let addresses: HashSet<_> = states.iter().map(|ptr| ptr.addr()).collect();
        assert_eq!(addresses.len(), states.len());
        assert!(
            states
                .iter()
                .any(|ptr| unsafe { (**ptr).slot() == u8::MAX })
        );
        // Release in reverse order, covering both heap allocations and arena blocks.
        for ptr in states.into_iter().rev() {
            release_private(ptr);
        }
        // Reacquisition after freeing blocks must yield usable, reset states.
        let ptr = acquire_private();
        release_private(ptr);
    }

    #[test]
    fn private_arena_parallel_reuse() {
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let barrier = barrier.clone();
                thread::spawn(move || {
                    for _ in 0..8 {
                        let states: Vec<_> = (0..32).map(|_| acquire_private()).collect();
                        barrier.wait();
                        for ptr in states {
                            release_private(ptr);
                        }
                        barrier.wait();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }
}
