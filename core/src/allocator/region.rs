//! Donated region management and fixed-region page-map carving.
//!
//! Embedders with `P::Memory::OS_ALLOC_AVAILABLE == false` (such as
//! [`FixedRegion`](crate::parts::FixedRegion)) donate RAM regions through
//! [`add_region`]. While setting up a region in fixed-region mode, the page
//! map and its covering submaps are carved directly from the front of the
//! donated region under `REGION_LOCK`.

use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

use crate::allocator::arena::{self, ARENA_SLICE_ALIGN, ARENA_SLICE_SIZE};
use crate::allocator::init;
use crate::allocator::os;
use crate::allocator::page_map;
use crate::internal::atomic::AllocLock;
use crate::pal::{Memory as _, Pal, Tls as _};

/// Serializes `add_region` and guards [`CARVE`].
static REGION_LOCK: AllocLock = AllocLock::new();

/// Carves the page map and covering submaps from the front of a donated region
/// while `add_region` runs on a fixed-region platform.
struct CarveState {
    cursor: AtomicPtr<u8>,
    end: AtomicUsize,
    is_zero: AtomicBool,
    owner: AtomicUsize,
}

impl CarveState {
    const fn new() -> Self {
        Self {
            cursor: AtomicPtr::new(ptr::null_mut()),
            end: AtomicUsize::new(0),
            is_zero: AtomicBool::new(false),
            owner: AtomicUsize::new(0),
        }
    }

    fn enter<P: Pal>(&self, base: NonNull<u8>, end: usize, is_zero: bool) -> CarveScope<'_> {
        self.cursor.store(base.as_ptr(), Ordering::Relaxed);
        self.end.store(end, Ordering::Relaxed);
        self.is_zero.store(is_zero, Ordering::Relaxed);
        self.owner
            .store(P::Tls::thread_id().get(), Ordering::Release);
        CarveScope { state: self }
    }

    fn alloc<P: Pal>(&self, size: usize, align: usize) -> Option<(NonNull<u8>, bool)> {
        if self.owner.load(Ordering::Acquire) != P::Tls::thread_id().get() {
            return None;
        }
        let cursor = self.cursor.load(Ordering::Relaxed);
        let page = os::page_size::<P>().max(1);
        let start = cursor.addr().checked_next_multiple_of(align.max(page))?;
        let end = start.checked_add(size)?;
        if end > self.end.load(Ordering::Relaxed) {
            return None;
        }
        let ptr = NonNull::new(cursor.with_addr(start))?;
        self.cursor.store(cursor.with_addr(end), Ordering::Relaxed);
        Some((ptr, self.is_zero.load(Ordering::Relaxed)))
    }
}

struct CarveScope<'a> {
    state: &'a CarveState,
}

impl CarveScope<'_> {
    fn finish(self) -> usize {
        self.state.cursor.load(Ordering::Relaxed).addr()
    }
}

impl Drop for CarveScope<'_> {
    fn drop(&mut self) {
        self.state.owner.store(0, Ordering::Release);
    }
}

static CARVE: CarveState = CarveState::new();

/// Carves `size` bytes aligned to `align` from the currently active fixed-region
/// donation, if any. Called only when `!P::Memory::OS_ALLOC_AVAILABLE`.
#[inline]
pub(crate) fn carve_alloc<P: Pal>(size: usize, align: usize) -> Option<(NonNull<u8>, bool)> {
    CARVE.alloc::<P>(size, align)
}

/// Validates `[start, start + len)` against the platform's address span and
/// returns its bounds.
///
/// A region that reaches the top of the address space has no representable
/// end, so it gives up its last 64 KiB slice (a high-half kernel heap can end
/// there); one that lies wholly inside that slice is refused.
fn region_bounds(start: usize, len: usize, base: usize, span: usize) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let offset = start.checked_sub(base)?;
    if offset.checked_add(len)? > span {
        return None;
    }
    let end = match start.checked_add(len) {
        Some(end) => end,
        None if start.wrapping_add(len) == 0 => {
            let top_slice = usize::MAX & !(ARENA_SLICE_ALIGN - 1);
            if start >= top_slice {
                return None;
            }
            top_slice
        }
        None => return None,
    };
    Some((start, end))
}

