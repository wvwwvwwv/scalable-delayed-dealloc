use std::alloc::{GlobalAlloc, Layout, System};
use std::any::Any;
use std::panic::{UnwindSafe, catch_unwind};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};
use std::thread::{self, ThreadId};

use sdd::{Guard, Owned, PrivateCollector, Shared};

use crate::SERIALIZER;

struct OOMAllocator;

unsafe impl GlobalAlloc for OOMAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Legacy allocator panic injection violates GlobalAlloc's no-unwind contract.
        // It may abort in debug or release builds rather than simulate recoverable OOM.
        panic_if(|| rand::random::<u32>().is_multiple_of(2 + PANIC_COUNT.load(Relaxed)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn thread_id() -> u64 {
    unsafe { std::mem::transmute::<ThreadId, u64>(thread::current().id()) }
}

#[global_allocator]
static GLOBAL: OOMAllocator = OOMAllocator;

static OOM_TEST: AtomicU64 = const { AtomicU64::new(0) };
static IN_PANIC: AtomicBool = const { AtomicBool::new(false) };
static PANIC_COUNT: AtomicU32 = const { AtomicU32::new(0) };

fn panic_if<F: FnOnce() -> bool>(f: F) {
    if OOM_TEST.load(Acquire) == thread_id() && !IN_PANIC.load(Acquire) {
        IN_PANIC.swap(true, Release);
        if f() {
            IN_PANIC.swap(true, Release);
            PANIC_COUNT.fetch_add(1, Release);
            panic!("Emulation failure");
        } else {
            IN_PANIC.swap(false, Release);
        }
    }
}

pub(crate) struct ExitGuard<F: FnOnce()> {
    drop_callback: Option<F>,
}

impl<F: FnOnce()> ExitGuard<F> {
    #[inline]
    const fn new(drop_callback: F) -> Self {
        Self {
            drop_callback: Some(drop_callback),
        }
    }
}

impl<F: FnOnce()> Drop for ExitGuard<F> {
    fn drop(&mut self) {
        if let Some(f) = self.drop_callback.take() {
            f();
        }
    }
}

struct R(Box<(&'static AtomicUsize, bool)>);
impl R {
    fn new(cnt: &'static AtomicUsize, panic_free_drop: bool) -> R {
        let boxed = Box::new((cnt, panic_free_drop));
        cnt.fetch_add(1, AcqRel);
        R(boxed)
    }
}
impl Clone for R {
    fn clone(&self) -> Self {
        let boxed = Box::new((self.0.0, self.0.1));
        self.0.0.fetch_add(1, AcqRel);
        Self(boxed)
    }
}
impl Drop for R {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, AcqRel);
        panic_if(|| !self.0.1 && rand::random::<u8>().is_multiple_of(11));
    }
}

static INST_CNT: AtomicUsize = AtomicUsize::new(0);

fn test_oom<F: FnOnce() + Send + UnwindSafe>(f: F) -> Result<(), Box<dyn Any + Send>> {
    let result = catch_unwind(|| {
        OOM_TEST.swap(thread_id(), Release);
        let _guard = ExitGuard::new(|| {
            OOM_TEST.swap(0, Release);
        });
        f();
    });
    IN_PANIC.swap(false, Release);
    result
}

fn run_test<F: FnOnce(usize)>(f: F, repeat: usize) {
    PANIC_COUNT.swap(0, Release);
    f(repeat);

    while INST_CNT.load(Acquire) != 0 {
        let _: Result<(), Box<dyn Any + Send>> = catch_unwind(|| {
            OOM_TEST.swap(thread_id(), Release);
            let _guard = ExitGuard::new(|| {
                OOM_TEST.swap(0, Release);
            });
            Guard::new().accelerate();
        });
    }
}

fn ebr(repeat: usize) {
    for _ in 0..repeat {
        let _result: Result<(), Box<dyn Any + Send>> = test_oom(|| {
            Guard::new().accelerate();
            let r = Shared::new(R::new(&INST_CNT, false));
            assert_ne!(INST_CNT.load(Relaxed), 0);
            drop(r);
        });
    }
}

fn private_collector(repeat: usize) {
    for _ in 0..repeat {
        let _result: Result<(), Box<dyn Any + Send>> = test_oom(|| {
            let private_collector = PrivateCollector::new();
            let r = Owned::new(R::new(&INST_CNT, false));
            unsafe {
                private_collector.collect_owned(r, &Guard::new());
            }
            let r = Shared::new(R::new(&INST_CNT, false));
            unsafe {
                assert!(private_collector.collect_shared(r, &Guard::new()));
            }
            assert_ne!(INST_CNT.load(Relaxed), 0);
            drop(private_collector);
        });
    }
}

#[cfg_attr(miri, ignore)]
#[test]
fn oom_ebr_global() {
    let _guard = SERIALIZER.lock().unwrap();
    let repeat = 256;
    run_test(ebr, repeat);
}

#[cfg_attr(miri, ignore)]
#[test]
fn oom_ebr_private() {
    let _guard = SERIALIZER.lock().unwrap();
    let repeat = 512;
    run_test(private_collector, repeat);
}
