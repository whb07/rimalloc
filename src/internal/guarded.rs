//! Guarded allocation sampling state and decision logic.

/// Embedded per-thread-heap guarded allocation sampling state.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct GuardedSampler {
    size_min: usize,
    size_max: usize,
    sample_rate: usize,
    sample_count: usize,
}

impl GuardedSampler {
    /// Disabled sampler used by static sentinels and unconfigured thread heaps.
    ///
    /// `sample_count == 1` with `sample_rate == 0` causes [`Self::decide`] to
    /// return [`GuardedDecision::SkipUnchanged`] without ever mutating the
    /// sentinel.
    pub(crate) const DISABLED: Self = Self {
        size_min: 0,
        size_max: 0,
        sample_rate: 0,
        sample_count: 1,
    };

    #[inline(always)]
    pub(crate) const fn from_clamped(
        size_min: usize,
        size_max: usize,
        sample_rate: usize,
        sample_count: usize,
    ) -> Self {
        Self {
            size_min,
            size_max: if size_max < size_min {
                size_min
            } else {
                size_max
            },
            sample_rate,
            sample_count,
        }
    }

    #[inline(always)]
    pub(crate) const fn sample_rate(&self) -> usize {
        self.sample_rate
    }

    #[inline(always)]
    pub(crate) fn set_sample_rate(&mut self, rate: usize) {
        self.sample_rate = rate;
    }

    #[cfg(all(test, unix))]
    #[inline(always)]
    pub(crate) const fn sample_count(&self) -> usize {
        self.sample_count
    }

    #[inline(always)]
    pub(crate) fn set_sample_count(&mut self, count: usize) {
        self.sample_count = count;
    }

    #[inline(always)]
    pub(crate) const fn contains_size(&self, size: usize) -> bool {
        size >= self.size_min && size <= self.size_max
    }

    /// Compute the guarded-sampling decision for `size` without mutating `self`.
    ///
    /// Returning the next `sample_count` separately lets read-only static
    /// sentinels avoid any mutable borrow or write.
    #[inline(always)]
    pub(crate) const fn decide(&self, size: usize) -> GuardedDecision {
        let count = self.sample_count.wrapping_sub(1);
        if count != 0 {
            GuardedDecision::SkipAndUpdate {
                next_sample_count: count,
            }
        } else if self.sample_rate == 0 {
            GuardedDecision::SkipUnchanged
        } else if self.contains_size(size) {
            GuardedDecision::UseGuarded {
                next_sample_count: self.sample_rate,
            }
        } else {
            // `count == 0` means `self.sample_count` was already `1`, so keep
            // it armed without a redundant write.
            GuardedDecision::SkipUnchanged
        }
    }
}

/// Result of guarded allocation sampling for one allocation request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GuardedDecision {
    UseGuarded { next_sample_count: usize },
    SkipAndUpdate { next_sample_count: usize },
    SkipUnchanged,
}

impl GuardedDecision {
    #[inline(always)]
    pub(crate) const fn next_sample_count(self) -> Option<usize> {
        match self {
            Self::UseGuarded { next_sample_count } | Self::SkipAndUpdate { next_sample_count } => {
                Some(next_sample_count)
            }
            Self::SkipUnchanged => None,
        }
    }

    #[inline(always)]
    pub(crate) const fn is_guarded(self) -> bool {
        matches!(self, Self::UseGuarded { .. })
    }
}

#[cfg(test)]
mod tests;
