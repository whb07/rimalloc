//! CPU-to-NUMA-node table shared by the backends that can ask for the node.

use core::sync::atomic::{AtomicU8, Ordering};

/// Lazily filled `CPU index -> NUMA node` table, which spares the kernel trap of
/// asking for the node each time.
pub(crate) struct CpuNodeCache([AtomicU8; 1024]);

impl CpuNodeCache {
    const UNSET: u8 = u8::MAX;

    pub(crate) const fn new() -> Self {
        Self([const { AtomicU8::new(Self::UNSET) }; 1024])
    }

    #[inline(always)]
    pub(crate) fn get(&self, cpu: usize) -> Option<usize> {
        let node = self.0.get(cpu)?.load(Ordering::Relaxed);
        (node != Self::UNSET).then_some(usize::from(node))
    }

    /// Records the node of `cpu`, unless either is out of the table's range.
    pub(crate) fn set(&self, cpu: usize, node: usize) {
        if let Some(entry) = self.0.get(cpu)
            && node < usize::from(Self::UNSET)
        {
            entry.store(node as u8, Ordering::Relaxed);
        }
    }
}
