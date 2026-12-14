
use super::ptr::ArenaPtr;

use super::constants::mi_claim_fun_t;

#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ThreadLocalClaimCallback(mi_claim_fun_t);

impl ThreadLocalClaimCallback {
    #[inline(always)]
    pub(crate) const fn new(fun: mi_claim_fun_t) -> Self {
        Self(fun)
    }

    #[inline(always)]
    pub(crate) const fn raw(self) -> mi_claim_fun_t {
        self.0
    }

    #[inline(always)]
    pub(crate) unsafe fn invoke(
        self,
        slice_index: usize,
        arena: Option<ArenaPtr>,
        keep_set: *mut bool,
    ) -> bool {
        unsafe {
            (self.raw())(
                slice_index,
                arena.map(ArenaPtr::as_ptr).unwrap_or(core::ptr::null_mut()),
                keep_set,
            )
        }
    }
}

#[cfg(test)]
mod tests;
