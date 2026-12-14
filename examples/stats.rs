use core::alloc::Layout;

use rimalloc::{Config, Rimalloc, Stats};

fn main() {
    let prev_purge = Config::purge_delay_ms();
    Config::set_purge_delay_ms(prev_purge);

    let layout = Layout::from_size_align(4096, 64).unwrap();
    let block = Rimalloc.allocate_zeroed(layout).expect("allocate");
    let stats = Stats::capture();
    println!(
        "reserved={} committed={} peak_committed={} active_pages={} arenas={}",
        stats.reserved_bytes,
        stats.committed_bytes,
        stats.peak_committed_bytes,
        stats.pages_active,
        stats.arena_count,
    );
    // SAFETY: `block` was allocated with `layout`.
    unsafe { Rimalloc.deallocate(block.cast(), layout) };
    Rimalloc.collect(true);
}
