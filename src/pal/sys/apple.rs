//! Declarations of the Darwin system library symbols the PAL uses. No other
//! file declares an OS symbol for this backend (PAL_SPEC.md section 9).

#![allow(non_camel_case_types)]

use core::ffi::{c_int, c_ulong, c_void};

pub(crate) type pthread_key_t = c_ulong;

unsafe extern "C" {
    pub(crate) fn pthread_key_create(
        key: *mut pthread_key_t,
        dtor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    pub(crate) fn pthread_getspecific(key: pthread_key_t) -> *mut c_void;
    pub(crate) fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int;
}
