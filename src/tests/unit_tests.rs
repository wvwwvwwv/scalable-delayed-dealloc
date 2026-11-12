use std::ops::Deref;
use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Barrier};
use std::thread::{self, sleep};
use std::time::Duration;

use crate::collector::Collector;
use crate::link::Link;
use crate::{
    AtomicOwned, AtomicRaw, AtomicShared, Bag, Guard, Owned, PrivateCollector, Ptr, Queue, RawPtr,
    Shared, Stack, Tag, bag,
};

static_assertions::assert_eq_size!(PrivateCollector, [usize; 2]);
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
static_assertions::assert_not_impl_any!(Queue<Rc<String>>: Send, Sync);
static_assertions::assert_impl_all!(Queue<String>: Send, Sync, UnwindSafe);
static_assertions::assert_not_impl_any!(Queue<*const String>: Send, Sync);
static_assertions::assert_not_impl_any!(Stack<Rc<String>>: Send, Sync);
static_assertions::assert_impl_all!(Stack<String>: Send, Sync, UnwindSafe);
static_assertions::assert_not_impl_any!(Stack<*const String>: Send, Sync);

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
fn deferred() {
    static EXECUTED: AtomicBool = AtomicBool::new(false);

    let guard = Guard::new();
    guard.defer_execute(|| EXECUTED.store(true, Relaxed));
    drop(guard);

    while !EXECUTED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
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
fn sendable() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let shared = Shared::new(A(AtomicUsize::new(14), 14, &DESTROYED));
    let owned = Owned::new(A(AtomicUsize::new(15), 15, &DESTROYED));
    let shared_clone = shared.clone();
    let thread = thread::spawn(move || {
        assert_eq!(shared_clone.0.load(Relaxed), shared_clone.1);
        assert_eq!(owned.1, 15);
    });
    assert!(thread.join().is_ok());
    assert_eq!(shared.0.load(Relaxed), shared.1);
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
fn shared_nested() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let nested_shared = Shared::new(Shared::new(A(AtomicUsize::new(10), 10, &DESTROYED)));
    assert!(!DESTROYED.load(Relaxed));
    drop(nested_shared);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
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
fn atomic_shared_creation() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_shared = AtomicShared::new(A(AtomicUsize::new(11), 11, &DESTROYED));
    assert!(!DESTROYED.load(Relaxed));

    let guard = Guard::new();

    let shared = atomic_shared.get_shared(Relaxed, &guard);

    drop(atomic_shared);
    assert!(!DESTROYED.load(Relaxed));

    if let Some(shared) = shared {
        assert_eq!(shared.1, 11);
        assert!(!DESTROYED.load(Relaxed));
    }
    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
    }
}

#[test]
fn atomic_shared_conversion() {
    static DESTROYED: AtomicBool = AtomicBool::new(false);

    let atomic_shared = AtomicShared::new(A(AtomicUsize::new(11), 11, &DESTROYED));
    assert!(!DESTROYED.load(Relaxed));

    let guard = Guard::new();

    let shared = atomic_shared.into_shared(Relaxed);
    assert!(!DESTROYED.load(Relaxed));

    if let Some(shared) = shared {
        assert_eq!(shared.1, 11);
        assert!(!DESTROYED.load(Relaxed));
    }
    drop(guard);

    while !DESTROYED.load(Relaxed) {
        Guard::new().accelerate();
        thread::yield_now();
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
        // Collector catches destructor panics, so report deadline failures without panicking here.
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
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while completed.load(Relaxed) != expected {
        assert!(
            std::time::Instant::now() < deadline,
            "private reclamation did not finish"
        );
        Guard::new().accelerate();
        thread::yield_now();
    }
}

fn check_local_collector_cadence(accelerate: bool) {
    let dropped = Arc::new(AtomicUsize::new(0));
    drop(Owned::new(PrivateDropCount(dropped.clone())));

    // No further retirements: the first successful scan must not mark a nonempty
    // local bag idle or prevent it from rotating on the following guard.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while dropped.load(Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "local reclamation lost its cadence"
        );
        let guard = Guard::new();
        if accelerate {
            guard.accelerate();
        }
        drop(guard);
        thread::yield_now();
    }
    assert_eq!(dropped.load(Relaxed), 1);
}

