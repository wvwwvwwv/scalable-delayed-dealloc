use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst};
use std::sync::{Arc, Mutex};

use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, fence};
use loom::thread::{spawn, yield_now};

use crate::{AtomicOwned, AtomicShared, Guard, Owned, PrivateCollector};

struct A(AtomicBool, Arc<AtomicUsize>);
impl Drop for A {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
        self.1.fetch_add(1, Relaxed);
    }
}

static SERIALIZER: Mutex<()> = Mutex::new(());

/// State of a collector without a guard.
const INACTIVE: u8 = u8::MAX;

#[test]
fn ebr_owned() {
    let _guard = SERIALIZER.lock().unwrap();
    loom::model(|| {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let data_owned = AtomicOwned::new(A(AtomicBool::new(false), drop_count.clone()));

        let guard = Guard::new();
        let ptr = data_owned.load(Relaxed, &guard);

        let thread = spawn(move || {
            let guard = Guard::new();
            guard.accelerate();

            let ptr = data_owned.load(Relaxed, &guard);
            drop(data_owned);

            assert!(!ptr.as_ref().unwrap().0.load(Relaxed));
            drop(guard);

            while drop_count.load(Relaxed) != 1 {
                Guard::new().accelerate();
                yield_now();
            }
        });

        assert!(!ptr.as_ref().unwrap().0.load(Relaxed));
        drop(guard);

        assert!(thread.join().is_ok());
    });
}

#[test]
fn ebr_shared() {
    let _guard = SERIALIZER.lock().unwrap();
    loom::model(|| {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let data_shared = AtomicShared::new(A(AtomicBool::new(false), drop_count.clone()));

        let guard = Guard::new();
        let ptr = data_shared.load(Relaxed, &guard);

        let thread = spawn(move || {
            let data_shared_clone = data_shared.get_shared(Relaxed, &Guard::new()).unwrap();
            drop(data_shared);

            let guard = Guard::new();
            guard.accelerate();

            let ptr = data_shared_clone.get_guarded_ptr(&guard);
            drop(data_shared_clone);

            assert!(!ptr.as_ref().unwrap().0.load(Relaxed));
            drop(guard);

            while drop_count.load(Relaxed) != 1 {
                Guard::new().accelerate();
                yield_now();
            }
        });

        assert!(!ptr.as_ref().unwrap().0.load(Relaxed));
        drop(guard);

        assert!(thread.join().is_ok());
    });
}

#[test]
fn private_collector() {
    let _guard = SERIALIZER.lock().unwrap();
    loom::model(|| {
        let drop_count = Arc::new(AtomicUsize::new(0));
        let data_owned = Owned::new(A(AtomicBool::new(false), drop_count.clone()));

        let thread = spawn(move || {
            let private_collector = PrivateCollector::new();
            unsafe {
                private_collector.collect_owned(data_owned, &Guard::new());
            }
            private_collector
        });

        assert_eq!(drop_count.load(Relaxed), 0);
        let private_collector = thread.join().unwrap();
        drop(private_collector);
        assert_eq!(drop_count.load(Relaxed), 1);
    });
}

#[test]
fn private_scan() {
    loom::model(|| {
        let dirty = Arc::new(AtomicBool::new(false));
        let published = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
        let completed = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
        let writers: Vec<_> = (0..2)
            .map(|index| {
                let dirty = dirty.clone();
                let published = published.clone();
                let completed = completed.clone();
                spawn(move || {
                    published[index].store(true, Relaxed);
                    // Coalescing must retain both publishers' releases, not only the last.
                    dirty.fetch_or(true, Release);
                    completed[index].store(true, Relaxed);
                })
            })
            .collect();
        // Relaxed completion observations intentionally provide no acquire edge for data.
        if completed[0].load(Relaxed) && completed[1].load(Relaxed) && dirty.load(Acquire) {
            assert!(dirty.swap(false, Acquire));
            assert!(published[0].load(Relaxed));
            assert!(published[1].load(Relaxed));
        }
        for writer in writers {
            writer.join().unwrap();
        }
    });
}

