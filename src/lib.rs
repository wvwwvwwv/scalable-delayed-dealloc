#![deny(missing_docs, warnings, clippy::all, clippy::pedantic)]
#![doc = include_str!("../README.md")]

mod atomic_owned;
pub use atomic_owned::AtomicOwned;

mod atomic_raw;
pub use atomic_raw::AtomicRaw;

mod atomic_shared;
pub use atomic_shared::AtomicShared;

pub mod bag;
pub use bag::Bag;

mod epoch;
pub use epoch::Epoch;

mod guard;
pub use guard::Guard;

mod linked_list;
pub use linked_list::{LinkedEntry, LinkedList};

mod private_collector;
pub use private_collector::PrivateCollector;

mod owned;
pub use owned::Owned;

mod ptr;
pub use ptr::Ptr;

pub mod queue;
pub use queue::Queue;

mod raw_ptr;
pub use raw_ptr::RawPtr;

mod shared;
pub use shared::Shared;

pub mod stack;
pub use stack::Stack;

mod tag;
pub use tag::Tag;

mod arena;
mod collector;
mod exit_guard;
mod link;
mod ref_counted;

/// Suspends the garbage collector of the current thread.
///
/// It returns `false` if there is an active [`Guard`] in the thread. Otherwise, it passes all its
/// retired instances to a free flowing garbage container that can be cleaned up by other threads.
///
/// # Examples
///
/// ```
/// use sdd::{suspend, Guard};
///
/// assert!(suspend());
///
/// {
///     let guard = Guard::new();
///     assert!(!suspend());
/// }
///
/// assert!(suspend());
/// ```
#[inline]
#[must_use]
pub fn suspend() -> bool {
    collector::Collector::suspend()
}

#[cfg(test)]
mod tests;
