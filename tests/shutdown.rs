//! This test needs a process of its own: no other thread may have a collector.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
use std::thread;

use sdd::{AtomicOwned, Guard, Owned, SendGuard, Tag};

#[test]
fn shutdown_new_reader() {
    // - T1: shuts down the last collector -> drops `Unlink`.
    // - T2: its first guard -> loads the value.
    // - T1: retires the value -> frees it immediately if it does not observe the guard of T2.
    // - T2: reads the value -> use-after-free.
    static VALUE: AtomicOwned<[usize; 3]> = AtomicOwned::null();
    static STEP: AtomicUsize = AtomicUsize::new(0);

    struct Unlink;
    impl Drop for Unlink {
        fn drop(&mut self) {
            STEP.store(1, Relaxed);
            drop(VALUE.swap((None, Tag::None), AcqRel));
        }
    }

    fn read(guard: &Guard) {
        let ptr = VALUE.load(Acquire, guard);
        (0..32).for_each(|_| thread::yield_now());
        assert!(ptr.as_ref().is_none_or(|value| *value == [1, 2, 3]));
    }

    for round in 0..16 {
        STEP.store(0, Relaxed);
        VALUE.swap((Some(Owned::new([1, 2, 3])), Tag::None), AcqRel);
        thread::scope(|scope| {
            let reader = scope.spawn(|| {
                while STEP.load(Relaxed) == 0 {
                    thread::yield_now();
                }
                if round % 2 == 0 {
                    read(&Guard::new());
                } else {
                    read(&SendGuard::new());
                }
            });
            // `scope` does not wait for the destructors of thread-local variables.
            scope.spawn(|| drop(Owned::new(Unlink))).join().unwrap();
            assert_eq!(STEP.swap(1, Relaxed), 1);
            reader.join().unwrap();
        });
    }
}
