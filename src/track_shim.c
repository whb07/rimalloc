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
#include <sanitizer/asan_interface.h>

RIMALLOC_TRACK_HIDDEN void _mi_track_malloc_size_shim(void* p, size_t reqsize, size_t size, bool zero) {
  (void)reqsize;
  (void)zero;
  ASAN_UNPOISON_MEMORY_REGION(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_free_size_shim(void* p, size_t size) {
  ASAN_POISON_MEMORY_REGION(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_resize_shim(void* p, size_t oldsize, size_t newsize) {
  ASAN_POISON_MEMORY_REGION(p, oldsize);
  ASAN_UNPOISON_MEMORY_REGION(p, newsize);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_defined_shim(void* p, size_t size) {
  ASAN_UNPOISON_MEMORY_REGION(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_undefined_shim(void* p, size_t size) {
  ASAN_UNPOISON_MEMORY_REGION(p, size);
}

RIMALLOC_TRACK_HIDDEN void _mi_track_mem_noaccess_shim(void* p, size_t size) {
  ASAN_POISON_MEMORY_REGION(p, size);
}
#endif
