#include <stdbool.h>
#include <stddef.h>

#if defined(_MSC_VER)
#  define RIMALLOC_TRACK_HIDDEN
#else
#  define RIMALLOC_TRACK_HIDDEN __attribute__((visibility("hidden")))
#endif

#if RIMALLOC_TRACK_VALGRIND
#if defined(__has_include) && __has_include(<valgrind/memcheck.h>)
#  include <valgrind/memcheck.h>
#else
#  define VALGRIND_MALLOCLIKE_BLOCK(p, size, rzB, is_zeroed) ((void)0)
#  define VALGRIND_FREELIKE_BLOCK(p, rzB) ((void)0)
#  define VALGRIND_MAKE_MEM_DEFINED(p, size) ((void)0)
#  define VALGRIND_MAKE_MEM_UNDEFINED(p, size) ((void)0)
#  define VALGRIND_MAKE_MEM_NOACCESS(p, size) ((void)0)
#endif

RIMALLOC_TRACK_HIDDEN void rimalloc_track_malloc_size_shim(void* p, size_t reqsize, size_t size, bool zero) {
  (void)reqsize;
  VALGRIND_MALLOCLIKE_BLOCK(p, size, 0, zero);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_free_size_shim(void* p, size_t size) {
  (void)size;
  VALGRIND_FREELIKE_BLOCK(p, 0);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_defined_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_DEFINED(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_undefined_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_UNDEFINED(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_noaccess_shim(void* p, size_t size) {
  VALGRIND_MAKE_MEM_NOACCESS(p, size);
}

#elif RIMALLOC_TRACK_ASAN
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

static inline void rimalloc_asan_poison(void const volatile* addr, size_t size) {
  if (__asan_poison_memory_region != NULL) {
    __asan_poison_memory_region(addr, size);
  }
}

static inline void rimalloc_asan_unpoison(void const volatile* addr, size_t size) {
  if (__asan_unpoison_memory_region != NULL) {
    __asan_unpoison_memory_region(addr, size);
  }
}
#elif defined(__APPLE__)
#include <dlfcn.h>
#include <stdatomic.h>

typedef void (*rimalloc_asan_region_fn_t)(void const volatile*, size_t);

static _Atomic int rimalloc_asan_state = 0; /* 0 = unprobed, 1 = probing, 2 = ready */
static rimalloc_asan_region_fn_t rimalloc_asan_poison_fn = NULL;
static rimalloc_asan_region_fn_t rimalloc_asan_unpoison_fn = NULL;

static bool rimalloc_asan_resolve_slow(void) {
  int expected = 0;
  if (atomic_compare_exchange_strong_explicit(
          &rimalloc_asan_state, &expected, 1, memory_order_acq_rel, memory_order_acquire)) {
    rimalloc_asan_poison_fn =
        (rimalloc_asan_region_fn_t)dlsym(RTLD_DEFAULT, "__asan_poison_memory_region");
    rimalloc_asan_unpoison_fn =
        (rimalloc_asan_region_fn_t)dlsym(RTLD_DEFAULT, "__asan_unpoison_memory_region");
    atomic_store_explicit(&rimalloc_asan_state, 2, memory_order_release);
    return true;
  }
  return expected == 2;
}

static inline bool rimalloc_asan_ready(void) {
  return atomic_load_explicit(&rimalloc_asan_state, memory_order_acquire) == 2 ||
         rimalloc_asan_resolve_slow();
}

static inline void rimalloc_asan_poison(void const volatile* addr, size_t size) {
  if (rimalloc_asan_ready() && rimalloc_asan_poison_fn != NULL) {
    rimalloc_asan_poison_fn(addr, size);
  }
}

static inline void rimalloc_asan_unpoison(void const volatile* addr, size_t size) {
  if (rimalloc_asan_ready() && rimalloc_asan_unpoison_fn != NULL) {
    rimalloc_asan_unpoison_fn(addr, size);
  }
}
#else
static inline void rimalloc_asan_poison(void const volatile* addr, size_t size) {
  (void)addr;
  (void)size;
}

static inline void rimalloc_asan_unpoison(void const volatile* addr, size_t size) {
  (void)addr;
  (void)size;
}
#endif

RIMALLOC_TRACK_HIDDEN void rimalloc_track_malloc_size_shim(void* p, size_t reqsize, size_t size, bool zero) {
  (void)reqsize;
  (void)zero;
  rimalloc_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_free_size_shim(void* p, size_t size) {
  rimalloc_asan_poison(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_defined_shim(void* p, size_t size) {
  rimalloc_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_undefined_shim(void* p, size_t size) {
  rimalloc_asan_unpoison(p, size);
}

RIMALLOC_TRACK_HIDDEN void rimalloc_track_mem_noaccess_shim(void* p, size_t size) {
  rimalloc_asan_poison(p, size);
}
#endif
