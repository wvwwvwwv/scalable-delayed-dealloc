use std::cell::Cell;
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, fence};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, sleep};
use std::time::Duration;

use crate::collector::Collector;
use crate::link::Link;
use crate::{
    AtomicOwned, AtomicRaw, AtomicShared, Bag, Guard, LinkedList, Owned, PrivateCollector, Ptr,
    Queue, RawPtr, SendGuard, Shared, Stack, Tag, bag,
};

static_assertions::assert_impl_all!(PrivateCollector: RefUnwindSafe, Send, Sync, UnwindSafe);
static_assertions::assert_eq_size!(Collector, [u64; 16]);
static_assertions::assert_eq_align!(Link, usize);
static_assertions::assert_eq_size!(Guard, usize);
static_assertions::assert_eq_size!(Option<Guard>, usize);
static_assertions::assert_impl_all!(AtomicOwned<String>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(AtomicRaw<String>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(AtomicShared<String>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(Guard: RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(Ptr<String>: RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(RawPtr<String>: RefUnwindSafe, UnwindSafe);
static_assertions::assert_impl_all!(Shared<String>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(AtomicOwned<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(AtomicRaw<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(AtomicShared<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(Collector: Send, Sync);
static_assertions::assert_not_impl_all!(Guard: Send, Sync);
static_assertions::assert_not_impl_all!(Owned<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(Ptr<String>: Send, Sync);
static_assertions::assert_not_impl_all!(RawPtr<String>: Send, Sync);
static_assertions::assert_not_impl_all!(Ptr<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(RawPtr<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_all!(Shared<*const u8>: Send, Sync, RefUnwindSafe, UnwindSafe);
static_assertions::assert_not_impl_any!(Bag<Rc<String>>: Send, Sync);
static_assertions::assert_impl_all!(Bag<String>: Send, Sync, UnwindSafe);
static_assertions::assert_impl_all!(bag::IterMut<'static, String>: Send, Sync, UnwindSafe);
static_assertions::assert_not_impl_any!(Bag<*const String>: Send, Sync);
static_assertions::assert_not_impl_any!(bag::IterMut<'static, *const String>: Send, Sync);
static_assertions::assert_not_impl_any!(Queue<Rc<String>>: Send, Sync, FromIterator<Rc<String>>);
static_assertions::assert_impl_all!(Queue<String>: Send, Sync, UnwindSafe);
static_assertions::assert_not_impl_any!(Queue<*const String>: Send, Sync);
static_assertions::assert_not_impl_any!(Stack<Rc<String>>: Send, Sync, FromIterator<Rc<String>>);
static_assertions::assert_impl_all!(Stack<String>: Send, Sync, UnwindSafe);
static_assertions::assert_not_impl_any!(Stack<*const String>: Send, Sync);

thread_local! {
    // Disarmed before a panic to avoid triggering a second panic.
    static PANIC_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Emulates a panic in user code.
pub(crate) fn emulate_panic() {
    PANIC_AFTER.with(|remaining| {
        if let Some(count) = remaining.get() {
            remaining.set(count.checked_sub(1));
            assert_ne!(count, 0, "emulated panic");
        }
    });
}

#[test]
fn ebr_panic() {
    struct Payload(Arc<AtomicUsize>);
    impl Payload {
        fn new(live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Relaxed);
            Self(live.clone())
        }
    }
    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Relaxed);
            emulate_panic();
        }
    }

    for private in [false, true] {
        // Two owner allocations, collector initialization, optional private-state initialization,
        // and two payload destructors.
        for panic_at in 0..if private { 6 } else { 5 } {
            thread::spawn(move || {
                let live = Arc::new(AtomicUsize::new(0));
                PANIC_AFTER.with(|remaining| remaining.set(Some(panic_at)));
                let result = catch_unwind(|| {
                    let collector = PrivateCollector::new();
                    let shared = Shared::new(Payload::new(&live));
                    let owned = Owned::new(Payload::new(&live));
                    let guard = Guard::new();
                    if private {
                        unsafe {
                            assert!(collector.collect_shared(shared, &guard));
                            collector.collect_owned(owned, &guard);
                        }
                        drop(collector);
                    } else {
                        let ptr = owned.get_guarded_ptr(&guard);
                        drop(shared);
                        drop(owned);
                        guard.set_has_garbage();
                        assert!(guard.is_global() || guard.has_garbage());

                        for _ in 0..4 {
                            Guard::new().accelerate();
                        }
                        assert_ne!(ptr.as_ref().unwrap().0.load(Relaxed), 0);
                        drop(guard);

                        while Collector::current() == Collector::invalid() {
                            thread::yield_now();
                        }
                        assert!(Collector::clear::<false>(Collector::current().as_ptr()));
                    }
                });
                let remaining = PANIC_AFTER.with(|remaining| remaining.replace(None));
                assert!(remaining.is_none());
                drop(result);
                assert!(Collector::clear::<false>(Collector::current().as_ptr()));
                assert_eq!(live.load(Relaxed), 0);

                drop(Shared::new(Payload::new(&live)));
                drop(Owned::new(Payload::new(&live)));
                assert!(Collector::clear::<false>(Collector::current().as_ptr()));
                assert_eq!(live.load(Relaxed), 0);
            })
            .join()
            .unwrap();
        }
    }
}

struct A(AtomicUsize, usize, &'static AtomicBool);
impl Drop for A {
    fn drop(&mut self) {
        self.2.swap(true, Relaxed);
    }
}

struct B(&'static AtomicUsize);
impl Drop for B {
    fn drop(&mut self) {
        self.0.fetch_add(1, Relaxed);
    }
}

struct C<T>(Owned<T>);
impl<T> Drop for C<T> {
    fn drop(&mut self) {
        let guard = Guard::new();
        let guarded_ptr = self.0.get_guarded_ptr(&guard);
        assert!(!guarded_ptr.is_null());
    }
}

struct R(&'static AtomicUsize, usize, usize);
impl R {
    fn new(cnt: &'static AtomicUsize, task_id: usize, seq: usize) -> R {
        cnt.fetch_add(1, Relaxed);
        R(cnt, task_id, seq)
    }
}
impl Drop for R {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

#[test]
fn shared() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let mut shared = Shared::new(A(AtomicUsize::new(10), 10, &DESTROYED));
    if let Some(mut_ref) = unsafe { shared.get_mut() } {
        mut_ref.1 += 1;
    }
    shared.0.fetch_add(1, Relaxed);
    assert_eq!(shared.deref().0.load(Relaxed), 11);
    assert_eq!(shared.deref().1, 11);

    let mut shared_clone = shared.clone();
    assert!(unsafe { shared_clone.get_mut().is_none() });
    shared_clone.0.fetch_add(1, Relaxed);
    assert_eq!(shared_clone.deref().0.load(Relaxed), 12);
    assert_eq!(shared_clone.deref().1, 11);

    let mut shared_clone_again = shared_clone.clone();
    assert!(unsafe { shared_clone_again.get_mut().is_none() });
    assert_eq!(shared_clone_again.deref().0.load(Relaxed), 12);
    assert_eq!(shared_clone_again.deref().1, 11);

    drop(shared);
    assert!(!DESTROYED.load(Relaxed));
    assert!(unsafe { shared_clone_again.get_mut().is_none() });

    drop(shared_clone);
    assert!(!DESTROYED.load(Relaxed));
    assert!(unsafe { shared_clone_again.get_mut().is_some() });

    drop(shared_clone_again);
    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn shared_get_mut_retained_reference() {
    let shared = Shared::new(10_usize);
    let reference = &*shared;
    let mut shared_clone = shared.clone();
    assert!(unsafe { shared_clone.get_mut() }.is_none());
    assert_eq!(*reference, 10);
}

#[test]
fn owned() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let mut owned = Owned::new(A(AtomicUsize::new(10), 10, &DESTROYED));
    unsafe {
        *owned.get_mut().0.get_mut() += 2;
        owned.get_mut().1 += 2;
    }
    assert_eq!(owned.deref().0.load(Relaxed), 12);
    assert_eq!(owned.deref().1, 12);

    let guard = Guard::new();
    let ptr = owned.get_guarded_ptr(&guard);
    assert!(ptr.get_shared().is_none());

    drop(owned);
    assert!(!DESTROYED.load(Relaxed));

    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn release_shutdown() {
    let shared = Shared::new(false);
    let shared_clone = shared.clone();
    let thread = thread::spawn(move || {
        let _released = shared_clone.release();
    });
    let _released = shared.release();
    thread.join().unwrap();
}

#[test]
fn accelerate() {
    let current_epoch = Guard::new().epoch();
    let target_epoch = current_epoch.next().next().next().next().next();

    let thread = thread::spawn(move || {
        loop {
            let guard = Guard::new();
            if guard.epoch() == target_epoch {
                break;
            }
            guard.accelerate();
            thread::yield_now();
        }
    });
    loop {
        let guard = Guard::new();
        if guard.epoch() == target_epoch {
            break;
        }
        guard.accelerate();
    }
    assert!(thread.join().is_ok());
}

#[test]
fn send_guard() {
    let shared = Shared::new(42_usize);
    let shared_clone = shared.clone();
    let barrier = Arc::new(Barrier::new(2));
    let barrier_clone = barrier.clone();

    let send_guard = SendGuard::new();
    let thread = thread::spawn(move || {
        let ptr = shared_clone.get_guarded_ptr(&send_guard);
        drop(shared_clone);

        barrier_clone.wait();
        barrier_clone.wait();
        assert_eq!(ptr.as_ref().map(|value| *value), Some(42));
    });

    // This thread has to retire the value: `accelerate` doesn't reclaim it otherwise.
    barrier.wait();
    drop(shared);
    for _ in 0..16 {
        Guard::new().accelerate();
    }
    barrier.wait();
    assert!(thread.join().is_ok());
}

#[test]
fn shared_send() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let shared = Shared::new(A(AtomicUsize::new(14), 14, &DESTROYED));
    let shared_clone = shared.clone();
    let thread = thread::spawn(move || {
        assert_eq!(shared_clone.0.load(Relaxed), 14);
        unsafe {
            assert!(!shared_clone.drop_in_place());
        }
    });
    assert!(thread.join().is_ok());
    assert_eq!(shared.0.load(Relaxed), 14);

    unsafe {
        assert!(shared.drop_in_place());
    }

    assert!(DESTROYED.load(Relaxed));
}

#[test]
fn shared_nested_thread() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let thread = thread::spawn(move || {
        let nested_shared = Shared::new(Shared::new(A(AtomicUsize::new(10), 10, &DESTROYED)));
        assert!(!DESTROYED.load(Relaxed));
        drop(nested_shared);
    });
    assert!(thread.join().is_ok());

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn owned_nested_unchecked() {
    let nested_owned = Owned::new(C(Owned::new(C(Owned::new(11)))));
    assert_eq!(*(nested_owned.0.0), 11);
}

#[test]
fn dependent_load() {
    let num_iter = if cfg!(miri) { 8 } else { 1024 * 1024 };
    let owned = Arc::new(AtomicOwned::new(&"Hello"));
    let shared = Arc::new(AtomicShared::new(&"Hi"));
    let barrier = Arc::new(Barrier::new(2));
    let owned_clone = owned.clone();
    let shared_clone = shared.clone();
    let barrier_clone = barrier.clone();
    let thread = thread::spawn(move || {
        barrier_clone.wait();
        for _ in 0..num_iter {
            owned_clone.swap((Some(Owned::new(&"Hello")), Tag::None), Relaxed);
            shared_clone.swap((Some(Shared::new(&"Hi")), Tag::None), Relaxed);
        }
    });
    barrier.wait();
    for _ in 0..num_iter {
        let guard = Guard::new();
        let s = owned.load(Relaxed, &guard).as_ref().unwrap();
        assert_eq!(**s, "Hello");
        let s = shared.load(Relaxed, &guard).as_ref().unwrap();
        assert_eq!(**s, "Hi");
    }
    assert!(thread.join().is_ok());
}

#[test]
fn atomic_shared() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_shared = AtomicShared::new(A(AtomicUsize::new(10), 10, &DESTROYED));
    assert!(!DESTROYED.load(Relaxed));

    let guard = Guard::new();
    let atomic_shared_clone = atomic_shared.clone(Relaxed, &guard);
    assert_eq!(
        atomic_shared_clone
            .load(Relaxed, &guard)
            .as_ref()
            .unwrap()
            .1,
        10
    );

    drop(atomic_shared);
    assert!(!DESTROYED.load(Relaxed));

    atomic_shared_clone.update_tag_if(Tag::Second, |_| true, Relaxed, Relaxed, &guard);

    drop(atomic_shared_clone);
    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn atomic_owned() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_owned = AtomicOwned::new(A(AtomicUsize::new(10), 10, &DESTROYED));
    assert!(!DESTROYED.load(Relaxed));

    let guard = Guard::new();
    let ptr = atomic_owned.load(Relaxed, &guard);
    assert_eq!(ptr.as_ref().map(|a| a.1), Some(10));

    atomic_owned.update_tag_if(Tag::Second, |_| true, Relaxed, Relaxed, &guard);

    drop(atomic_owned);
    assert_eq!(ptr.as_ref().map(|a| a.1), Some(10));

    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[allow(deprecated)]
#[test]
fn atomic_raw() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_raw = AtomicRaw::null();
    assert!(!DESTROYED.load(Relaxed));

    let owned = Owned::new(A(AtomicUsize::new(1), 1, &DESTROYED));

    let guard = Guard::new();
    let ptr = owned.into_raw();

    assert!(
        atomic_raw
            .fetch_update(
                Relaxed,
                Relaxed,
                |p| if p.is_null() { Some(ptr) } else { None },
                &guard,
            )
            .is_ok()
    );

    assert!(
        atomic_raw
            .compare_exchange(ptr, RawPtr::null(), Relaxed, Relaxed, &guard)
            .is_ok()
    );
    assert!(
        atomic_raw
            .compare_exchange(
                RawPtr::null(),
                RawPtr::null().with_tag(Tag::First),
                Relaxed,
                Relaxed,
                &guard,
            )
            .is_ok()
    );
    assert!(
        atomic_raw
            .compare_exchange(RawPtr::null(), ptr, Relaxed, Relaxed, &guard)
            .is_err()
    );

    let owned_copy = unsafe { Owned::from_raw(ptr).unwrap() };
    drop(owned_copy);
    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn atomic_shared_send() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_shared = AtomicShared::new(A(AtomicUsize::new(17), 17, &DESTROYED));
    assert!(!DESTROYED.load(Relaxed));

    let thread = thread::spawn(move || {
        let guard = Guard::new();
        let ptr = atomic_shared.load(Relaxed, &guard);
        assert_eq!(ptr.as_ref().unwrap().0.load(Relaxed), 17);
    });
    assert!(thread.join().is_ok());

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn atomic_pointer_publication() {
    macro_rules! check {
        ($atomic:ident, $owner:ident) => {
            for operation in 0..3 {
                let value = $atomic::<usize>::null();
                let guard = Guard::new();
                thread::scope(|scope| {
                    scope.spawn(|| {
                        drop(value.swap((Some($owner::new(42)), Tag::None), Relaxed));
                    });
                    loop {
                        let observed = if operation == 0 {
                            value.update_tag_if(
                                Tag::First,
                                |ptr| ptr.as_ref().is_some_and(|v| *v == 42),
                                Relaxed,
                                Relaxed,
                                &guard,
                            )
                        } else {
                            let result = if operation == 1 {
                                value.compare_exchange(
                                    Ptr::null(),
                                    (None, Tag::None),
                                    Relaxed,
                                    Relaxed,
                                    &guard,
                                )
                            } else {
                                value.compare_exchange_weak(
                                    Ptr::null(),
                                    (None, Tag::None),
                                    Relaxed,
                                    Relaxed,
                                    &guard,
                                )
                            };
                            result
                                .err()
                                .is_some_and(|(_, ptr)| ptr.as_ref().is_some_and(|v| *v == 42))
                        };
                        if observed {
                            break;
                        }
                        thread::yield_now();
                    }
                });
            }
        };
    }
    check!(AtomicOwned, Owned);
    check!(AtomicShared, Shared);
}

#[test]
fn outdated_epoch() {
    // - T1: a guard, epoch: 0.
    // - T3: epoch: 0 -> 1 -> 2.
    // - T2: a guard, may load epoch 1 first, announce epoch 2 -> load the value.
    // - T1: retire the value -> a guard, may still load epoch 1 -> another guard, load epoch 2.
    // - T3: epoch: 2 -> 3, since T2 is in epoch 2.
    // - T1: a guard, load epoch 3 -> free the value if epoch 1 was counted.
    // - T2: read the value -> use-after-free.
    fn advance() {
        let epoch = Guard::new().epoch();
        for _ in 0..4 {
            if Guard::new().epoch() == epoch {
                Guard::new().accelerate();
            }
        }
    }

    for _ in 0..16 {
        let value = AtomicOwned::new([1, 2, 3]);
        // `Relaxed`: T1 cannot load an outdated epoch if it is synchronized with T3.
        let step = AtomicUsize::new(0);
        let ready = Barrier::new(2);
        let wait = |target| {
            while step.load(Relaxed) != target {
                thread::yield_now();
            }
        };
        let guards = || (0..4).for_each(|_| drop(Guard::new()));
        thread::scope(|scope| {
            scope.spawn(|| {
                ready.wait();
                guards();
                step.store(1, Relaxed);
                wait(3);
                drop(value.swap((None, Tag::None), AcqRel));
                guards();
                step.store(4, Relaxed);
                wait(5);
                guards();
                step.store(6, Relaxed);
                // Other tests immediately reclaim the garbage of terminated threads.
                wait(7);
            });
            scope.spawn(|| {
                drop(Guard::new());
                ready.wait();
                wait(2);
                let guard = Guard::new();
                let ptr = value.load(Acquire, &guard);
                step.store(3, Relaxed);
                wait(6);
                let value = ptr.as_ref().copied();
                step.store(7, Relaxed);
                assert_eq!(value, Some([1, 2, 3]));
            });
            wait(1);
            advance();
            // T1 and T2 may miss this update, because there is no memory barrier after it.
            Guard::new().accelerate();
            step.store(2, Relaxed);
            wait(4);
            advance();
            step.store(5, Relaxed);
        });
    }
}

#[test]
fn atomic_owned_update_tag_if() {
    struct Payload(usize, Arc<AtomicUsize>);
    impl Drop for Payload {
        fn drop(&mut self) {
            self.1.fetch_add(1, Relaxed);
        }
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let atomic_owned = AtomicOwned::new(Payload(42, drops.clone()));
    let mut iter = 0;
    assert!(atomic_owned.update_tag_if(
        Tag::First,
        |ptr| {
            iter += 1;
            if iter == 1 {
                drop(atomic_owned.swap(
                    (Some(Owned::new(Payload(43, drops.clone()))), Tag::None),
                    AcqRel,
                ));
                for _ in 0..16 {
                    Guard::new().accelerate();
                }
                assert_eq!(ptr.as_ref().unwrap().0, 42);
            } else {
                assert_eq!(ptr.as_ref().unwrap().0, 43);
                for _ in 0..16 {
                    Guard::new().accelerate();
                }
            }
            assert_eq!(drops.load(Relaxed), 0, "guard did not span retries");
            true
        },
        Acquire,
        Acquire,
        &Guard::new(),
    ));

    assert!(iter >= 2);
    assert_eq!(atomic_owned.tag(Acquire), Tag::First);
    drop(atomic_owned);

    while drops.load(Relaxed) != 2 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn reclaim_collector() {
    static DEALLOCATED: AtomicUsize = AtomicUsize::new(0);

    let num_threads = if cfg!(miri) { 33 } else { 257 };
    let num_iter = if cfg!(miri) { 8 } else { 64 };

    for _ in 0..num_iter {
        thread::scope(|s| {
            for _ in 0..num_threads {
                assert!(
                    s.spawn(|| {
                        let owned = Owned::new(B(&DEALLOCATED));
                        assert_ne!(owned.0.load(Relaxed), usize::MAX);
                    })
                    .join()
                    .is_ok()
                );
            }
        });

        while DEALLOCATED.load(Relaxed) != num_threads {
            Guard::new().accelerate();
            thread::yield_now();
        }
        DEALLOCATED.store(0, Relaxed);
    }
}

#[test]
fn reclaim_collector_nested() {
    static DEALLOCATED: AtomicUsize = AtomicUsize::new(0);

    let num_threads = if cfg!(miri) { 4 } else { 16 };
    let num_iter = if cfg!(miri) { 4 } else { 64 };

    for _ in 0..num_iter {
        thread::scope(|s| {
            let threads: Vec<_> = (0..num_threads)
                .map(|_| {
                    s.spawn(|| {
                        let guard = Guard::new();
                        let owned_shared = Owned::new(Shared::new(B(&DEALLOCATED)));
                        assert_ne!(
                            owned_shared
                                .get_guarded_ptr(&guard)
                                .as_ref()
                                .unwrap()
                                .0
                                .load(Relaxed),
                            usize::MAX
                        );
                        let owned = Owned::new(B(&DEALLOCATED));
                        assert_ne!(
                            owned
                                .get_guarded_ptr(&guard)
                                .as_ref()
                                .unwrap()
                                .0
                                .load(Relaxed),
                            usize::MAX
                        );
                    })
                })
                .collect();
            for t in threads {
                assert!(t.join().is_ok());
            }
        });

        while DEALLOCATED.load(Relaxed) != num_threads * 2 {
            Guard::new().accelerate();
            thread::yield_now();
        }
        DEALLOCATED.store(0, Relaxed);
    }
}

#[test]
fn spawn_in_drop() {
    struct D;
    impl Drop for D {
        fn drop(&mut self) {
            let shared = Shared::new("HELLO?".to_owned());
            let barrier = Arc::new(Barrier::new(2));
            let shared_clone = shared.clone();
            let barrier_clone = barrier.clone();
            let thread = thread::spawn(move || {
                let guard = Guard::new();
                let ptr = shared_clone.get_guarded_ptr(&guard);
                drop(shared_clone);
                barrier_clone.wait();
                sleep(Duration::from_millis(4));
                assert_eq!(ptr.as_ref().map(String::as_str), Some("HELLO?"));
            });
            barrier.wait();
            drop(shared);
            drop(thread);
        }
    }

    let thread = thread::spawn(move || {
        let guard = Guard::new();
        let d = Shared::new(D);
        let dd = Shared::new(Shared::new(D));
        drop(d);
        drop(dd);
        drop(guard);
    });
    assert!(thread.join().is_ok());
    sleep(Duration::from_millis(16));
}

#[test]
fn private_collector() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    let shared = Shared::new(R::new(&INST_CNT, 0, 0));
    let owned = Owned::new(R::new(&INST_CNT, 0, 0));

    let private_collector = Arc::new(PrivateCollector::default());
    let private_collector_clone = private_collector.clone();

    let thread = thread::spawn(move || {
        let guard = Guard::new();
        unsafe {
            private_collector_clone.collect_owned(owned, &guard);
        }
    });
    let guard = Guard::new();
    unsafe {
        assert!(private_collector.collect_shared(shared, &guard));
    }
    assert!(thread.join().is_ok());
    Guard::new().accelerate();
    drop(private_collector);
    assert_eq!(INST_CNT.load(Relaxed), 0);
}

#[test]
fn private_collector_parallel() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    let private_collector_1 = Arc::new(PrivateCollector::default());
    let private_collector_2 = Arc::new(PrivateCollector::default());

    let mut threads = Vec::new();
    let concurrency = if cfg!(miri) { 3 } else { 16 };
    for _ in 0..concurrency {
        let private_collector_1_clone = private_collector_1.clone();
        let private_collector_2_clone = private_collector_2.clone();
        threads.push(thread::spawn(move || {
            for _ in 0..concurrency {
                let shared = Shared::new(R::new(&INST_CNT, 0, 0));
                assert!(unsafe { private_collector_1_clone.collect_shared(shared, &Guard::new()) });
                let owned = Owned::new(R::new(&INST_CNT, 0, 0));
                unsafe { private_collector_2_clone.collect_owned(owned, &Guard::new()) };
                Guard::new().accelerate();
            }
        }));
    }
    for t in threads {
        assert!(t.join().is_ok());
    }

    drop(private_collector_1);
    drop(private_collector_2);
    assert_eq!(INST_CNT.load(Relaxed), 0);
}

#[test]
fn private_collector_nested() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    struct O(PrivateCollector);
    struct S(O);

    let private_collector_o = Owned::new(O(PrivateCollector::new()));
    let private_collector_s = Arc::new(S(O(PrivateCollector::new())));
    let shared = Shared::new(R::new(&INST_CNT, 0, 0));
    let owned = Owned::new(R::new(&INST_CNT, 0, 0));

    let thread = thread::spawn(move || {
        let guard = Guard::new();
        unsafe {
            private_collector_o.0.collect_owned(owned, &guard);
        }
        private_collector_o
    });
    let guard = Guard::new();
    unsafe {
        assert!(private_collector_s.0.0.collect_shared(shared, &guard));
    }
    let private_collector_o = thread.join().unwrap();
    unsafe {
        private_collector_s
            .0
            .0
            .collect_owned(private_collector_o, &guard);
    }
    drop(private_collector_s);
    assert_eq!(INST_CNT.load(Relaxed), 0);
}

struct PrivateDropCount(Arc<AtomicUsize>);
impl Drop for PrivateDropCount {
    fn drop(&mut self) {
        self.0.fetch_add(1, Relaxed);
    }
}

struct NestedPrivateDrop {
    collector: Option<PrivateCollector>,
    dropped: Arc<AtomicUsize>,
    completed: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
    executed_on: Arc<AtomicUsize>,
}
impl Drop for NestedPrivateDrop {
    fn drop(&mut self) {
        self.executed_on
            .store(Collector::current().as_ptr().addr(), Relaxed);
        drop(self.collector.take());
        if self.dropped.load(Relaxed) != 1 {
            self.failed.store(true, Relaxed);
        }
        self.completed.fetch_add(1, Relaxed);
    }
}

fn nested_private_drop(
    guard: &Guard,
    completed: &Arc<AtomicUsize>,
    failed: &Arc<AtomicBool>,
    executed_on: &Arc<AtomicUsize>,
) -> Owned<NestedPrivateDrop> {
    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), guard);
    }
    Owned::new(NestedPrivateDrop {
        collector: Some(collector),
        dropped,
        completed: completed.clone(),
        failed: failed.clone(),
        executed_on: executed_on.clone(),
    })
}

fn accelerate_until_private_drops(completed: &AtomicUsize, expected: usize) {
    while completed.load(Relaxed) != expected {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn collector_cadence() {
    for private in [false, true] {
        for accelerate in [false, true] {
            let collector = PrivateCollector::new();
            let dropped = Arc::new(AtomicUsize::new(0));
            let owned = Owned::new(PrivateDropCount(dropped.clone()));
            if private {
                unsafe { collector.collect_owned(owned, &Guard::new()) };
            } else {
                drop(owned);
            }

            while dropped.load(Relaxed) == 0 {
                let guard = Guard::new();
                if accelerate {
                    guard.accelerate();
                }
                drop(guard);
                thread::yield_now();
            }
            assert_eq!(dropped.load(Relaxed), 1);
            drop(collector);
        }
    }
}

#[test]
fn local_collector_cadence_after_retirement() {
    struct RetireLocalOnDrop(Arc<AtomicUsize>);
    impl Drop for RetireLocalOnDrop {
        fn drop(&mut self) {
            drop(Owned::new(PrivateDropCount(self.0.clone())));
        }
    }

    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    unsafe {
        collector.collect_owned(
            Owned::new(RetireLocalOnDrop(dropped.clone())),
            &Guard::new(),
        );
    }
    while dropped.load(Relaxed) == 0 {
        drop(Guard::new());
        thread::yield_now();
    }
    assert_eq!(dropped.load(Relaxed), 1);
    drop(collector);
}

#[test]
fn private_collector_non_send() {
    let collector = PrivateCollector::new();
    let value = std::rc::Rc::new(());
    unsafe {
        collector.collect_owned(Owned::new_unchecked(value.clone()), &Guard::new());
    }
    thread::spawn(|| {
        for _ in 0..512 {
            Guard::new().accelerate();
        }
    })
    .join()
    .unwrap();

    assert_eq!(Rc::strong_count(&value), 2);
    while Rc::strong_count(&value) != 1 {
        Guard::new().accelerate();
        thread::yield_now();
    }
    drop(collector);
}

#[test]
fn private_collector_cadence_after_callback_retirement() {
    struct RetireOnDrop {
        created: Arc<Mutex<Option<PrivateCollector>>>,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for RetireOnDrop {
        fn drop(&mut self) {
            let collector = PrivateCollector::new();
            unsafe {
                collector.collect_owned(
                    Owned::new(PrivateDropCount(self.dropped.clone())),
                    &Guard::new(),
                );
            }
            *self.created.lock().unwrap() = Some(collector);
        }
    }

    let outer = PrivateCollector::new();
    let created = Arc::new(Mutex::new(None));
    let dropped = Arc::new(AtomicUsize::new(0));
    unsafe {
        outer.collect_owned(
            Owned::new(RetireOnDrop {
                created: created.clone(),
                dropped: dropped.clone(),
            }),
            &Guard::new(),
        );
    }
    while dropped.load(Relaxed) == 0 {
        drop(Guard::new());
        thread::yield_now();
    }
    assert!(created.lock().unwrap().is_some());
    drop(outer);
}

#[test]
fn private_collector_cadence_after_blocked_scan() {
    let collector = Arc::new(PrivateCollector::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let guard = Guard::new();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let worker = {
        let collector = collector.clone();
        let dropped = dropped.clone();
        thread::spawn(move || {
            unsafe {
                collector
                    .collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
            }
            for _ in 0..512 {
                drop(Guard::new());
            }
            waiting_tx.send(()).unwrap();
            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            while dropped.load(Relaxed) == 0 {
                drop(Guard::new());
                thread::yield_now();
            }
        })
    };
    waiting_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(dropped.load(Relaxed), 0);
    drop(guard);
    resume_tx.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(dropped.load(Relaxed), 1);
    drop(collector);
}

#[test]
fn private_collector_cadence_after_thread_exit() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let collector = {
        let dropped = dropped.clone();
        thread::spawn(move || {
            let collector = PrivateCollector::new();
            unsafe {
                collector.collect_owned(Owned::new(PrivateDropCount(dropped)), &Guard::new());
            }
            collector
        })
        .join()
        .unwrap()
    };
    while dropped.load(Relaxed) == 0 {
        drop(Guard::new());
        thread::yield_now();
    }
    drop(collector);
}

#[test]
fn private_collector_epoch_pin() {
    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    let guard = Guard::new();
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &guard);
    }
    thread::spawn(|| {
        for _ in 0..512 {
            Guard::new().accelerate();
        }
    })
    .join()
    .unwrap();
    assert_eq!(dropped.load(Relaxed), 0);
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &guard);
    }
    assert_eq!(dropped.load(Relaxed), 0);
    drop(guard);
    accelerate_until_private_drops(&dropped, 2);
    drop(collector);
}

#[test]
fn private_collector_nested_reclamation() {
    for periodic in [false, true] {
        let num_entries = if periodic {
            if cfg!(miri) { 3 } else { 32 }
        } else {
            1
        };
        let completed = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let executed_on = Arc::new(AtomicUsize::new(0));
        let outer = PrivateCollector::new();
        let guard = Guard::new();
        for _ in 0..num_entries {
            let owned = nested_private_drop(&guard, &completed, &failed, &executed_on);
            if periodic {
                unsafe { outer.collect_owned(owned, &guard) };
            } else {
                drop(owned);
            }
        }
        if periodic {
            drop(guard);
            accelerate_until_private_drops(&completed, num_entries);
        } else {
            assert!(Collector::clear::<false>(Collector::current().as_ptr()));
            drop(guard);
        }
        assert_ne!(executed_on.load(Relaxed), 0);
        assert!(!failed.load(Relaxed));
        drop(outer);
        assert_eq!(completed.load(Relaxed), num_entries);
    }
}

#[test]
fn private_collector_push_in_drop() {
    struct PushOnDrop {
        collector: Arc<PrivateCollector>,
        dropped: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        failed: Arc<AtomicBool>,
    }
    impl Drop for PushOnDrop {
        fn drop(&mut self) {
            let guard = Guard::new();
            unsafe {
                self.collector
                    .collect_owned(Owned::new(PrivateDropCount(self.dropped.clone())), &guard);
                if !self
                    .collector
                    .collect_shared(Shared::new(PrivateDropCount(self.dropped.clone())), &guard)
                {
                    self.failed.store(true, Relaxed);
                }
            }
            self.completed.fetch_add(1, Relaxed);
        }
    }

    let collector = Arc::new(PrivateCollector::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let guard = Guard::new();
    unsafe {
        collector.collect_owned(
            Owned::new(PushOnDrop {
                collector: collector.clone(),
                dropped: dropped.clone(),
                completed: completed.clone(),
                failed: failed.clone(),
            }),
            &guard,
        );
    }
    drop(guard);

    accelerate_until_private_drops(&completed, 1);
    assert!(!failed.load(Relaxed));
    drop(collector);
    assert_eq!(dropped.load(Relaxed), 2);
    assert_eq!(completed.load(Relaxed), 1);
}

#[test]
fn private_collector_nested_late_payload() {
    struct Holder {
        collector: Option<Arc<PrivateCollector>>,
        dropped: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        failed: Arc<AtomicBool>,
    }
    impl Drop for Holder {
        fn drop(&mut self) {
            drop(self.collector.take());
            self.failed.store(self.dropped.load(Relaxed) != 1, Relaxed);
            self.completed.fetch_add(1, Relaxed);
        }
    }

    let outer = PrivateCollector::new();
    let inner = Arc::new(PrivateCollector::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let guard = Guard::new();
    unsafe {
        outer.collect_owned(
            Owned::new(Holder {
                collector: Some(inner.clone()),
                dropped: dropped.clone(),
                completed: completed.clone(),
                failed: failed.clone(),
            }),
            &guard,
        );
        inner.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &guard);
    }
    drop(inner);
    drop(guard);
    accelerate_until_private_drops(&completed, 1);
    assert!(!failed.load(Relaxed));
    drop(outer);
}

#[test]
fn private_collector_batch_exact_once() {
    struct IndexedDrop {
        index: usize,
        dropped: Arc<[AtomicUsize; 8]>,
    }
    impl Drop for IndexedDrop {
        fn drop(&mut self) {
            self.dropped[self.index].fetch_add(1, Relaxed);
        }
    }
    let collector = PrivateCollector::new();
    let dropped = Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
    let guard = Guard::new();
    for index in 0..8 {
        unsafe {
            collector.collect_owned(
                Owned::new(IndexedDrop {
                    index,
                    dropped: dropped.clone(),
                }),
                &guard,
            );
        }
    }
    drop(collector);
    assert!(dropped.iter().all(|count| count.load(Relaxed) == 1));
    drop(guard);
}

#[test]
fn private_collector_wakes_after_idle_scan() {
    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
    }
    accelerate_until_private_drops(&dropped, 1);
    for _ in 0..16 {
        Guard::new().accelerate();
    }
    thread::scope(|scope| {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let collector = &collector;
        let dropped = &dropped;
        scope.spawn(move || {
            unsafe {
                collector
                    .collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
            }
            ready_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        while dropped.load(Relaxed) != 2 {
            Guard::new().accelerate();
            thread::yield_now();
        }
        finish_tx.send(()).unwrap();
    });
    for _ in 0..16 {
        Guard::new().accelerate();
    }
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
    }
    accelerate_until_private_drops(&dropped, 3);
    drop(collector);
}

#[test]
fn private_collector_epoch_wraparound() {
    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    let rounds = if cfg!(miri) { 8 } else { 72 };
    for expected in 1..=rounds {
        unsafe {
            collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
        }
        accelerate_until_private_drops(&dropped, expected);
    }
    drop(collector);
    assert_eq!(dropped.load(Relaxed), rounds);
}

#[test]
fn private_collector_construct() {
    struct ConstructAndDrop {
        dropped: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        failed: Arc<AtomicBool>,
    }
    impl Drop for ConstructAndDrop {
        fn drop(&mut self) {
            let collector = PrivateCollector::new();
            let guard = Guard::new();
            unsafe {
                collector.collect_owned(Owned::new(PrivateDropCount(self.dropped.clone())), &guard);
                assert!(
                    collector.collect_shared(
                        Shared::new(PrivateDropCount(self.dropped.clone())),
                        &guard
                    )
                );
            }
            drop(collector);
            thread::spawn(|| Guard::new().accelerate()).join().unwrap();
            self.failed.store(self.dropped.load(Relaxed) != 2, Relaxed);
            self.completed.fetch_add(1, Relaxed);
        }
    }

    for mode in 0..3 {
        let dropped = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let guard = Guard::new();
        let owned = Owned::new(ConstructAndDrop {
            dropped: dropped.clone(),
            completed: completed.clone(),
            failed: failed.clone(),
        });
        if mode == 0 {
            drop(owned);
            assert!(Collector::clear::<false>(Collector::current().as_ptr()));
        } else {
            let outer = PrivateCollector::new();
            unsafe { outer.collect_owned(owned, &guard) };
            if mode == 2 {
                drop(guard);
                accelerate_until_private_drops(&completed, 1);
            }
            drop(outer);
        }
        assert_eq!(completed.load(Relaxed), 1);
        assert_eq!(dropped.load(Relaxed), 2);
        assert!(!failed.load(Relaxed));
    }
}

#[test]
fn private_collector_nested_scan() {
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let executed_on = Arc::new(AtomicUsize::new(0));
    let guard = Guard::new();
    let thread = {
        let completed = completed.clone();
        let failed = failed.clone();
        let executed_on = executed_on.clone();
        thread::spawn(move || {
            let outer = PrivateCollector::new();
            let guard = Guard::new();
            unsafe {
                outer.collect_owned(
                    nested_private_drop(&guard, &completed, &failed, &executed_on),
                    &guard,
                );
            }
            outer
        })
    };
    let outer = thread.join().unwrap();
    assert_eq!(completed.load(Relaxed), 0);
    drop(guard);
    accelerate_until_private_drops(&completed, 1);
    assert_ne!(executed_on.load(Relaxed), 0);
    assert!(!failed.load(Relaxed));
    drop(outer);
}

#[test]
fn private_collector_purge_rotation() {
    struct BlockingDrop {
        started: mpsc::SyncSender<()>,
        finish: mpsc::Receiver<()>,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            self.started.send(()).unwrap();
            self.finish.recv().unwrap();
            self.dropped.fetch_add(1, Relaxed);
        }
    }

    let dropped = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = mpsc::sync_channel(0);
    let (finish_tx, finish_rx) = mpsc::sync_channel(0);
    let outer = Arc::new(PrivateCollector::new());
    let guard = Guard::new();
    let worker = {
        let outer = outer.clone();
        let dropped = dropped.clone();
        thread::spawn(move || unsafe {
            outer.collect_owned(
                Owned::new(BlockingDrop {
                    started: started_tx,
                    finish: finish_rx,
                    dropped,
                }),
                &Guard::new(),
            );
        })
    };
    worker.join().unwrap();
    drop(guard);
    let scanner = {
        let dropped = dropped.clone();
        thread::spawn(move || accelerate_until_private_drops(&dropped, 1))
    };
    started_rx.recv_timeout(Duration::from_secs(10)).unwrap();

    let (entered_tx, entered_rx) = mpsc::sync_channel(0);
    let (purged_tx, purged_rx) = mpsc::sync_channel(0);
    let purger = {
        let dropped = dropped.clone();
        thread::spawn(move || {
            entered_tx.send(()).unwrap();
            drop(outer);
            purged_tx.send(dropped.load(Relaxed)).unwrap();
        })
    };
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(
        purged_rx.recv_timeout(Duration::from_millis(20)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    finish_tx.send(()).unwrap();
    assert_eq!(purged_rx.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
    scanner.join().unwrap();
    purger.join().unwrap();
}

#[test]
fn private_collector_purge() {
    let num_ops = if cfg!(miri) { 8 } else { 128 };
    let start = Arc::new(Barrier::new(3));
    thread::scope(|scope| {
        for _ in 0..2 {
            let start = start.clone();
            scope.spawn(move || {
                start.wait();
                for _ in 0..num_ops {
                    let private = PrivateCollector::new();
                    thread::scope(|inner| {
                        inner.spawn(|| unsafe {
                            private.collect_owned(Owned::new(42_usize), &Guard::new());
                        });
                    });
                    drop(private);
                    thread::yield_now();
                }
            });
        }
        start.wait();
        for _ in 0..num_ops * 8 {
            Guard::new().accelerate();
            thread::yield_now();
        }
    });
}

#[test]
fn atomic_shared_parallel() {
    let atomic_shared: Shared<AtomicShared<String>> =
        Shared::new(AtomicShared::new(String::from("How are you?")));
    let mut threads = Vec::new();
    let concurrency = if cfg!(miri) { 4 } else { 16 };
    for _ in 0..concurrency {
        let atomic_shared = atomic_shared.clone();
        threads.push(thread::spawn(move || {
            for _ in 0..concurrency {
                let guard = Guard::new();
                let mut ptr = (*atomic_shared).load(Acquire, &guard);
                assert!(ptr.tag() == Tag::None || ptr.tag() == Tag::Second);
                if let Some(str_ref) = ptr.as_ref() {
                    assert!(str_ref == "How are you?" || str_ref == "How can I help you?");
                }
                let converted: Result<Shared<String>, _> = Shared::try_from(ptr);
                if let Ok(shared) = converted {
                    assert!(*shared == "How are you?" || *shared == "How can I help you?");
                }
                while let Err((passed, current)) = atomic_shared.compare_exchange(
                    ptr,
                    (
                        Some(Shared::new(String::from("How can I help you?"))),
                        Tag::Second,
                    ),
                    AcqRel,
                    Acquire,
                    &guard,
                ) {
                    if let Some(shared) = passed {
                        assert_eq!(*shared, "How can I help you?");
                    }
                    ptr = current;
                    if let Some(str_ref) = ptr.as_ref() {
                        assert!(str_ref == "How are you?" || str_ref == "How can I help you?");
                    }
                    assert!(ptr.tag() == Tag::None || ptr.tag() == Tag::Second);
                }

                atomic_shared.update_tag_if(Tag::None, |_| true, Relaxed, Relaxed, &guard);
                drop(guard);

                let guard = Guard::new();
                ptr = (*atomic_shared).load(Acquire, &guard);
                assert!(ptr.tag() == Tag::None || ptr.tag() == Tag::Second);
                if let Some(str_ref) = ptr.as_ref() {
                    assert!(str_ref == "How are you?" || str_ref == "How can I help you?");
                }
                drop(guard);

                let (old, _) = atomic_shared.swap(
                    (Some(Shared::new(String::from("How are you?"))), Tag::Second),
                    AcqRel,
                );
                if let Some(shared) = old {
                    assert!(*shared == "How are you?" || *shared == "How can I help you?");
                }
            }
        }));
    }
    for t in threads {
        assert!(t.join().is_ok());
    }
}

#[test]
fn atomic_shared_clone() {
    let atomic_shared: Shared<AtomicShared<String>> =
        Shared::new(AtomicShared::new(String::from("How are you?")));
    let mut threads = Vec::new();
    for t in 0..4 {
        let atomic_shared = atomic_shared.clone();
        threads.push(thread::spawn(move || {
            let num_iter = if cfg!(miri) { 16 } else { 256 };
            for i in 0..num_iter {
                if t == 0 {
                    let tag = if i % 3 == 0 {
                        Tag::First
                    } else if i % 2 == 0 {
                        Tag::Second
                    } else {
                        Tag::None
                    };
                    let (old, _) = atomic_shared.swap(
                        (Some(Shared::new(String::from("How are you?"))), tag),
                        Release,
                    );
                    assert!(old.is_some());
                    if let Some(shared) = old {
                        assert_eq!(*shared, "How are you?");
                    }
                } else {
                    let (shared_clone, _) = (*atomic_shared)
                        .clone(Acquire, &Guard::new())
                        .swap((None, Tag::First), Release);
                    assert!(shared_clone.is_some());
                    if let Some(shared) = shared_clone {
                        assert_eq!(*shared, "How are you?");
                    }
                    let shared_clone = atomic_shared.get_shared(Acquire, &Guard::new());
                    assert!(shared_clone.is_some());
                    if let Some(shared) = shared_clone {
                        assert_eq!(*shared, "How are you?");
                    }
                }
            }
        }));
    }
    for t in threads {
        assert!(t.join().is_ok());
    }
}

#[test]
fn bag_iter_mut_retained() {
    fn check<const ARRAY_LEN: usize>() {
        let mut bag = Bag::<usize, ARRAY_LEN>::new();
        for value in 0..ARRAY_LEN + 3 {
            bag.push(value);
        }
        let mut iter = bag.iter_mut();
        let first = iter.next().unwrap();
        let second = iter.next().unwrap();
        let second_value = *second;
        *first += 10;
        *second += 20;
        let remaining: Vec<_> = iter.collect();
        *first += 10;
        for value in remaining {
            *value += 30;
        }
        assert_eq!(*first, 20);
        assert_eq!(*second, second_value + 20);
    }

    check::<1>();
    check::<4>();
    check::<{ usize::BITS as usize / 2 }>();
}

#[test]
fn bag_capacity_boundaries() {
    fn check<const ARRAY_LEN: usize>() {
        let bag = Bag::<usize, ARRAY_LEN>::new();
        for value in 0..ARRAY_LEN {
            assert!(bag.try_push(value).is_ok());
        }
        assert_eq!(bag.try_push(ARRAY_LEN), Err(ARRAY_LEN));
        bag.push(ARRAY_LEN);
        assert_eq!(bag.len(), ARRAY_LEN + 1);
        assert_eq!(
            bag.pop_all(0, |sum, value| sum + value),
            ARRAY_LEN * (ARRAY_LEN + 1) / 2
        );
        assert!(bag.is_empty());
        assert!(bag.try_push(42).is_ok());
        assert_eq!(bag.pop(), Some(42));
    }

    check::<1>();
    check::<{ usize::BITS as usize / 2 }>();
}

struct BagDropCount<const PANIC_ON_DROP: bool>(usize, Arc<Vec<AtomicUsize>>);
impl<const PANIC_ON_DROP: bool> Drop for BagDropCount<PANIC_ON_DROP> {
    fn drop(&mut self) {
        assert_eq!(self.1[self.0].fetch_add(1, Relaxed), 0);
        assert!(!PANIC_ON_DROP, "value destructor");
    }
}

#[test]
fn bag_pop_all_panic() {
    fn check<const ARRAY_LEN: usize>(num_values: usize) {
        for panic_at in 1..=num_values {
            let counts = Arc::new(
                (0..num_values)
                    .map(|_| AtomicUsize::new(0))
                    .collect::<Vec<_>>(),
            );
            let bag = Bag::<BagDropCount<false>, ARRAY_LEN>::new();
            for id in 0..num_values {
                bag.push(BagDropCount(id, counts.clone()));
            }

            let mut consumed = 0;
            let result = catch_unwind(AssertUnwindSafe(|| {
                bag.pop_all((), |(), value| {
                    consumed += 1;
                    drop(value);
                    assert_ne!(consumed, panic_at, "fold panic");
                });
            }));
            assert!(result.is_err());
            assert_eq!(consumed, panic_at);
            if num_values <= ARRAY_LEN {
                assert_eq!(bag.len(), num_values - panic_at);
                assert_eq!(bag.pop_all(0, |count, _| count + 1), num_values - panic_at);
                assert!(bag.is_empty());
            }
            drop(bag);
            assert!(counts.iter().all(|count| count.load(Relaxed) == 1));
        }
    }

    check::<1>(1);
    check::<1>(3);
    check::<4>(4);
    check::<4>(12);
    check::<{ usize::BITS as usize / 2 }>(usize::BITS as usize / 2);
}

#[test]
fn bag_drop_panic() {
    fn check<const ARRAY_LEN: usize>() {
        for drain_first in [false, true] {
            let counts = Arc::new((0..4).map(|_| AtomicUsize::new(0)).collect::<Vec<_>>());
            let bag = Bag::<BagDropCount<true>, ARRAY_LEN>::new();
            for id in 0..4 {
                bag.push(BagDropCount(id, counts.clone()));
            }
            if drain_first {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        bag.pop_all((), |(), value| drop(value));
                    }))
                    .is_err()
                );
            }
            assert!(catch_unwind(AssertUnwindSafe(|| drop(bag))).is_ok());
            assert!(counts.iter().all(|count| count.load(Relaxed) == 1));
        }
    }

    check::<1>();
    check::<4>();
}

#[test]
fn bag_pop_all_panic_reentrant() {
    let bag = Bag::<usize, 8>::new();
    for value in 0..4 {
        bag.push(value);
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bag.pop_all((), |(), value| {
            assert_eq!(value, 0);
            assert!(bag.try_push(99).is_ok());
            assert_eq!(bag.pop(), Some(99));
            assert!(bag.try_push(100).is_ok());
            panic!("fold panic");
        });
    }));
    assert!(result.is_err());
    assert_eq!(bag.len(), 4);
    assert_eq!(bag.pop_all(0, |sum, value| sum + value), 106);
    assert!(bag.is_empty());
    assert!(bag.try_push(42).is_ok());
    assert_eq!(bag.pop(), Some(42));
}

#[test]
fn bag_reclaim() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    for workload_size in [2, 18, 32, 40, 120] {
        let mut bag: Bag<R> = Bag::default();
        for _ in 0..workload_size {
            bag.push(R::new(&INST_CNT, 0, 0));
        }
        assert_eq!(INST_CNT.load(Relaxed), workload_size);
        assert_eq!(bag.iter_mut().count(), workload_size);
        bag.iter_mut().for_each(|e| {
            *e = R::new(&INST_CNT, 0, 0);
        });

        for _ in 0..workload_size / 2 {
            bag.pop();
        }
        assert_eq!(INST_CNT.load(Relaxed), workload_size / 2);
        drop(bag);
        assert_eq!(INST_CNT.load(Relaxed), 0);
    }
}

#[test]
fn bag_iteration() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    for workload_size in [2, 16, 18, 32, 40, 120] {
        for consume in [false, true] {
            let mut bag = (0..workload_size)
                .map(|_| R::new(&INST_CNT, 0, 0))
                .collect::<Bag<R>>();
            assert_eq!(INST_CNT.load(Relaxed), workload_size);
            assert_eq!(bag.len(), workload_size);
            assert_eq!(bag.iter_mut().count(), workload_size);

            for value in &mut bag {
                assert_eq!(value.0.load(Relaxed), INST_CNT.load(Relaxed));
            }
            assert_eq!(INST_CNT.load(Relaxed), workload_size);

            if consume {
                for value in bag {
                    assert_eq!(value.0.load(Relaxed), INST_CNT.load(Relaxed));
                }
            } else {
                drop(bag);
            }
            assert_eq!(INST_CNT.load(Relaxed), 0);
        }
    }
}

#[test]
fn bag_mpmc() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 6 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 8 } else { 64 };
    for _ in 0..4 {
        let bag_default: Arc<Bag<R>> = Arc::new(Bag::default());
        let bag_half: Arc<Bag<R, 15>> = Arc::new(Bag::new());
        for _ in 0..workload_size {
            let mut threads = Vec::with_capacity(NUM_THREADS);
            let barrier = Arc::new(Barrier::new(NUM_THREADS));
            for _ in 0..NUM_THREADS {
                let barrier = barrier.clone();
                let bag32 = bag_default.clone();
                let bag_half = bag_half.clone();
                threads.push(thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..4 {
                        for _ in 0..workload_size {
                            bag32.push(R::new(&INST_CNT, 0, 0));
                            bag_half.push(R::new(&INST_CNT, 0, 0));
                        }
                        for _ in 0..workload_size {
                            while bag32.pop().is_none() {
                                Guard::new().accelerate();
                                thread::yield_now();
                            }
                            while bag_half.pop().is_none() {
                                Guard::new().accelerate();
                                thread::yield_now();
                            }
                        }
                    }
                }));
            }

            for thread in threads {
                assert!(thread.join().is_ok());
            }
            assert!(bag_default.pop().is_none());
            assert!(bag_default.is_empty());
            assert!(bag_half.pop().is_none());
            assert!(bag_half.is_empty());
        }
        assert_eq!(INST_CNT.load(Relaxed), 0);
    }
}

