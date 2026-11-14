//! Arena allocators for [`Collector`] and [`PrivateState`].

use std::alloc::{Layout, dealloc};
use std::mem::{MaybeUninit, forget};
use std::ptr::null_mut;
use std::slice::from_raw_parts_mut;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicPtr, AtomicUsize};

use super::collector::{Collector, PrivateState};

/// Acquires a [`Collector`] from the arena, falling back to the heap if the arena is full.
#[inline]
pub(super) fn acquire_collector() -> *mut Collector {
    acquire_from(&GLOBAL_COLLECTOR_ARENA, Collector::new, Collector::reset)
}

/// Releases a [`Collector`].
pub(super) fn release_collector(ptr: *mut Collector) {
    Collector::clear::<false>(ptr);
    release_to(&GLOBAL_COLLECTOR_ARENA, ptr, unsafe { (*ptr).slot() });
}

/// Acquires a [`PrivateState`] from the arena, falling back to the heap if the arena is full.
#[inline]
pub(super) fn acquire_private_state() -> *mut PrivateState {
    acquire_from(
        &GLOBAL_PRIVATE_ARENA,
        PrivateState::new,
        PrivateState::reset,
    )
}

/// Releases a [`PrivateState`].
#[inline]
pub(super) fn release_private_state(ptr: *mut PrivateState) {
    release_to(&GLOBAL_PRIVATE_ARENA, ptr, unsafe { (*ptr).slot() });
}

/// Acquires and resets an arena slot, falling back to a separate allocation when full.
fn acquire_from<T>(
    arena: &([Bitmap; ARENA_LEN], [AtomicPtr<Arena<T>>; ARENA_LEN]),
    new: impl Fn() -> T,
    reset: impl Fn(&mut T, u8),
) -> *mut T {
    for (arena_slot, bitmap) in arena.0.iter().enumerate() {
        let acquired_slot = bitmap.acquire_slot();
        if acquired_slot == u8::MAX {
            continue;
        }
        let reservation = Reservation {
            arena,
            arena_slot,
            slot: usize::from(acquired_slot),
        };
        let block = &arena.1[arena_slot];
        let mut ptr = block.load(Acquire);
        if ptr.is_null() {
            let mut allocation = Box::<Arena<T>>::new_uninit();
            // Initialize in place to avoid an arena-sized temporary on the stack.
            // The arena's C layout puts the entry array at the allocation's start.
            let slots = unsafe {
                from_raw_parts_mut(
                    allocation.as_mut_ptr().cast::<MaybeUninit<T>>(),
                    usize::BITS as usize,
                )
            };
            let mut initialization = Initialization {
                slots,
                initialized: 0,
            };
            for slot in initialization.slots.iter_mut() {
                slot.write(new());
                initialization.initialized += 1;
            }
            forget(initialization);
            let new_ptr = Box::into_raw(unsafe { allocation.assume_init() });
            match block.compare_exchange(null_mut(), new_ptr, AcqRel, Acquire) {
                Ok(_) => ptr = new_ptr,
                Err(actual) => {
                    ptr = actual;
                    unsafe { drop(Box::from_raw(new_ptr)) };
                }
            }
        }
        // The bitmap reservation grants exclusive access to this initialized slot.
        let entry = unsafe { &mut (*ptr).0[usize::from(acquired_slot)] };
        reset(entry, u8::try_from(arena_slot).unwrap_or(u8::MAX));
        forget(reservation);
        return entry;
    }

    Box::into_raw(Box::new(new()))
}

/// Returns an exclusively owned entry to its arena or frees its separate allocation.
fn release_to<T>(
    arena: &([Bitmap; ARENA_LEN], [AtomicPtr<Arena<T>>; ARENA_LEN]),
    ptr: *mut T,
    arena_slot: u8,
) {
    if arena_slot == u8::MAX {
        unsafe {
            ptr.drop_in_place();
            dealloc(ptr.cast::<u8>(), Layout::new::<T>());
        }
    } else {
        let arena_slot = usize::from(arena_slot);
        let arena_addr = arena.1[arena_slot].load(Relaxed).addr();
        let slot = (ptr.addr() - arena_addr) / size_of::<T>();
        release_slot(arena, arena_slot, slot);
    }
}

