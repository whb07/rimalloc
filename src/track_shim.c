#include <stdbool.h>
#include <stddef.h>

#if defined(_MSC_VER)
#  define RIMALLOC_TRACK_HIDDEN
#else
#  define RIMALLOC_TRACK_HIDDEN __attribute__((visibility("hidden")))
#endif

#if MI_TRACK_VALGRIND
#if defined(__has_include) && __has_include(<valgrind/memcheck.h>)
#  include <valgrind/memcheck.h>
#else
#  define VALGRIND_MALLOCLIKE_BLOCK(p, size, rzB, is_zeroed) ((void)0)
#  define VALGRIND_FREELIKE_BLOCK(p, rzB) ((void)0)
#  define VALGRIND_RESIZEINPLACE_BLOCK(p, old_size, new_size, rzB) ((void)0)
#  define VALGRIND_MAKE_MEM_DEFINED(p, size) ((void)0)
#  define VALGRIND_MAKE_MEM_UNDEFINED(p, size) ((void)0)
#  define VALGRIND_MAKE_MEM_NOACCESS(p, size) ((void)0)
#endif

RIMALLOC_TRACK_HIDDEN void _mi_track_malloc_size_shim(void* p, size_t reqsize, size_t size, bool zero) {
  (void)reqsize;
  VALGRIND_MALLOCLIKE_BLOCK(p, size, 0, zero);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_free_size_shim(void* p, size_t size) {
  (void)size;
  VALGRIND_FREELIKE_BLOCK(p, 0);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_resize_shim(void* p, size_t oldsize, size_t newsize) {
  VALGRIND_RESIZEINPLACE_BLOCK(p, oldsize, newsize, 0);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_defined_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_DEFINED(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_undefined_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_UNDEFINED(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_noaccess_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_NOACCESS(p, size);
}

#elif MI_TRACK_ASAN
/*
 * Resolve ASan manual-poisoning hooks optionally without instrumenting this
 * TU with `-fsanitize=address` (which would emit `_asan.module_ctor` /
 * `__asan_init` / `__asan_version_mismatch_check_*` and break linking
 * `librimalloc.so` / `librimalloc.dylib` / `cargo test` when the link driver
 * is not invoked with `-fsanitize=address`).
 *
 * - On ELF targets, weak undefined references resolve to NULL when ASan is
 *   absent and bind directly to ASan's runtime when linked or preloaded into
 *   an ASan binary.
 * - On Apple Mach-O targets, lazy once-resolved `dlsym(RTLD_DEFAULT, ...)`
 *   avoids unresolved-symbol link errors while binding to ASan whenever an
 *   ASan dylib is loaded in the process.
 */
#if defined(__ELF__)
__attribute__((weak)) extern void __asan_poison_memory_region(void const volatile* addr, size_t size);
__attribute__((weak)) extern void __asan_unpoison_memory_region(void const volatile* addr, size_t size);

static inline void mi_asan_poison(void const volatile* addr, size_t size) {
  if (__asan_poison_memory_region != NULL) {
    __asan_poison_memory_region(addr, size);
  }
}

static inline void mi_asan_unpoison(void const volatile* addr, size_t size) {
  if (__asan_unpoison_memory_region != NULL) {
    __asan_unpoison_memory_region(addr, size);
  }
}
#elif defined(__APPLE__)
#include <dlfcn.h>
#include <stdatomic.h>

typedef void (*mi_asan_region_fn_t)(void const volatile*, size_t);

static _Atomic int mi_asan_state = 0; /* 0 = unprobed, 1 = probing, 2 = ready */
static mi_asan_region_fn_t mi_asan_poison_fn = NULL;
static mi_asan_region_fn_t mi_asan_unpoison_fn = NULL;

static bool mi_asan_resolve_slow(void) {
  int expected = 0;
  if (atomic_compare_exchange_strong_explicit(
          &mi_asan_state, &expected, 1, memory_order_acq_rel, memory_order_acquire)) {
    mi_asan_poison_fn = (mi_asan_region_fn_t)dlsym(RTLD_DEFAULT, "__asan_poison_memory_region");
    mi_asan_unpoison_fn = (mi_asan_region_fn_t)dlsym(RTLD_DEFAULT, "__asan_unpoison_memory_region");
    atomic_store_explicit(&mi_asan_state, 2, memory_order_release);
    return true;
  }
  return expected == 2;
}

static inline bool mi_asan_ready(void) {
  return atomic_load_explicit(&mi_asan_state, memory_order_acquire) == 2 || mi_asan_resolve_slow();
}

static inline void mi_asan_poison(void const volatile* addr, size_t size) {
  if (mi_asan_ready() && mi_asan_poison_fn != NULL) {
    mi_asan_poison_fn(addr, size);
  }
}

static inline void mi_asan_unpoison(void const volatile* addr, size_t size) {
  if (mi_asan_ready() && mi_asan_unpoison_fn != NULL) {
    mi_asan_unpoison_fn(addr, size);
  }
}
#else
static inline void mi_asan_poison(void const volatile* addr, size_t size) {
  (void)addr;
  (void)size;
}

static inline void mi_asan_unpoison(void const volatile* addr, size_t size) {
  (void)addr;
  (void)size;
}
#endif

RIMALLOC_TRACK_HIDDEN void _mi_track_malloc_size_shim(void* p, size_t reqsize, size_t size, bool zero) {
  (void)reqsize;
  (void)zero;
  mi_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_free_size_shim(void* p, size_t size) {
  mi_asan_poison(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_resize_shim(void* p, size_t oldsize, size_t newsize) {
  mi_asan_poison(p, oldsize);
  mi_asan_unpoison(p, newsize);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_defined_shim(void* p, size_t size) {
  mi_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_undefined_shim(void* p, size_t size) {
  mi_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_noaccess_shim(void* p, size_t size) {
  mi_asan_poison(p, size);
}
#endif