#[test]
fn bag_mpsc() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 6 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let bag32: Arc<Bag<R>> = Arc::new(Bag::default());
    let bag7: Arc<Bag<R, 7>> = Arc::new(Bag::new());
    for _ in 0..16 {
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for thread_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let bag32 = bag32.clone();
            let bag7 = bag7.clone();
            threads.push(thread::spawn(move || {
                barrier.wait();
                let mut cnt = 0;
                while thread_id == 0 && cnt < workload_size * (NUM_THREADS - 1) * 2 {
                    cnt += bag32.pop_all(0, |a, _| a + 1);
                    cnt += bag7.pop_all(0, |a, _| a + 1);
                    thread::yield_now();
                }
                if thread_id != 0 {
                    for _ in 0..workload_size {
                        bag32.push(R::new(&INST_CNT, 0, 0));
                        bag7.push(R::new(&INST_CNT, 0, 0));
                    }
                    for _ in 0..workload_size / 16 {
                        if bag32.pop().is_some() {
                            bag32.push(R::new(&INST_CNT, 0, 0));
                        }
                        if bag7.pop().is_some() {
                            bag7.push(R::new(&INST_CNT, 0, 0));
                        }
                    }
                }
            }));
        }

        for thread in threads {
            assert!(thread.join().is_ok());
        }
        assert!(bag32.pop().is_none());
        assert!(bag32.is_empty());
        assert!(bag7.pop().is_none());
        assert!(bag7.is_empty());
    }
    assert_eq!(INST_CNT.load(Relaxed), 0);
}

