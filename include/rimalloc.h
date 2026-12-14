/*
 * rimalloc C ABI — minimal, self-contained allocation interface.
 *
 * Alignment (`align`):
 *   - All allocation and sized-free routines accept `align == 0` or `align == 1`
 *     for default alignment, or any power of two for explicit alignment.
 *   - Non-zero, non-power-of-two alignments return NULL from allocation/realloc
 *     routines (leaving `ptr` untouched on realloc failure) and are invalid for
 *     `rimalloc_free_sized`.
 *
 * Size-zero requests (`size == 0` / `new_size == 0`):
 *   - Return a unique, non-NULL minimum-sized allocation that may be passed to
 *     `rimalloc_usable_size` and must be freed with `rimalloc_free` /
 *     `rimalloc_free_sized` (or destroyed with its owning `rimalloc_heap_t`).
 *
 * Ownership check (`rimalloc_owns`):
 *   - Performs a lock-free page-map lookup; exact for live allocation base
 *     pointers (and interior offsets < 4 MiB - 64 KiB), without testing whether
 *     an individual block inside a live page has already been freed.
 *
 * Isolated heaps (`rimalloc_heap_t`):
 *   - A live heap may be used from any thread (each thread attaches a
 *     thread-local arena view); allocations from a heap may also be freed
 *     individually with `rimalloc_free` / `rimalloc_free_sized`.
 *   - `rimalloc_heap_destroy(heap)` bulk-frees all remaining allocations in
 *     `heap` and requires exclusive ownership (no concurrent calls on `heap`
 *     and no subsequent use of its allocations). `rimalloc_heap_destroy(NULL)`
 *     is a no-op; passing `heap == NULL` to `rimalloc_heap_alloc`,
 *     `rimalloc_heap_zalloc`, or `rimalloc_heap_realloc` returns NULL.
 */

#ifndef RIMALLOC_H
#define RIMALLOC_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct rimalloc_heap rimalloc_heap_t;

typedef struct rimalloc_stats {
  uint64_t reserved_bytes;
  uint64_t peak_reserved_bytes;
  uint64_t committed_bytes;
  uint64_t peak_committed_bytes;
  uint64_t pages_active;
  uint64_t pages_abandoned;
  uint64_t arena_count;
} rimalloc_stats_t;

void* rimalloc_alloc(size_t size, size_t align);
void* rimalloc_zalloc(size_t size, size_t align);
void* rimalloc_realloc(void* ptr, size_t new_size, size_t align);
void rimalloc_free(void* ptr);
void rimalloc_free_sized(void* ptr, size_t size, size_t align);

size_t rimalloc_usable_size(const void* ptr);
bool rimalloc_owns(const void* ptr);
void rimalloc_collect(bool force);
bool rimalloc_stats(rimalloc_stats_t* out);

rimalloc_heap_t* rimalloc_heap_new(void);
void rimalloc_heap_destroy(rimalloc_heap_t* heap);
void* rimalloc_heap_alloc(rimalloc_heap_t* heap, size_t size, size_t align);
void* rimalloc_heap_zalloc(rimalloc_heap_t* heap, size_t size, size_t align);
void* rimalloc_heap_realloc(rimalloc_heap_t* heap, void* ptr, size_t new_size, size_t align);

#ifdef __cplusplus
}
#endif

#endif /* RIMALLOC_H */
