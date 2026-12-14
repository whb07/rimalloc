/*
 * rimalloc C ABI — minimal, self-contained allocation interface.
 *
 * All allocation routines accept `align == 0` or `align == 1` for default
 * alignment, or any power of two for explicit alignment. Invalid non-zero,
 * non-power-of-two alignments return NULL.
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