#[test]
fn queue_push_tagged_tail() {
    for prefix in [false, true] {
        for tag in [Tag::None, Tag::First, Tag::Second, Tag::Both] {
            let queue = Queue::new();
            if prefix {
                queue.push(0);
            }
            let tail = queue.push(1);
            let guard = Guard::new();
            assert!(
                tail.link_ref()
                    .update_tag_if(tag, |_| true, Relaxed, Relaxed, &guard)
            );
            let deleted = matches!(tag, Tag::Second | Tag::Both);
            let mut calls = 0;
            assert!(
                queue
                    .push_if(2, |entry| {
                        calls += 1;
                        assert!(calls < 4, "insertion revisited an unchanged tail");
                        assert_eq!(
                            entry.map(|entry| **entry),
                            if deleted {
                                if prefix { Some(0) } else { None }
                            } else {
                                Some(1)
                            }
                        );
                        true
                    })
                    .is_ok()
            );
            if tag == Tag::First {
                assert!(tail.is_marked(Relaxed), "append discarded the tail's mark");
            }
            queue.push(3);
            if prefix {
                assert_eq!(queue.pop().map(|entry| **entry), Some(0));
            }
            if !deleted {
                assert_eq!(queue.pop().map(|entry| **entry), Some(1));
            }
            assert_eq!(queue.pop().map(|entry| **entry), Some(2));
            assert_eq!(queue.pop().map(|entry| **entry), Some(3));
            assert!(queue.pop().is_none());
        }
    }
}