#[test]
fn local_collector_periodic_cadence() {
    check_local_collector_cadence(false);
}

#[test]
fn local_collector_accelerated_cadence() {
    check_local_collector_cadence(true);
}

#[test]
fn local_collector_cadence_after_private_callback_retirement() {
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
    // The local bag was empty when the successful scan started. Retirement by
    // a private destructor must keep it scheduled after that scan finishes.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while dropped.load(Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "callback retirement lost local cadence"
        );
        drop(Guard::new());
        thread::yield_now();
    }
    assert_eq!(dropped.load(Relaxed), 1);
    drop(collector);
}

#[test]
fn private_collector_arena_first_publication() {
    let collector = Arc::new(PrivateCollector::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(8));
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let collector = collector.clone();
            let dropped = dropped.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let owned = Owned::new(PrivateDropCount(dropped));
                let guard = Guard::new();
                barrier.wait();
                // Concurrent first retirements may acquire multiple candidate states.
                // Only the published winner accepts garbage; losers retire safely.
                unsafe { collector.collect_owned(owned, &guard) };
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    drop(collector);
    assert_eq!(dropped.load(Relaxed), 8);
    for _ in 0..8 {
        Guard::new().accelerate();
    }
}

#[test]
fn private_collector_periodic_cadence() {
    let collector = PrivateCollector::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
    }
    // No explicit acceleration and no further retirements: ordinary guard traffic
    // must continue aging shared queues after the empty local bag resets its cadence.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while dropped.load(Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "private cadence stopped"
        );
        drop(Guard::new());
        thread::yield_now();
    }
    drop(collector);
}

#[test]
fn private_collector_cadence_after_callback_retirement() {
    struct RetireOnDrop {
        created: Arc<std::sync::Mutex<Option<PrivateCollector>>>,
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
    let created = Arc::new(std::sync::Mutex::new(None));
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
    // The new state is absent from the scan's original registry snapshot. Its push
    // must preserve the local retry flag even if that scan reports no remaining work.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while dropped.load(Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "callback retirement lost its cadence"
        );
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
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let worker = {
        let collector = collector.clone();
        let dropped = dropped.clone();
        thread::spawn(move || {
            unsafe {
                collector
                    .collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &Guard::new());
            }
            // An old pinned reader permits at most one advance; subsequent scans fail.
            for _ in 0..512 {
                drop(Guard::new());
            }
            waiting_tx.send(()).unwrap();
            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while dropped.load(Relaxed) == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "blocked scan lost its retry cadence"
                );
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
    // In a standalone run the worker was the only registered thread collector.
    // Its complete cleanup must not leave shared private work permanently unscanned.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while dropped.load(Relaxed) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "thread exit lost private cadence"
        );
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
    // A reader pinned before retirement must prevent periodic reclamation, even if
    // another thread repeatedly attempts to advance the global epoch.
    thread::spawn(|| {
        for _ in 0..512 {
            Guard::new().accelerate();
        }
    })
    .join()
    .unwrap();
    assert_eq!(dropped.load(Relaxed), 0);
    // Publish again through the same old guard after another thread has attempted
    // epoch advancement. Selection must use the guard's current witnessed epoch.
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &guard);
    }
    assert_eq!(dropped.load(Relaxed), 0);
    drop(guard);
    accelerate_until_private_drops(&dropped, 2);
    drop(collector);
}

#[test]
fn private_collector_nested_rotation() {
    let num_entries = if cfg!(miri) { 3 } else { 32 };
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let executed_on = Arc::new(AtomicUsize::new(0));
    let outer = PrivateCollector::new();
    let guard = Guard::new();
    for _ in 0..num_entries {
        unsafe {
            outer.collect_owned(
                nested_private_drop(&guard, &completed, &failed, &executed_on),
                &guard,
            );
        }
    }
    drop(guard);

    // Do not explicitly purge outer: its nested destructors must run from normal bag rotation.
    accelerate_until_private_drops(&completed, num_entries);
    // Any successful scanner may reclaim shared private state, even while its owner lives.
    assert_ne!(executed_on.load(Relaxed), 0);
    assert!(!failed.load(Relaxed));
    drop(outer);
    assert_eq!(completed.load(Relaxed), num_entries);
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
                // Both public collection methods reach PrivateCollector::push. Report failure
                // outside the destructor because Collector catches destructor panics.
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

    // Keep the collector alive: rotation must invoke the destructor, which pushes into the
    // same collector's private bag while reclamation is in progress, without a nested purge.
    accelerate_until_private_drops(&completed, 1);
    assert!(!failed.load(Relaxed));
    drop(collector);
    assert_eq!(dropped.load(Relaxed), 2);
    assert_eq!(completed.load(Relaxed), 1);
}

