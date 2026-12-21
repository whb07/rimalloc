pub(crate) mod alloc;
pub(crate) mod arena;
#[cfg(feature = "bench-diagnostics")]
pub(crate) mod bench_diagnostics;
pub(crate) mod block;
pub(crate) mod config;
pub mod free;
pub(crate) mod heap;
pub mod init;
#[cfg(rimalloc_inspect)]
pub(crate) mod inspect;
/// This build has no layout table.
#[cfg(not(rimalloc_inspect))]
pub(crate) mod inspect {
    macro_rules! fields {
        ($($unused:tt)*) => {};
    }
    pub(crate) use fields;
}
pub(crate) mod layout;
pub(crate) mod memid;
pub(crate) mod model_trace;
pub(crate) mod options;
pub(crate) mod os;
pub(crate) mod page;
pub(crate) mod page_map;
pub(crate) mod policy;
pub(crate) mod ptr;
pub(crate) mod region;
pub(crate) mod scalar;
pub(crate) mod stats;
pub(crate) mod thread_heap;
pub(crate) mod thread_local;
pub(crate) mod tracking;

#[cfg(test)]
mod end_to_end_tests;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod linearity_tests;
#[cfg(all(test, target_pointer_width = "64"))]
mod spec_tables_tests;