#[test]
fn queue_find_newest() {
    for length in [1, 3, 70] {
        let queue = Queue::new();
        queue.push(0);
        let predecessor = queue.push(1);
        assert!(predecessor.mark(Relaxed));
        let deleted: Vec<_> = (0..length).map(|value| queue.push(value + 2)).collect();
        for entry in &deleted {
            assert!(entry.delete_self(Relaxed));
        }
        // Rejected pushes still perform tail lookup and cleanup without inserting a value.
        for _ in 0..3 {
            let mut calls = 0;
            assert_eq!(
                queue
                    .push_if(99, |entry| {
                        calls += 1;
                        assert!(std::ptr::eq(entry.unwrap(), predecessor.as_ptr()));
                        false
                    })
                    .unwrap_err(),
                99
            );
            assert_eq!(calls, 1);
            let guard = Guard::new();
            // Inspect the raw forward link: next_ptr would perform cleanup itself.
            assert!(predecessor.link_ref().load(Acquire, &guard).is_null());
            assert!(predecessor.is_marked(Relaxed));
        }
        queue.push(100);
        for value in [0, 1, 100] {
            assert_eq!(queue.pop().map(|entry| **entry), Some(value));
        }
        assert!(queue.pop().is_none());
    }
}

#[test]
fn queue_push_if_empty() {
    let queue = Queue::new();
    let entry = queue.push(1);
    assert!(entry.delete_self(Relaxed));
    assert!(queue.push_if(2, |entry| entry.is_none()).is_ok());
    assert_eq!(queue.pop().map(|entry| **entry), Some(2));
    assert!(queue.is_empty());
}

