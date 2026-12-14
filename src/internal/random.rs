//! ChaCha20-based per-thread PRNG and SplitMix64 mixing helpers.

use core::num::NonZeroUsize;

const CHACHA_ROUNDS: usize = 20;
const SIGMA: [u32; 4] = [
    u32::from_le_bytes(*b"expa"),
    u32::from_le_bytes(*b"nd 3"),
    u32::from_le_bytes(*b"2-by"),
    u32::from_le_bytes(*b"te k"),
];

/// Per-thread ChaCha20 PRNG state embedded in each thread heap.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RandomCtx {
    input: [u32; 16],
    output: [u32; 16],
    output_available: u8,
    weak: bool,
}

impl RandomCtx {
    /// Uninitialized sentinel context for the empty static thread heap.
    pub(crate) const EMPTY: Self = Self {
        input: [0; 16],
        output: [0; 16],
        output_available: 0,
        weak: true,
    };

    /// Bootstrap initial state for the static main thread heap before runtime seeding.
    pub(crate) const MAIN_INIT: Self = Self {
        input: [0x846c_a68b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        output: [0; 16],
        output_available: 0,
        weak: true,
    };

    #[inline]
    fn is_initialized(&self) -> bool {
        self.input[0] != 0
    }

    #[inline]
    fn chacha_block(&mut self) {
        let mut x = self.input;
        for _ in 0..(CHACHA_ROUNDS / 2) {
            qround(&mut x, 0, 4, 8, 12);
            qround(&mut x, 1, 5, 9, 13);
            qround(&mut x, 2, 6, 10, 14);
            qround(&mut x, 3, 7, 11, 15);
            qround(&mut x, 0, 5, 10, 15);
            qround(&mut x, 1, 6, 11, 12);
            qround(&mut x, 2, 7, 8, 13);
            qround(&mut x, 3, 4, 9, 14);
        }

        for ((out, &mixed), &orig) in self.output.iter_mut().zip(&x).zip(&self.input) {
            *out = mixed.wrapping_add(orig);
        }
        self.output_available = 16;

        self.input[12] = self.input[12].wrapping_add(1);
        if self.input[12] == 0 {
            self.input[13] = self.input[13].wrapping_add(1);
            if self.input[13] == 0 {
                self.input[14] = self.input[14].wrapping_add(1);
            }
        }
    }

    #[inline]
    fn chacha_next32(&mut self) -> u32 {
        if self.output_available == 0 {
            self.chacha_block();
        }
        let idx = 16 - usize::from(self.output_available);
        let x = self.output[idx];
        self.output[idx] = 0;
        self.output_available -= 1;
        x
    }

    #[inline]
    fn chacha_init(&mut self, key: &[u8; 32], nonce: u64) {
        self.output_available = 0;
        self.output.fill(0);
        self.input[..4].copy_from_slice(&SIGMA);
        for (slot, chunk) in self.input[4..12].iter_mut().zip(key.chunks_exact(4)) {
            *slot = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        self.input[12] = 0;
        self.input[13] = 0;
        self.input[14] = nonce as u32;
        self.input[15] = (nonce >> 32) as u32;
    }

    #[inline]
    fn init_with_mode(&mut self, use_weak: bool) {
        let mut key = [0u8; 32];
        if use_weak || !crate::pal::random_buf(&mut key) {
            if !use_weak {
                crate::allocator::options::_mi_warning_message_fmt(format_args!(
                    "unable to use secure randomness\n"
                ));
            }
            let mut x = os_random_weak(0);
            for chunk in key.chunks_exact_mut(4) {
                x = shuffle(x);
                chunk.copy_from_slice(&(x as u32).to_le_bytes());
                x = x.wrapping_add(1);
            }
            self.weak = true;
        } else {
            self.weak = false;
        }
        let nonce = core::ptr::from_ref(self).addr() as u64;
        self.chacha_init(&key, nonce);
    }

    /// Seeds this generator from the platform entropy source (falling back to weak seeding).
    #[inline(never)]
    pub(crate) fn init(&mut self) {
        self.init_with_mode(false);
    }

    /// Seeds this generator using only weak non-blocking entropy.
    #[inline(never)]
    pub(crate) fn init_weak(&mut self) {
        self.init_with_mode(true);
    }

    /// Upgrades a weak generator using platform entropy when available.
    #[inline(never)]
    pub(crate) fn reinit_if_weak(&mut self) {
        if self.weak {
            self.init_with_mode(false);
        }
    }

    /// Derives an independent stream keyed from `self` using `nonce`.
    #[inline(never)]
    pub(crate) fn split(&self, nonce: u64) -> Self {
        crate::internal::mi_debug_assert!(self.is_initialized());
        let mut child = Self {
            input: self.input,
            output: [0; 16],
            output_available: 0,
            weak: self.weak,
        };
        child.input[12] = 0;
        child.input[13] = 0;
        child.input[14] = nonce as u32;
        child.input[15] = (nonce >> 32) as u32;
        crate::internal::mi_debug_assert!(
            self.input[14] != child.input[14] || self.input[15] != child.input[15]
        );
        child.chacha_block();
        child
    }

    /// Returns the next non-zero random word from this generator.
    #[inline(never)]
    pub(crate) fn next_nonzero(&mut self) -> NonZeroUsize {
        crate::internal::mi_debug_assert!(self.is_initialized());
        loop {
            let r = ((self.chacha_next32() as usize) << 32) | (self.chacha_next32() as usize);
            if let Some(nz) = NonZeroUsize::new(r) {
                return nz;
            }
        }
    }
}

#[inline]
#[allow(clippy::many_single_char_names)]
fn qround(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// SplitMix64 mixing step (always returns a non-zero mixed word).
#[inline]
pub(crate) fn shuffle(mut x: usize) -> usize {
    if x == 0 {
        x = 17;
    }
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

/// Generates a non-zero weak seed from code address, `extra_seed`, and monotonic clock.
#[inline(never)]
pub(crate) fn os_random_weak(extra_seed: usize) -> usize {
    let mut x = (os_random_weak as *const () as usize) ^ extra_seed;
    x ^= crate::pal::clock_now() as usize;
    let max = ((x ^ (x >> 17)) & 0x0F) + 1;
    let mut i = 0usize;
    while i < max || x == 0 {
        x = shuffle(x);
        i += 1;
    }
    crate::internal::mi_debug_assert!(x != 0);
    x
}

#[cfg(test)]
mod tests {
    #[test]
    fn primitive_random_buffer_accepts_empty_slice_without_platform_access() {
        let mut empty = [];
        assert!(crate::pal::random_buf(&mut empty));
    }
}
