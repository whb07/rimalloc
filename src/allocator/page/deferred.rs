//! Thread-heap collection heartbeat advancement.

use crate::types::mi_theap_t;

#[inline(never)]
pub(crate) unsafe extern "C" fn _mi_deferred_free(theap: *mut mi_theap_t, _force: bool) {
    unsafe {
        let theap = crate::core_types::ThreadHeapPtr::new_unchecked(theap);
        let heartbeat = theap.heartbeat().increment_wrapping();
        theap.set_heartbeat(heartbeat);
    }
}