#[test]
fn queue_clone() {
    let queue = Queue::default();
    queue.push(37);
    queue.push(3);
    queue.push(1);

    let queue_clone = queue.clone();
    for queue in [queue, queue_clone] {
        for value in [37, 3, 1] {
            assert_eq!(queue.pop().map(|entry| **entry), Some(value));
        }
        assert!(queue.pop().is_none());
    }
}

#[test]
fn linked_list_traversal() {
    #[derive(Default)]
    struct Node(AtomicShared<Node>, usize);
    impl LinkedList for Node {
        fn link_ref(&self) -> &AtomicShared<Self> {
            &self.0
        }
    }

    for length in [1, 3, 70] {
        for tag in [Tag::None, Tag::First, Tag::Second, Tag::Both] {
            let guard = Guard::new();
            let head = Node::default();
            let tail = Shared::new(Node(AtomicShared::null(), length));
            assert!(head.push_back(tail.clone(), false, Relaxed, &guard).is_ok());
            let entries: Vec<_> = (0..length)
                .rev()
                .map(|value| {
                    let entry = Shared::new(Node(AtomicShared::null(), value));
                    assert!(
                        head.push_back(entry.clone(), false, Relaxed, &guard)
                            .is_ok()
                    );
                    entry
                })
                .collect();
            for entry in &entries {
                assert!(
                    entry
                        .link_ref()
                        .update_tag_if(tag, |_| true, Relaxed, Relaxed, &guard)
                );
                assert_eq!(
                    entry.is_deleted(Relaxed),
                    matches!(tag, Tag::Second | Tag::Both)
                );
            }
            assert!(head.mark(Relaxed));
            let expected = if matches!(tag, Tag::Second | Tag::Both) {
                length
            } else {
                0
            };
            assert_eq!(head.next_ptr(Relaxed, &guard).as_ref().unwrap().1, expected);
            assert_eq!(head.next_shared(Relaxed, &guard).unwrap().1, expected);
            assert!(head.is_marked(Relaxed));
            assert!(tail.delete_self(Relaxed));
            if matches!(tag, Tag::Second | Tag::Both) {
                assert!(head.next_ptr(Relaxed, &guard).is_null());
                assert!(head.next_shared(Relaxed, &guard).is_none());
                assert!(head.is_marked(Relaxed));
            }
        }
    }
}

