//! Platform contract, ready-made composable parts, and architecture primitives.

pub(crate) mod arch;
pub mod conformance;
pub mod contract;
pub mod parts;
pub(crate) mod probe;

pub use contract::{
    CommitMode, CommitOutcome, DecommitOutcome, HostHooks, HugePageOps, LargePageRequest, LockWord,
    MemConfig, Memory, MemorySource, NumaNodeMask, NumaOps, OptionDefaults, OsAlloc,
    OsAllocRequest, OsError, PageAccess, Pal, ProcessInfo, RawLock, Services, ThreadSlot, Threads,
    Tls,
};

pub(crate) use arch::static_addr;
#[cfg(all(debug_assertions, not(test)))]
pub(crate) use arch::trap_abort;
pub(crate) use arch::{memcpy_fast, memset_fast, memzero_fast};

/// Highest virtual address bits of a user-space pointer: x86-64 canonical
/// user addresses end at 47 bits (even on `x86_64-unknown-none` without SSE2).
pub(crate) const MAX_VABITS: usize = if cfg!(target_arch = "x86_64") { 47 } else { 48 };

/// The fork gate has `1 << FORK_GATE_SHARD_BITS` shards. A static cannot depend
/// on the platform type, so its size depends on the target: without an OS there
/// is nothing to fork, and one shard saves memory.
pub(crate) const FORK_GATE_SHARD_BITS: u32 = if cfg!(target_os = "none") { 0 } else { 6 };

/// Defines a `static` with hidden visibility on ELF targets so `static_addr!`
/// and hosted ELF TLS bind directly to this image's copy without exporting a
/// symbol. It keeps its mangled name, so two copies of this crate can be linked
/// into one image. On other targets it expands to an ordinary Rust static.
#[cfg(rimalloc_elf)]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static $name: $ty = $init;
        core::arch::global_asm!(".hidden {name}", name = sym $name);
    };
}
#[cfg(not(rimalloc_elf))]
macro_rules! elf_hidden_static {
    ($(#[$meta:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;) => {
        $(#[$meta])*
        $vis static $name: $ty = $init;
    };
}
pub(crate) use elf_hidden_static;

#[cfg(test)]
pub(crate) mod tests;