#[test]
#[ignore = "unsupported cyclic reclamation: the retired object drops its own collecting PrivateCollector"]
fn private_collector_nested_pending() {
    struct DropOwnCollector {
        collector: Option<Arc<PrivateCollector>>,
        dropped: Arc<AtomicUsize>,
        completed: Arc<AtomicBool>,
        failed: Arc<AtomicBool>,
    }
    impl Drop for DropOwnCollector {
        fn drop(&mut self) {
            drop(self.collector.take());
            self.failed.store(self.dropped.load(Relaxed) != 1, Relaxed);
            self.completed.store(true, Relaxed);
        }
    }

    let guard = Guard::new();
    let collector = Arc::new(PrivateCollector::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    unsafe {
        collector.collect_owned(Owned::new(PrivateDropCount(dropped.clone())), &guard);
        // The retired holder owns the last Arc to its own collecting PrivateCollector.
        // Dropping it waits for its own in-flight destruction: explicitly unsupported,
        // regardless of whether the earlier payload has already been destroyed.
        collector.collect_owned(
            Owned::new(DropOwnCollector {
                collector: Some(collector.clone()),
                dropped: dropped.clone(),
                completed: completed.clone(),
                failed: failed.clone(),
            }),
            &guard,
        );
    }
    drop(collector);
    drop(guard);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !completed.load(Relaxed) {
        assert!(
            std::time::Instant::now() < deadline,
            "nested purge did not finish"
        );
        Guard::new().accelerate();
        thread::yield_now();
    }
    assert!(!failed.load(Relaxed));
    assert_eq!(dropped.load(Relaxed), 1);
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
        // Retire the holder BEFORE its inner payload. Retirement order is not a
        // dependency order; nested purge must still be able to claim the payload.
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
    // Close must destroy every entry, regardless of bucket selection or LIFO order.
    drop(collector);
    assert!(dropped.iter().all(|count| count.load(Relaxed) == 1));
    drop(guard);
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
        // Reuse the same four buckets across multiple wraps of the public epoch.
        accelerate_until_private_drops(&dropped, expected);
    }
    drop(collector);
    assert_eq!(dropped.load(Relaxed), rounds);
}

#[test]
fn private_collector_construct_and_drop_in_callback() {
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
            // A callback holding the outer queue mutex must be able to join a scanner.
            thread::spawn(|| Guard::new().accelerate()).join().unwrap();
            self.failed.store(self.dropped.load(Relaxed) != 2, Relaxed);
            self.completed.fetch_add(1, Relaxed);
        }
    }

    // Exercise ordinary bag cleanup, synchronous private close, and private scanning.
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
fn private_collector_nested_clear() {
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let executed_on = Arc::new(AtomicUsize::new(0));
    let guard = Guard::new();
    // Thread-local cleanup destroys a normal retired wrapper; its private state is
    // independent of that collector and must still support synchronous nested drop.
    drop(nested_private_drop(
        &guard,
        &completed,
        &failed,
        &executed_on,
    ));
    assert!(Collector::clear::<false>(Collector::current().as_ptr()));
    assert_eq!(completed.load(Relaxed), 1);
    assert!(!failed.load(Relaxed));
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
    // Pinning the epoch prevents periodic reclamation until after the worker exits.
    // Its retirement queues survive independently of the worker's thread-local collector.
    assert_eq!(completed.load(Relaxed), 0);
    drop(guard);
    accelerate_until_private_drops(&completed, 1);
    assert_ne!(executed_on.load(Relaxed), 0);
    assert!(!failed.load(Relaxed));
    drop(outer);
}