#[test]
fn queue_from_iter() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    let workload_size = 16;
    let queue = (0..workload_size)
        .map(|i| R::new(&INST_CNT, i, i))
        .collect::<Queue<R>>();
    assert_eq!(queue.len(), workload_size);
    drop(queue);

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn queue_iter_push_pop() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 4 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let queue: Arc<Queue<R>> = Arc::new(Queue::default());
    for _ in 0..4 {
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for task_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let queue = queue.clone();
            threads.push(thread::spawn(move || {
                if task_id == 0 {
                    for seq in 0..workload_size {
                        if seq == workload_size / 2 {
                            barrier.wait();
                        }
                        assert_eq!(queue.push(R::new(&INST_CNT, task_id, seq)).2, seq);
                    }
                    let mut last = 0;
                    while let Some(popped) = queue.pop() {
                        let current = popped.1;
                        assert!(last == 0 || last + 1 == current);
                        last = current;
                    }
                } else {
                    let mut last = 0;

                    barrier.wait();
                    let guard = Guard::new();
                    let iter = queue.iter(&guard);
                    for current in iter {
                        let current = current.1;
                        assert!(current == 0 || last + 1 == current);
                        last = current;
                    }
                }
            }));
        }

        for thread in threads {
            assert!(thread.join().is_ok());
        }
    }
    assert!(queue.is_empty());

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn queue_mpmc() {
    const NUM_THREADS: usize = if cfg!(miri) { 3 } else { 6 };
    const NUM_PRODUCERS: usize = NUM_THREADS / 2;
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let queue: Arc<Queue<R>> = Arc::new(Queue::default());
    for _ in 0..4 {
        let num_popped: Arc<AtomicUsize> = Arc::new(AtomicUsize::default());
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for thread_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let queue = queue.clone();
            let num_popped = num_popped.clone();
            threads.push(thread::spawn(move || {
                barrier.wait();
                if thread_id < NUM_PRODUCERS {
                    for seq in 1..=workload_size {
                        assert_eq!(queue.push(R::new(&INST_CNT, thread_id, seq)).2, seq);
                    }
                } else {
                    let mut popped_acc: [usize; NUM_PRODUCERS] = Default::default();
                    loop {
                        let mut cnt = 0;
                        while let Some(popped) = queue.pop() {
                            cnt += 1;
                            assert!(popped_acc[popped.1] < popped.2);
                            popped_acc[popped.1] = popped.2;
                        }
                        if num_popped.fetch_add(cnt, Relaxed) + cnt == workload_size * NUM_PRODUCERS
                        {
                            break;
                        }
                        thread::yield_now();
                    }
                }
            }));
        }

        for thread in threads {
            assert!(thread.join().is_ok());
        }
    }
    assert!(queue.is_empty());

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn stack_clone() {
    let stack = Stack::default();
    stack.push(37);
    stack.push(3);
    stack.push(1);

    let stack_clone = stack.clone();
    for stack in [stack, stack_clone] {
        for value in [1, 3, 37] {
            assert_eq!(stack.pop().map(|entry| **entry), Some(value));
        }
        assert!(stack.pop().is_none());
    }
}

