use std::ptr::{self, NonNull};
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::Ordering::Relaxed;

/// [`Collectible`] defines the memory layout for the type in order to be passed to the garbage
/// collector.
pub(super) trait Collectible {
    /// Returns the next [`Collectible`] pointer and its own destructor.
    #[allow(clippy::type_complexity)]
    fn next_ptr(&self) -> (Option<NonNull<dyn Collectible>>, fn(*mut ()));

    /// Sets the next [`Collectible`] pointer.
    fn set_next_ptr(&self, next_ptr: Option<NonNull<dyn Collectible>>);
}

/// [`Link`] defines basic linked list operations.
pub(super) struct Link {
    data: (AtomicPtr<()>, AtomicPtr<()>),
}

/// [`DeferredClosure`] implements [`Collectible`] for a closure to execute it after all the
/// current readers in the process are gone.
pub(super) struct DeferredClosure<F: 'static + FnOnce()> {
    f: Option<F>,
    link: Link,
}

impl Link {
    #[inline]
    pub(super) const fn new_shared() -> Self {
        Link {
            data: (
                AtomicPtr::new(ptr::without_provenance_mut(1)),
                AtomicPtr::new(ptr::null_mut()),
            ),
        }
    }

    #[inline]
    pub(super) const fn new_unique() -> Self {
        Link {
            data: (
                AtomicPtr::new(ptr::without_provenance_mut(0)),
                AtomicPtr::new(ptr::null_mut()),
            ),
        }
    }

    #[inline]
    pub(super) const fn ref_cnt(&self) -> &AtomicPtr<()> {
        &self.data.0
    }

    #[inline]
    pub(super) fn next_ptr(&self) -> Option<NonNull<dyn Collectible>> {
        let fat_ptr: (*mut (), *mut ()) = (self.data.0.load(Relaxed), self.data.1.load(Relaxed));
        unsafe {
            std::mem::transmute::<(*mut (), *mut ()), Option<NonNull<dyn Collectible>>>(fat_ptr)
        }
    }

    #[inline]
    pub(super) fn set_next_ptr(&self, next_ptr: Option<NonNull<dyn Collectible>>) {
        let data: (*mut (), *mut ()) = next_ptr.map_or_else(
            || (ptr::null_mut(), ptr::null_mut()),
            |p| unsafe { std::mem::transmute(p) },
        );
        self.data.0.store(data.0, Relaxed);
        self.data.1.store(data.1, Relaxed);
    }
}

impl<F: 'static + FnOnce()> DeferredClosure<F> {
    /// Allocates a new [`DeferredClosure`].
    #[inline]
    pub fn alloc(f: F) -> *mut dyn Collectible {
        let boxed = Box::new(DeferredClosure {
            f: Some(f),
            link: Link::new_unique(),
        });
        Box::into_raw(boxed)
    }
}

impl<F: 'static + FnOnce()> Collectible for DeferredClosure<F> {
    #[inline]
    fn next_ptr(&self) -> (Option<NonNull<dyn Collectible>>, fn(*mut ())) {
        (self.link.next_ptr(), |ptr: *mut ()| {
            drop(unsafe { Box::from_raw(ptr.cast::<Self>()) });
        })
    }

    #[inline]
    fn set_next_ptr(&self, next_ptr: Option<NonNull<dyn Collectible>>) {
        self.link.set_next_ptr(next_ptr);
    }
}

impl<F: 'static + FnOnce()> Drop for DeferredClosure<F> {
    #[inline]
    fn drop(&mut self) {
        if let Some(f) = self.f.take() {
            f();
        }
    }
}
