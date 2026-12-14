use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;
use std::{thread, time::Instant};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use sdd::{Guard, Owned, PrivateCollector};

fn guard_accelerate(c: &mut Criterion) {
    // The outer guard keeps acceleration from triggering a full scan.
    let _guard = Guard::new();
    c.bench_function("EBR: accelerate", |b| {
        b.iter(|| {
            let guard = Guard::new();
            guard.accelerate();
        })
    });
}

fn guard_single(c: &mut Criterion) {
    c.bench_function("EBR: guard", |b| {
        b.iter(|| {
            let _guard = Guard::new();
        })
    });
}

fn guard_superposed(c: &mut Criterion) {
    let _guard = Guard::new();
    c.bench_function("EBR: superposed guard", |b| {
        b.iter(|| {
            let _guard = Guard::new();
        })
    });
}

fn guard_traversal_8(c: &mut Criterion) {
    c.bench_function("EBR: traverse 16 collectors", |b| {
        b.iter_custom(|n| test_traverse(16, n))
    });
}

fn guard_traversal_64(c: &mut Criterion) {
    c.bench_function("EBR: traverse 256 collectors", |b| {
        b.iter_custom(|n| test_traverse(256, n))
    });
}

fn collector_parallel_scan(c: &mut Criterion) {
    let mut workers = Vec::new();
    let mut senders = Vec::new();
    for _ in 0..12 {
        let (sender, receiver) = mpsc::channel::<(u64, Arc<Barrier>)>();
        senders.push(sender);
        workers.push(thread::spawn(move || {
            while let Ok((n, barrier)) = receiver.recv() {
                barrier.wait();
                for _ in 0..n {
                    let guard = Guard::new();
                    guard.set_has_garbage();
                    drop(guard);
                    for _ in 0..16 {
                        drop(Guard::new());
                    }
                }
                barrier.wait();
            }
        }));
    }

    let mut group = c.benchmark_group("Collector: parallel scan");
    for concurrency in [1, 2, 4, 8] {
        group.throughput(Throughput::Elements(concurrency as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(concurrency),
            &concurrency,
            |b, &concurrency| {
                b.iter_custom(|n| {
                    let barrier = Arc::new(Barrier::new(concurrency + 1));
                    for sender in &senders[..concurrency] {
                        sender.send((n, barrier.clone())).unwrap();
                    }
                    barrier.wait();
                    let start = Instant::now();
                    barrier.wait();
                    start.elapsed()
                })
            },
        );
    }
    group.finish();
    drop(senders);
    for worker in workers {
        worker.join().unwrap();
    }
}

fn private_collector_push(c: &mut Criterion) {
    let private_collector = PrivateCollector::new();
    unsafe {
        private_collector.collect_owned(Owned::new(()), &Guard::new());
    }
    c.bench_function("PrivateCollector: push", |b| {
        b.iter_custom(|n| {
            let mut owned_vec = Vec::with_capacity(n as usize);
            for _ in 0..n {
                owned_vec.push(Owned::new(()));
            }
            let guard = Guard::new();
            // Time publication only; allocation and reclamation are outside this interval.
            let start = Instant::now();
            while let Some(owned) = owned_vec.pop() {
                unsafe {
                    private_collector.collect_owned(owned, &guard);
                }
            }
            let elapsed = start.elapsed();
            drop(owned_vec);
            guard.accelerate();
            elapsed
        })
    });
}

fn private_collector_parallel_retire(c: &mut Criterion) {
    let mut workers = Vec::new();
    let mut senders = Vec::new();
    for _ in 0..12 {
        let (sender, receiver) = mpsc::channel::<(u64, Arc<PrivateCollector>, Arc<Barrier>)>();
        senders.push(sender);
        workers.push(thread::spawn(move || {
            while let Ok((n, collector, barrier)) = receiver.recv() {
                barrier.wait();
                for _ in 0..n {
                    let owned = Owned::new(());
                    let guard = Guard::new();
                    unsafe { collector.collect_owned(owned, &guard) };
                }
                drop(collector);
                barrier.wait();
            }
        }));
    }

    let mut group = c.benchmark_group("PrivateCollector: parallel retire");
    for concurrency in [1, 2, 4, 8] {
        group.throughput(Throughput::Elements(concurrency as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(concurrency),
            &concurrency,
            |b, &concurrency| {
                b.iter_custom(|n| {
                    let collector = Arc::new(PrivateCollector::new());
                    let barrier = Arc::new(Barrier::new(concurrency + 1));
                    for sender in &senders[..concurrency] {
                        sender
                            .send((n, collector.clone(), barrier.clone()))
                            .unwrap();
                    }
                    drop(collector);
                    barrier.wait();
                    let start = Instant::now();
                    barrier.wait();
                    start.elapsed()
                })
            },
        );
    }
    group.finish();
    drop(senders);
    for worker in workers {
        worker.join().unwrap();
    }
}

fn private_collector_idle_scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("PrivateCollector: idle scan");
    for count in [0, 16, 256, 1024] {
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, &count| {
            let collectors: Vec<_> = (0..count)
                .map(|_| {
                    let collector = PrivateCollector::new();
                    unsafe { collector.collect_owned(Owned::new(()), &Guard::new()) };
                    collector
                })
                .collect();
            for _ in 0..32 {
                Guard::new().accelerate();
            }
            b.iter(|| Guard::new().accelerate());
            std::hint::black_box(&collectors);
        });
    }
    group.finish();
}

fn test_traverse(n: usize, iter: u64) -> Duration {
    let barrier = Arc::new(Barrier::new(n + 1));
    let mut threads = Vec::with_capacity(n);
    for _ in 0..n {
        let barrier = barrier.clone();
        threads.push(thread::spawn(move || {
            let guard = Guard::new();
            drop(guard);
            // Keep this inactive collector registered throughout the timed scans.
            barrier.wait();
            barrier.wait();
        }));
    }
    let guard = Guard::new();
    drop(guard);
    barrier.wait();

    let start = Instant::now();
    for _ in 0..iter {
        let guard = Guard::new();
        guard.accelerate();
        drop(guard);
    }
    let elapsed = start.elapsed();

    barrier.wait();
    for t in threads {
        assert!(t.join().is_ok());
    }
    for _ in 0..4 {
        let guard = Guard::new();
        guard.accelerate();
    }
    elapsed
}

criterion_group!(
    ebr,
    guard_accelerate,
    guard_single,
    guard_superposed,
    guard_traversal_8,
    guard_traversal_64,
    collector_parallel_scan,
    private_collector_push,
    private_collector_parallel_retire,
    private_collector_idle_scan,
);
criterion_main!(ebr);