#[test]
fn stack_from_iter() {
    let workload_size = 16;
    let stack = (0..workload_size).collect::<Stack<usize>>();
    assert_eq!(stack.len(), workload_size);
    for i in (0..workload_size).rev() {
        assert_eq!(stack.pop().map(|e| **e), Some(i));
    }
}

#[test]
fn stack_iterator() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 12 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let stack: Arc<Stack<R>> = Arc::new(Stack::default());
    for _ in 0..4 {
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for task_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let stack = stack.clone();
            threads.push(thread::spawn(move || {
                if task_id == 0 {
                    for seq in 0..workload_size {
                        if seq == workload_size / 2 {
                            barrier.wait();
                        }
                        assert_eq!(stack.push(R::new(&INST_CNT, task_id, seq)).2, seq);
                    }
                    let mut last = workload_size;
                    while let Some(popped) = stack.pop() {
                        let current = popped.2;
                        assert_eq!(current + 1, last);
                        last = current;
                    }
                } else {
                    let mut last = workload_size;

                    barrier.wait();
                    let guard = Guard::new();
                    let iter = stack.iter(&guard);
                    for current in iter {
                        let current = current.2;
                        assert!(last == workload_size || last > current);
                        last = current;
                    }
                }
            }));
        }

        for t in threads {
            assert!(t.join().is_ok());
        }
    }
    assert!(stack.is_empty());

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn stack_mpmc() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 12 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let stack: Arc<Stack<R>> = Arc::new(Stack::default());
    for _ in 0..4 {
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for thread_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let stack = stack.clone();
            threads.push(thread::spawn(move || {
                barrier.wait();
                for seq in 0..workload_size {
                    assert_eq!(stack.push(R::new(&INST_CNT, thread_id, seq)).2, seq);
                }
                let mut last_popped = usize::MAX;
                let mut cnt = 0;
                while cnt < workload_size {
                    while let Ok(Some(popped)) = stack.pop_if(|e| e.1 == thread_id) {
                        assert_eq!(popped.1, thread_id);
                        assert!(last_popped > popped.2);
                        last_popped = popped.2;
                        cnt += 1;
                    }
                    thread::yield_now();
                }
            }));
        }

        for t in threads {
            assert!(t.join().is_ok());
        }
    }
    assert!(stack.is_empty());

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn stack_mpsc() {
    const NUM_THREADS: usize = if cfg!(miri) { 2 } else { 12 };
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    let workload_size = if cfg!(miri) { 16 } else { 256 };
    let stack: Arc<Stack<R>> = Arc::new(Stack::default());
    for _ in 0..4 {
        let mut threads = Vec::with_capacity(NUM_THREADS);
        let barrier = Arc::new(Barrier::new(NUM_THREADS));
        for thread_id in 0..NUM_THREADS {
            let barrier = barrier.clone();
            let stack = stack.clone();
            threads.push(thread::spawn(move || {
                barrier.wait();
                let mut cnt = 0;
                while thread_id == 0 && cnt < workload_size * (NUM_THREADS - 1) {
                    let popped = stack.pop_all();
                    while let Some(e) = popped.pop() {
                        assert_ne!(e.1, 0);
                        cnt += 1;
                    }
                    thread::yield_now();
                }
                if thread_id != 0 {
                    for seq in 0..workload_size {
                        assert_eq!(stack.push(R::new(&INST_CNT, thread_id, seq)).2, seq);
                    }
                    for seq in 0..workload_size / 16 {
                        if stack.pop().is_some() {
                            assert_eq!(stack.push(R::new(&INST_CNT, thread_id, seq)).2, seq);
                        }
                    }
                }
            }));
        }

        for t in threads {
            assert!(t.join().is_ok());
        }
    }
    assert!(stack.is_empty());

    while INST_CNT.load(Relaxed) != 0 {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

/// Updates the global epoch, unless there is a [`Guard`] in an older epoch.
fn advance_epoch() {
    let epoch = Guard::new().epoch();
    for _ in 0..8 {
        if Guard::new().epoch() == epoch {
            Guard::new().accelerate();
        }
    }
}

#[test]
fn epoch_synchronization() {
    // `Guard::epoch` is used to decide if a value can be dropped.
    //
    // - T1: a guard in epoch 0.
    // - T2: epoch: 0 -> 1 -> a guard in epoch 1 -> load the pointer.
    // - T1: remove the pointer in epoch 0 -> epoch: 1 -> 2 -> a guard in epoch 2.
    // - T2: read the value -> drop the guard -> epoch: 2 -> 3.
    // - T1: load epoch 3 -> fence -> drop the value.
    let mut value = [1, 2, 3];
    let ptr = AtomicPtr::new(&raw mut value);
    // `Relaxed`: the threads must only be synchronized by the guards.
    let step = AtomicUsize::new(0);
    let wait = |target| {
        while step.load(Relaxed) < target {
            thread::yield_now();
        }
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let guard = Guard::new();
            let removed = guard.epoch();
            step.store(1, Relaxed);
            wait(2);
            let value = ptr.swap(null_mut(), Relaxed);
            drop(guard);
            advance_epoch();
            let guard = Guard::new();
            step.store(3, Relaxed);
            wait(4);
            if (0..16).any(|_| guard.epoch() == removed.next_generation()) {
                fence(Acquire); // `epoch()` does not synchronize.
                unsafe { *value = [0; 3] };
            }
        });
        wait(1);
        advance_epoch();
        let guard = Guard::new();
        let value = ptr.load(Relaxed);
        step.store(2, Relaxed);
        wait(3);
        assert_eq!(unsafe { *value }, [1, 2, 3]);
        drop(guard);
        advance_epoch();
        step.store(4, Relaxed);
    });
}