#[test]
fn private_collector_purge_waits_for_rotation() {
    struct BlockingDrop {
        started: std::sync::mpsc::SyncSender<()>,
        finish: std::sync::mpsc::Receiver<()>,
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
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
    let (finish_tx, finish_rx) = std::sync::mpsc::sync_channel(0);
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

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
    let (purged_tx, purged_rx) = std::sync::mpsc::sync_channel(0);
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
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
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
                    // Synchronously close shared retirement state after cross-thread collection.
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

#[test]
fn bag_pop_all_panic() {
    struct CountDrop(usize, Arc<Vec<AtomicUsize>>);
    impl Drop for CountDrop {
        fn drop(&mut self) {
            assert_eq!(self.1[self.0].fetch_add(1, Relaxed), 0);
        }
    }

    fn check<const ARRAY_LEN: usize>(num_values: usize) {
        for panic_at in 1..=num_values {
            let counts = Arc::new(
                (0..num_values)
                    .map(|_| AtomicUsize::new(0))
                    .collect::<Vec<_>>(),
            );
            let bag = Bag::<CountDrop, ARRAY_LEN>::new();
            for id in 0..num_values {
                bag.push(CountDrop(id, counts.clone()));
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
                // Unread primary values must be reachable again, not merely leaked in-place.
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
fn bag_from_iter() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    let workload_size = 16;
    let bag = (0..workload_size)
        .map(|_| R::new(&INST_CNT, 0, 0))
        .collect::<Bag<R>>();
    assert_eq!(bag.len(), workload_size);
    drop(bag);
    assert_eq!(INST_CNT.load(Relaxed), 0);
}

#[test]
fn bag_into_iter() {
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);
    for workload_size in [2, 18, 32, 40, 120] {
        let mut bag: Bag<R> = Bag::default();
        for _ in 0..workload_size {
            bag.push(R::new(&INST_CNT, 0, 0));
        }
        assert_eq!(INST_CNT.load(Relaxed), workload_size);
        assert_eq!(bag.len(), workload_size);
        assert_eq!(bag.iter_mut().count(), workload_size);

        for v in &mut bag {
            assert_eq!(v.0.load(Relaxed), INST_CNT.load(Relaxed));
        }
        assert_eq!(INST_CNT.load(Relaxed), workload_size);

        for v in bag {
            assert_eq!(v.0.load(Relaxed), INST_CNT.load(Relaxed));
        }
        assert_eq!(INST_CNT.load(Relaxed), 0);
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
fn queue_clone() {
    let queue = Queue::default();
    queue.push(37);
    queue.push(3);
    queue.push(1);

    let queue_clone = queue.clone();

    assert_eq!(queue.pop().map(|e| **e), Some(37));
    assert_eq!(queue.pop().map(|e| **e), Some(3));
    assert_eq!(queue.pop().map(|e| **e), Some(1));
    assert!(queue.pop().is_none());

    assert_eq!(queue_clone.pop().map(|e| **e), Some(37));
    assert_eq!(queue_clone.pop().map(|e| **e), Some(3));
    assert_eq!(queue_clone.pop().map(|e| **e), Some(1));
    assert!(queue_clone.pop().is_none());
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
fn queue_pop_all() {
    const NUM_ENTRIES: usize = 256;
    static INST_CNT: AtomicUsize = AtomicUsize::new(0);

    let queue = Queue::default();

    for i in 0..NUM_ENTRIES {
        queue.push(R::new(&INST_CNT, i, i));
    }

    let mut expected = 0;
    while let Some(e) = queue.pop() {
        assert_eq!(e.1, expected);
        expected += 1;
    }
    assert_eq!(expected, NUM_ENTRIES);
    assert!(queue.is_empty());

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

    assert_eq!(stack.pop().map(|e| **e), Some(1));
    assert_eq!(stack.pop().map(|e| **e), Some(3));
    assert_eq!(stack.pop().map(|e| **e), Some(37));
    assert!(stack.pop().is_none());

    assert_eq!(stack_clone.pop().map(|e| **e), Some(1));
    assert_eq!(stack_clone.pop().map(|e| **e), Some(3));
    assert_eq!(stack_clone.pop().map(|e| **e), Some(37));
    assert!(stack_clone.pop().is_none());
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
                    // Consumer.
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
