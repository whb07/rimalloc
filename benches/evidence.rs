//! Evidence benchmarks comparing `Rimalloc::allocate`/`deallocate` and
//! `GlobalAlloc` dispatch. All layouts and pointer-slot scratch storage are
//! created before Criterion starts timing an iteration.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use rimalloc::Rimalloc;

const BATCH: usize = 2048;
const SIZES: &[usize] = &[16, 64, 256, 1024, 4096];

fn allocator_api(c: &mut Criterion) {
    let mut group = c.benchmark_group("evidence/allocator_api");
    group.throughput(Throughput::Elements((BATCH * 2) as u64));
    for &size in SIZES {
        let layout = Layout::from_size_align(size, 8).expect("valid benchmark layout");
        let mut slots: Vec<Option<NonNull<u8>>> = vec![None; BATCH];
        group.bench_with_input(BenchmarkId::from_parameter(size), &layout, |b, &layout| {
            b.iter(|| {
                for slot in &mut slots {
                    *slot = Some(
                        Rimalloc
                            .allocate(layout)
                            .expect("benchmark allocation")
                            .cast(),
                    );
                }
                for slot in &mut slots {
                    if let Some(ptr) = slot.take() {
                        // SAFETY: allocated with `layout` in this iteration.
                        unsafe { Rimalloc.deallocate(ptr, layout) };
                    }
                }
                black_box(&slots);
            });
        });
    }
    group.finish();
}

fn global_alloc_api(c: &mut Criterion) {
    let mut group = c.benchmark_group("evidence/global_alloc");
    group.throughput(Throughput::Elements((BATCH * 2) as u64));
    for &size in SIZES {
        let layout = Layout::from_size_align(size, 8).expect("valid benchmark layout");
        let mut slots = vec![core::ptr::null_mut::<u8>(); BATCH];
        group.bench_with_input(BenchmarkId::from_parameter(size), &layout, |b, &layout| {
            b.iter(|| {
                for slot in &mut slots {
                    // SAFETY: every non-null pointer is freed once below.
                    *slot = unsafe { Rimalloc.alloc(layout) };
                }
                for slot in &mut slots {
                    // SAFETY: the pointer came from `Rimalloc.alloc(layout)`.
                    unsafe { Rimalloc.dealloc(*slot, layout) };
                    *slot = core::ptr::null_mut();
                }
                black_box(&slots);
            });
        });
    }
    group.finish();
}

criterion_group!(evidence_benches, allocator_api, global_alloc_api);
criterion_main!(evidence_benches);
