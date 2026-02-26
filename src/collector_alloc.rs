//! Memory allocator for [`Collector`](crate::collector::Collector).

use std::mem::forget;
use std::ptr::null_mut;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
use std::sync::atomic::{AtomicPtr, AtomicUsize};

use super::collector::Collector;

/// Allocates a new [`Collector`].
#[inline]
pub(super) fn alloc() -> *mut Collector {
    for i in 0..ARENA_LEN {
        let acquired_slot = GLOBAL_COLLECTOR_ARENA.0[i].acquire_slot();
        if acquired_slot != u8::MAX {
            let mut ptr = GLOBAL_COLLECTOR_ARENA.1[i].load(Acquire);
            if ptr.is_null() {
                let new_ptr = Box::into_raw(Box::new(CollectorArena(
                    [const { Collector::new() }; usize::BITS as usize],
                )));
                match GLOBAL_COLLECTOR_ARENA.1[i].compare_exchange(
                    null_mut(),
                    new_ptr,
                    AcqRel,
                    Acquire,
                ) {
                    Ok(_) => ptr = new_ptr,
                    Err(actual_ptr) => {
                        ptr = actual_ptr;
                        unsafe {
                            drop(Box::from_raw(new_ptr));
                        }
                    }
                }
            }
            unsafe {
                let collector = &mut (*ptr).0[acquired_slot as usize];
                collector.init((u8::try_from(i).unwrap_or(u8::MAX), acquired_slot));
                return collector;
            }
        }
    }

    // Fallback to heap
    let mut boxed = Box::new(Collector::new());
    boxed.init((u8::MAX, u8::MAX));
    Box::into_raw(boxed)
}

/// Deallocates a [`Collector`].
#[inline]
pub(super) fn dealloc(ptr: *mut ()) {
    let mut boxed = unsafe { Box::from_raw(ptr.cast::<Collector>()) };
    let slot = boxed.slot();
    if slot.0 == u8::MAX {
        drop(boxed);
    } else {
        Collector::clear(boxed.as_mut());
        forget(boxed);
        let arena_slot = &GLOBAL_COLLECTOR_ARENA.0[slot.0 as usize];
        if arena_slot.release_slot(slot.1) {
            let ptr = GLOBAL_COLLECTOR_ARENA.1[slot.0 as usize].swap(null_mut(), AcqRel);
            arena_slot.reset();
            drop(unsafe { Box::from_raw(ptr) });
        }
    }
}

/// A fixed-size array of [`Collector`] instances.
#[repr(align(4096))]
struct CollectorArena([Collector; usize::BITS as usize]);

/// Bitmap representing slot occupancy.
struct Metadata(AtomicUsize);

impl Metadata {
    /// Acquires a slot in the associated [`CollectorArena`].
    ///
    /// Returns `u8::MAX` if there are no free slots.
    #[inline]
    fn acquire_slot(&self) -> u8 {
        let mut free_slot = 0;
        if self
            .0
            .fetch_update(AcqRel, Acquire, |metadata| {
                free_slot = metadata.trailing_ones();
                if free_slot == usize::BITS {
                    None
                } else {
                    Some(metadata | (1_usize << free_slot))
                }
            })
            .is_ok()
        {
            return u8::try_from(free_slot).unwrap_or(u8::MAX);
        }
        u8::MAX
    }

    /// Releases the slot.
    ///
    /// Returns `true` if the collection is empty after marking that all the slots are occupied so
    /// that the caller is able to deallocate the corresponding [`CollectorArena`] instance.
    #[inline]
    fn release_slot(&self, slot: u8) -> bool {
        let mut is_empty = false;
        let _result: bool = self
            .0
            .fetch_update(AcqRel, Acquire, |mut metadata| {
                metadata &= !(1usize << (slot as usize));
                is_empty = metadata == 0;
                if is_empty {
                    Some(usize::MAX)
                } else {
                    Some(metadata)
                }
            })
            .is_ok();
        is_empty
    }

    /// Resets the state.
    #[inline]
    fn reset(&self) {
        self.0.store(0, Release);
    }
}

/// Number of [`CollectorArena`] slots in the global arena.
static ARENA_LEN: usize = 32;

/// Global arena of [`Collector`] instances.
///
/// The arena can manage up to `32 * 32` [`Collector`] instances on a 32-bit system, and `64 * 32`
/// on a 64-bit system. The arena itself is `8 * 32` bytes on a 32-bit system and `16 * 32` bytes on
/// a 64-bit system.
static GLOBAL_COLLECTOR_ARENA: ([Metadata; 32], [AtomicPtr<CollectorArena>; ARENA_LEN]) = (
    [const { Metadata(AtomicUsize::new(0)) }; ARENA_LEN],
    [const { AtomicPtr::new(null_mut()) }; ARENA_LEN],
);
