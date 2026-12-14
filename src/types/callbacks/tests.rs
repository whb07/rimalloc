use super::*;
use core::mem::{MaybeUninit, align_of, size_of};

#[test]
fn claim_callback_wrapper_matches_raw_layout() {
    assert_eq!(
        size_of::<ThreadLocalClaimCallback>(),
        size_of::<mi_claim_fun_t>()
    );
    assert_eq!(
        align_of::<ThreadLocalClaimCallback>(),
        align_of::<mi_claim_fun_t>()
    );
}

#[test]
fn claim_callback_wrapper_invokes_the_callback() {
    unsafe extern "C" fn claim(
        slice_index: usize,
        arena: *mut crate::types::mi_arena_t,
        keep_set: *mut bool,
    ) -> bool {
        unsafe { *keep_set = true };
        slice_index == 99 && !arena.is_null()
    }

    let mut arena = MaybeUninit::<crate::types::mi_arena_t>::zeroed();
    let arena = ArenaPtr::new(arena.as_mut_ptr()).unwrap();
    let mut keep_set = false;
    let claim_result = unsafe {
        ThreadLocalClaimCallback::new(claim).invoke(
            99,
            Some(arena),
            core::ptr::addr_of_mut!(keep_set),
        )
    };
    assert!(claim_result);
    assert!(keep_set);
}