#[test]
fn send_guard_synchronization() {
    // `SendGuard` takes over from another guard while the epoch is being updated.
    //
    // - T1: a guard in epoch 0.
    // - T3: epoch: 0 -> 1.
    // - T2: a guard in epoch 1 -> load the value.
    // - T1: retire the value in epoch 0 -> a guard in epoch 1.
    // - T3: epoch: 1 -> 2.
    // - T1: a guard in epoch 2.
    // - T3: scan, there is no global guard.
    // - T2: `SendGuard` -> drop the first guard -> read the value -> drop `SendGuard`.
    // - T3: T2 is inactive, there is no global guard again -> epoch: 2 -> 3.
    // - T1: a guard in epoch 3 -> free the value -> data race if it is not synchronized with T3.
    for _ in 0..16 {
        let value = AtomicOwned::new([1, 2, 3]);
        let step = AtomicUsize::new(0);
        let wait = |target| {
            while step.load(Relaxed) < target {
                thread::yield_now();
            }
        };
        let guards = || (0..4).for_each(|_| drop(Guard::new()));
        thread::scope(|scope| {
            scope.spawn(|| {
                guards();
                step.store(1, Relaxed);
                wait(3);
                drop(value.swap((None, Tag::None), AcqRel));
                guards();
                step.store(4, Relaxed);
                wait(5);
                guards();
                step.store(6, Relaxed);
                wait(8);
                guards();
            });
            scope.spawn(|| {
                wait(2);
                let guard = Guard::new();
                let ptr = value.load(Acquire, &guard).as_ptr();
                step.store(3, Relaxed);
                wait(7);
                let send_guard = SendGuard::new();
                drop(guard);
                let value = unsafe { *ptr };
                drop(send_guard);
                step.store(8, Relaxed);
                assert_eq!(value, [1, 2, 3]);
            });
            wait(1);
            advance_epoch();
            step.store(2, Relaxed);
            wait(4);
            advance_epoch();
            step.store(5, Relaxed);
            wait(6);
            let guard = Guard::new();
            guard.accelerate();
            step.store(7, Relaxed);
            drop(guard);
        });
    }
}
