use core::alloc::Layout;
use core::ptr::NonNull;

use rimalloc::{Config, Heap, Rimalloc};

struct ShowErrorsGuard(bool);

impl ShowErrorsGuard {
    fn disabled() -> Self {
        let previous = Config::show_errors();
        Config::set_show_errors(false);
        Self(previous)
    }
}

impl Drop for ShowErrorsGuard {
    fn drop(&mut self) {
        Config::set_show_errors(self.0);
    }
}

#[test]
fn zero_size_allocations_return_aligned_dangling_slices() {
    for align in [1usize, 8, 64, 4096] {
        let layout = Layout::from_size_align(0, align).unwrap();
        let a = Rimalloc.allocate(layout).expect("zero alloc");
        assert_eq!(a.len(), 0);
        assert_eq!(a.as_ptr().cast::<u8>() as usize % align, 0);
        unsafe { Rimalloc.deallocate(a.cast(), layout) };

        let z = Rimalloc.allocate_zeroed(layout).expect("zero zalloc");
        assert_eq!(z.len(), 0);
        assert_eq!(z.as_ptr().cast::<u8>() as usize % align, 0);
        unsafe { Rimalloc.deallocate(z.cast(), layout) };
    }
}

#[test]
fn zero_size_heap_allocations_round_trip() {
    let heap = Heap::new().expect("heap");
    let zero = Layout::from_size_align(0, 64).unwrap();

    let a = heap.allocate(zero).expect("heap zero alloc");
    assert_eq!(a.len(), 0);
    assert_eq!(a.as_ptr().cast::<u8>() as usize % 64, 0);
    unsafe { heap.deallocate(a.cast(), zero) };

    let z = heap.allocate_zeroed(zero).expect("heap zero zalloc");
    assert_eq!(z.len(), 0);
    unsafe { heap.deallocate(z.cast(), zero) };
}

#[test]
fn grow_from_zero_and_shrink_to_zero_preserve_contracts() {
    let zero = Layout::from_size_align(0, 8).unwrap();
    let small = Layout::from_size_align(16, 8).unwrap();
    let bigger = Layout::from_size_align(64, 8).unwrap();

    let empty = Rimalloc.allocate(zero).unwrap();
    let grown = unsafe { Rimalloc.grow(empty.cast(), zero, small) }.expect("grow from zero");
    assert!(grown.len() >= 16);
    unsafe {
        let p = grown.as_ptr().cast::<u8>();
        for i in 0..16 {
            *p.add(i) = i as u8;
        }
    }

    let grown2 = unsafe { Rimalloc.grow_zeroed(grown.cast(), small, bigger) }.expect("grow_zeroed");
    assert!(grown2.len() >= 64);
    unsafe {
        let p = grown2.as_ptr().cast::<u8>();
        for i in 0..16 {
            assert_eq!(*p.add(i), i as u8);
        }
        for i in 16..64 {
            assert_eq!(*p.add(i), 0);
        }
    }

    let shrunk = unsafe { Rimalloc.shrink(grown2.cast(), bigger, zero) }.expect("shrink to zero");
    assert_eq!(shrunk.len(), 0);
}

#[test]
fn oversize_allocation_returns_err() {
    let _quiet = ShowErrorsGuard::disabled();
    let huge = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
    assert!(Rimalloc.allocate(huge).is_err());
    assert!(Rimalloc.allocate_zeroed(huge).is_err());

    let heap = Heap::new().expect("heap");
    assert!(heap.allocate(huge).is_err());
    assert!(heap.allocate_zeroed(huge).is_err());
}

#[test]
fn usable_size_and_owns_handle_null_and_stack_pointers() {
    assert!(!Rimalloc.owns(core::ptr::null()));

    let stack_word = 0u64;
    let foreign = (&raw const stack_word).cast::<u8>();
    assert!(!Rimalloc.owns(foreign));

    let layout = Layout::from_size_align(48, 16).unwrap();
    let slice = Rimalloc.allocate(layout).expect("alloc");
    let ptr: NonNull<u8> = slice.cast();
    assert!(Rimalloc.owns(ptr.as_ptr()));
    assert!(unsafe { Rimalloc.usable_size(ptr) } >= 48);
    unsafe { Rimalloc.deallocate(ptr, layout) };
}