#[test]
fn outdated_epoch() {
    loom::model(|| {
        let epoch = Arc::new(AtomicU8::new(1));
        let state = Arc::new(AtomicU8::new(INACTIVE));
        let linked = Arc::new(AtomicBool::new(true));
        let dropped = Arc::new(AtomicBool::new(false));

        let scanner = {
            let epoch = epoch.clone();
            let state = state.clone();
            spawn(move || {
                for known_epoch in 1..3 {
                    fence(SeqCst);
                    let state = state.load(Acquire);
                    if state != INACTIVE && state != known_epoch {
                        return;
                    }
                    fence(SeqCst);
                    epoch.store(known_epoch + 1, Release);
                }
            })
        };
        let collector = {
            let epoch = epoch.clone();
            let linked = linked.clone();
            let dropped = dropped.clone();
            spawn(move || {
                // The value is retired without a guard, and the last guard was in epoch 0.
                linked.swap(false, AcqRel);
                let mut last_epoch = 0;
                let mut rotations = 0;
                for _ in 0..3 {
                    // An epoch loaded before the fence may be outdated: if the bags are rotated for
                    // it, the value can be dropped after 1, 2, and 3, while the reader is in epoch 2.
                    fence(SeqCst);
                    let current = epoch.load(Acquire);
                    if last_epoch != current {
                        last_epoch = current;
                        rotations += 1;
                    }
                    if rotations == 3 {
                        dropped.store(true, Relaxed);
                    }
                }
            })
        };

        state.store(epoch.load(Relaxed), Release);
        fence(SeqCst);
        if linked.load(Acquire) {
            assert!(!dropped.load(Relaxed));
        }
        state.store(INACTIVE, Release);

        scanner.join().unwrap();
        collector.join().unwrap();
    });
}

#[test]
#[allow(clippy::arc_with_non_send_sync)]
fn announced_epoch() {
    loom::model(|| {
        let epoch = Arc::new(AtomicU8::new(2));
        let state = Arc::new(AtomicU8::new(1));
        let value = Arc::new(UnsafeCell::new(()));

        let reader = {
            let state = state.clone();
            let value = value.clone();
            spawn(move || {
                value.with(|_| ());
                state.store(INACTIVE, Release);
                // The scanner may observe the next guard instead of the end of the previous one. The
                // fence of the next guard is omitted: it may come too late.
                state.store(2, Release);
            })
        };
        let scanner = {
            let epoch = epoch.clone();
            spawn(move || {
                if state.load(Acquire) != 1 {
                    epoch.store(3, Release);
                }
            })
        };

        // `Acquire`: the last access of the reader must happen before the value is dropped.
        if epoch.load(Acquire) == 3 {
            value.with_mut(|_| ());
        }

        reader.join().unwrap();
        scanner.join().unwrap();
    });
}

#[test]
fn fallback_link() {
    loom::model(|| {
        let link = Arc::new(AtomicBool::new(false));
        let mark = Arc::new(AtomicBool::new(true));

        let thread = {
            let link = link.clone();
            let mark = mark.clone();
            spawn(move || {
                link.store(true, Release);
                // The mark must be written even if it is already set.
                mark.fetch_or(true, Release);
            })
        };

        // The mark must be cleared before looking for links.
        mark.swap(false, Acquire);
        let collected = link.load(Acquire);

        thread.join().unwrap();
        assert!(collected || mark.load(Relaxed));
    });
}

#[test]
fn backup_links() {
    // `Acquire` on success: the list may have the same head again, but with more links behind it.
    let export = |head: &AtomicUsize| {
        head.fetch_update(Acquire, Acquire, |head| (head != 0).then_some(0))
            .is_ok()
    };
    loom::model(move || {
        let head = Arc::new(AtomicUsize::new(1));
        let next = Arc::new(AtomicUsize::new(0));

        let thread = {
            let head = head.clone();
            let next = next.clone();
            spawn(move || {
                let exported = export(&head);
                if exported {
                    next.store(2, Relaxed);
                    head.store(1, Release);
                }
                exported
            })
        };

        let exported = export(&head);
        let has_next = next.load(Relaxed) == 2;

        let extended = thread.join().unwrap();
        assert!(!exported || has_next == extended);
    });
}