/// Donates `len` bytes at `start` to the allocator permanently.
///
/// # Safety
/// `start..start + len` must be exclusively owned by the allocator for the rest
/// of the process lifetime, and `is_zero` must be true only if every byte is
/// zero.
pub(crate) unsafe fn add_region<P: Pal>(start: NonNull<u8>, len: usize, is_zero: bool) -> bool {
    // SAFETY: idempotent process initialization.
    unsafe { init::process_init::<P>() };

    let base = os::address_base::<P>();
    if P::Memory::ADDRESS_BASE && !base.is_multiple_of(ARENA_SLICE_SIZE) {
        return false;
    }
    let span = os::address_span::<P>();
    let Some((begin, end)) = region_bounds(start.addr().get(), len, base, span) else {
        return false;
    };

    let min_arena = os::arena_min_size::<P>();
    if min_arena < 2 * ARENA_SLICE_SIZE {
        return false;
    }
    let fixed_region = !P::Memory::OS_ALLOC_AVAILABLE;
    let _guard = REGION_LOCK.lock::<P>();
    let arena_end = end & !(ARENA_SLICE_ALIGN - 1);
    let aligned_arena_begin = |from: usize| {
        from.checked_next_multiple_of(ARENA_SLICE_ALIGN)
            .filter(|&b| arena_end > b && arena_end - b >= min_arena)
    };
    let reserve = if fixed_region {
        page_map::reserve_bound::<P>(end - begin)
    } else {
        0
    };
    let Some(min_post_reserve_begin) = begin.checked_add(reserve).and_then(aligned_arena_begin)
    else {
        return false;
    };
    // Validate coverage, arena table headroom, and minimum slice-granularity
    // fit BEFORE entering `CARVE` or publishing any page-map entries into
    // `start..end`, so a `false` return never leaves global pointers dangling
    // into caller memory.
    if !page_map::can_cover_range::<P>(start.as_ptr(), end - begin)
        || !arena::has_arena_slot_available()
        || !arena::can_manage_region_span::<P>(arena_end - min_post_reserve_begin)
    {
        return false;
    }

    let carve_scope = fixed_region.then(|| CARVE.enter::<P>(start, end, is_zero));
    // SAFETY: process is initialized, caller owns the range, and `REGION_LOCK`
    // serializes page-map creation/extension across regions.
    let mapped = unsafe { page_map::ensure_range::<P>(start.as_ptr(), end - begin) };
    let arena_begin = carve_scope.map_or(begin, CarveScope::finish);

    mapped
        && aligned_arena_begin(arena_begin).is_some_and(|mut arena_begin| {
            let max_arena = arena::max_slice_count::<P>() * ARENA_SLICE_SIZE;
            let mut registered_any = false;
            loop {
                let chunk_len = (arena_end - arena_begin).min(max_arena);
                // SAFETY: caller donates this committed, exclusively owned range
                // which the page map now covers.
                if !unsafe {
                    arena::manage_os_memory::<P>(
                        start.as_ptr().with_addr(arena_begin),
                        chunk_len,
                        is_zero,
                    )
                } {
                    // Once an earlier chunk has been published in the arena
                    // registry, the region is permanently owned by the
                    // allocator and must not be handed back as refused.
                    return registered_any;
                }
                registered_any = true;
                arena_begin += chunk_len;
                if arena_end - arena_begin < min_arena {
                    return true;
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::{ARENA_SLICE_ALIGN, region_bounds};

    #[test]
    fn region_bounds_checks_the_span_and_handles_the_top_of_the_address_space() {
        const BASE: usize = 0xffff_8000_0000_0000;
        const SPAN: usize = 1usize << 47;
        // An ordinary region is returned as given.
        assert_eq!(
            region_bounds(BASE + 0x1000, 0x10_0000, BASE, SPAN),
            Some((BASE + 0x1000, BASE + 0x10_1000))
        );
        // Empty, below the base, or past the span.
        assert_eq!(region_bounds(BASE, 0, BASE, SPAN), None);
        assert_eq!(region_bounds(BASE - 1, 0x1000, BASE, SPAN), None);
        assert_eq!(
            region_bounds(0x4000_0000, 0x1001, 0x4000_0000, 0x1000),
            None
        );
        assert_eq!(
            region_bounds(0x4000_0000, 0x1000, 0x4000_0000, 0x1000),
            Some((0x4000_0000, 0x4000_1000))
        );
        // Ends at 2^64 with `begin` inside the final 64 KiB slice.
        assert_eq!(
            region_bounds(0xffff_ffff_ffff_1000, 0xf000, BASE, SPAN),
            None
        );
        assert_eq!(region_bounds(usize::MAX, 1, BASE, SPAN), None);
        // Starts before the final 64 KiB slice and reaches 2^64: accepted,
        // with `end` trimmed to the last whole 64 KiB slice boundary.
        let top_slice = usize::MAX & !(ARENA_SLICE_ALIGN - 1);
        assert_eq!(
            region_bounds(
                top_slice - ARENA_SLICE_ALIGN,
                2 * ARENA_SLICE_ALIGN,
                BASE,
                SPAN
            ),
            Some((top_slice - ARENA_SLICE_ALIGN, top_slice))
        );
        // Past 2^64.
        assert_eq!(region_bounds(top_slice, usize::MAX, 0, usize::MAX), None);
    }

    #[test]
    fn prop_region_bounds_invariants() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64(0x400E_5001);
        let spans = [
            (0usize, 1usize << 47),
            (0x4000_0000usize, 1usize << 30),
            (0xffff_8000_0000_0000usize, 1usize << 47),
        ];
        for &(base, span) in &spans {
            for _ in 0..256 {
                let begin = match rng.gen_range(0..5) {
                    0 => usize::MAX.wrapping_sub(rng.gen_range(0..=(2 * ARENA_SLICE_ALIGN))),
                    1 => base.wrapping_add(rng.gen_range(0..=span.min(1 << 32))),
                    2 => base.wrapping_sub(rng.gen_range(0..=4096)),
                    _ => rng.r#gen::<usize>(),
                };
                let len = match rng.gen_range(0..5) {
                    0 => 0,
                    1 => (usize::MAX - begin).wrapping_add(1), // exact wrap to 2^64 if begin > 0
                    2 => rng.gen_range(1..=(4 * ARENA_SLICE_ALIGN)),
                    3 => usize::MAX,
                    _ => rng.r#gen::<usize>(),
                };
                if let Some((b, e)) = region_bounds(begin, len, base, span) {
                    assert_eq!(b, begin);
                    assert!(e > b, "empty or inverted bounds: {b:#x}..{e:#x}");
                    assert!(b >= base);
                    assert!(e - base <= span);
                    assert!(e - b <= len);
                }
            }
        }
    }
}