/// Releases a slot and frees its arena block when empty.
fn release_slot<T>(
    arena: &([Bitmap; ARENA_LEN], [AtomicPtr<T>; ARENA_LEN]),
    arena_slot: usize,
    slot: usize,
) {
    let bitmap = &arena.0[arena_slot];
    if bitmap.release_slot(slot) {
        let ptr = arena.1[arena_slot].swap(null_mut(), Release);
        if !ptr.is_null() {
            unsafe {
                ptr.drop_in_place();
                dealloc(ptr.cast::<u8>(), Layout::new::<T>());
            }
        }
        bitmap.reset();
    }
}

/// Partially initialized arena entries, dropped if a constructor unwinds.
struct Initialization<'a, T> {
    /// Entry storage in the unpublished allocation.
    slots: &'a mut [MaybeUninit<T>],
    /// Number of entries initialized from the beginning of the slice.
    initialized: usize,
}

impl<T> Drop for Initialization<'_, T> {
    /// Drops only the entries whose constructors completed.
    fn drop(&mut self) {
        for slot in &mut self.slots[..self.initialized] {
            unsafe { slot.assume_init_drop() };
        }
    }
}

/// An unpublished arena slot, returned on allocation unwind.
struct Reservation<'a, T> {
    /// Arena containing the reservation.
    arena: &'a ([Bitmap; ARENA_LEN], [AtomicPtr<T>; ARENA_LEN]),
    /// Arena block containing the reservation.
    arena_slot: usize,
    /// Reserved slot within the block.
    slot: usize,
}

impl<T> Drop for Reservation<'_, T> {
    /// Returns the reserved slot to its arena.
    #[inline]
    fn drop(&mut self) {
        release_slot(self.arena, self.arena_slot, self.slot);
    }
}

/// An aligned fixed-size array of arena entries.
#[repr(C, align(4096))]
struct Arena<T>([T; usize::BITS as usize]);

/// Bitmap representing slot occupancy.
struct Bitmap(AtomicUsize);

impl Bitmap {
    /// Acquires a slot, returning `u8::MAX` if none is free.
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

    /// Releases a slot; if empty, returns `true` and blocks acquisitions until [`Self::reset`].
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

/// Number of [`Arena<Collector>`] slots in the global arena.
const ARENA_LEN: usize = 32;

/// Global arena of [`Collector`] instances.
///
/// The arena can manage up to `32 * 32` [`Collector`] instances on a 32-bit system, and `64 * 32`
/// on a 64-bit system. The arena itself is `8 * 32` bytes on a 32-bit system and `16 * 32` bytes on
/// a 64-bit system.
static GLOBAL_COLLECTOR_ARENA: (
    [Bitmap; ARENA_LEN],
    [AtomicPtr<Arena<Collector>>; ARENA_LEN],
) = (
    [const { Bitmap(AtomicUsize::new(0)) }; ARENA_LEN],
    [const { AtomicPtr::new(null_mut()) }; ARENA_LEN],
);

/// Separate arena with the same capacity and occupancy protocol for private states.
static GLOBAL_PRIVATE_ARENA: (
    [Bitmap; ARENA_LEN],
    [AtomicPtr<Arena<PrivateState>>; ARENA_LEN],
) = (
    [const { Bitmap(AtomicUsize::new(0)) }; ARENA_LEN],
    [const { AtomicPtr::new(null_mut()) }; ARENA_LEN],
);

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    #[test]
    fn heap_fallback() {
        let capacity = ARENA_LEN * usize::BITS as usize;
        let states: Vec<_> = (0..=capacity).map(|_| acquire_private_state()).collect();
        let addresses: HashSet<_> = states.iter().map(|ptr| ptr.addr()).collect();
        assert_eq!(addresses.len(), states.len());
        assert!(
            states
                .iter()
                .any(|ptr| unsafe { (**ptr).slot() == u8::MAX })
        );
        for ptr in states.into_iter().rev() {
            release_private_state(ptr);
        }
        let ptr = acquire_private_state();
        release_private_state(ptr);
    }

    #[test]
    fn parallel_reuse() {
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let barrier = barrier.clone();
                thread::spawn(move || {
                    for _ in 0..8 {
                        let states: Vec<_> = (0..32).map(|_| acquire_private_state()).collect();
                        barrier.wait();
                        for ptr in states {
                            release_private_state(ptr);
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
