/* Records who allocates: preloaded in front of rimalloc by `heapview.py --callers`, which reads
   `table` below from outside, also from a core dump. The allocator itself is not changed.

   One allocation is recorded for every HEAPVIEW_INTERVAL bytes on average, at random, so a block
   of `size` bytes is recorded with probability 1 - exp(-size / interval), whatever the program's
   pattern; an interval of 1 records every block. A recorded block is forgotten when it is freed.
   Its call stack comes from the unwinder and needs no frame pointers. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unwind.h>

enum {
  DEPTH = 48,             /* frames kept of a call stack */
  CALLERS = 1 << 16,      /* call stacks and block sizes; once full, the rest counts as caller 0 */
  FIRST_BLOCKS = 1 << 12, /* slots for recorded blocks; doubled when three quarters are used, up to */
  MAX_BLOCKS = 1 << 22,
  FILTER = 1 << 20,
  SKIP = 4,               /* frames of this library that can precede the caller's */
};

/* One call stack that allocates blocks of one size. */
struct caller {
  uint64_t block_size;
  uint64_t live, live_requested;   /* recorded blocks that are not freed, and the bytes asked for */
  uint64_t total, total_requested; /* the same, with the freed ones */
  uint64_t hash;
  uint64_t depth;
  uintptr_t frames[DEPTH];
};

struct block {
  uintptr_t address; /* 0: a free slot */
  uint64_t requested;
  uint64_t caller;
};

static struct {
  char magic[16];
  uint64_t interval;
  uint64_t caller_size, caller_count;
  struct caller* callers;
  uint64_t block_size, block_slots, block_count;
  struct block* blocks;
  uint64_t dropped; /* recorded too many blocks: these are missing */
} table = {.magic = "rimalloc-call-01", .caller_size = sizeof(struct caller), .block_size = sizeof(struct block)};

/* How many recorded blocks have an address with this hash. Nearly every `free` finds a 0 here
   and needs no lock. */
static _Atomic uint16_t* filter;
static uint32_t* caller_index; /* a hash table of positions in `table.callers`; 0 is free */
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic bool ready;

#define LOCAL static __thread __attribute__((tls_model("initial-exec")))
LOCAL int64_t countdown; /* bytes until this thread's next recorded allocation */
LOCAL uint64_t random_state;
LOCAL bool busy; /* recording: what the unwinder allocates is not recorded */

static uint64_t mix(uint64_t x) {
  x = (x ^ x >> 30) * 0xbf58476d1ce4e5b9u;
  x = (x ^ x >> 27) * 0x94d049bb133111ebu;
  return x ^ x >> 31;
}

static int64_t draw(void) {
  if (table.interval <= 1) return 0;
  double uniform = (double)((mix(random_state += 0x9e3779b97f4a7c15u) >> 11) + 1) * 0x1p-53;
  return (int64_t)(-log(uniform) * (double)table.interval) + 1;
}

/* The countdown ran out, or this thread allocates for the first time. */
static __attribute__((noinline)) bool due_now(size_t size) {
  if (!atomic_load_explicit(&ready, memory_order_acquire)) return false;
  if (!random_state) {
    random_state = mix((uintptr_t)&countdown ^ (uint64_t)pthread_self() << 16) | 1;
    countdown = draw() - (int64_t)size;
    if (countdown > 0) return false;
  }
  countdown = draw();
  return !busy;
}

static inline bool due(size_t size) {
  if (size > INT64_MAX / 2) return false;
  countdown -= (int64_t)size;
  return __builtin_expect(countdown <= 0, 0) && due_now(size);
}

struct walk {
  uintptr_t* frames;
  int count;
};

static _Unwind_Reason_Code step(struct _Unwind_Context* context, void* argument) {
  struct walk* walk = argument;
  uintptr_t address = _Unwind_GetIP(context);
  if (!address || walk->count == DEPTH + SKIP) return _URC_END_OF_STACK;
  walk->frames[walk->count++] = address;
  return _URC_NO_REASON;
}

/* The position of the caller with this call stack and block size; `lock` is held. */
static uint64_t find_caller(uint64_t block_size, const uintptr_t* frames, int depth) {
  uint64_t hash = mix(block_size + 1);
  for (int i = 0; i < depth; i++) hash = mix(hash ^ frames[i]);
  for (uint64_t slot = hash;; slot++) {
    uint32_t* found = &caller_index[slot % (2 * CALLERS)];
    struct caller* caller = &table.callers[*found];
    if (*found && caller->hash == hash && caller->block_size == block_size && (int)caller->depth == depth &&
        !memcmp(caller->frames, frames, (size_t)depth * sizeof *frames))
      return *found;
    if (*found) continue;
    if (table.caller_count == CALLERS) return 0;
    *found = (uint32_t)table.caller_count;
    caller = &table.callers[*found];
    caller->block_size = block_size;
    caller->hash = hash;
    caller->depth = (uint64_t)depth;
    memcpy(caller->frames, frames, (size_t)depth * sizeof *frames);
    /* A reader takes entries below the count, so these must be complete. */
    __atomic_store_n(&table.caller_count, table.caller_count + 1, __ATOMIC_RELEASE);
    return *found;
  }
}

static void count_live(struct block block, bool add) {
  struct caller* caller = &table.callers[block.caller];
  caller->live += add ? 1 : (uint64_t)-1;
  caller->live_requested += add ? block.requested : -block.requested;
}

/* The slot that holds this address, or the free one where it belongs. */
static uint64_t find_slot(uintptr_t address) {
  uint64_t slot = mix(address) % table.block_slots;
  while (table.blocks[slot].address && table.blocks[slot].address != address) slot = (slot + 1) % table.block_slots;
  return slot;
}

static void* reserve(size_t size) {
  void* memory = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (memory == MAP_FAILED) abort();
  madvise(memory, size, MADV_NOHUGEPAGE); /* mostly empty */
  return memory;
}

static void grow_blocks(void) { /* `lock` is held */
  struct block* old = table.blocks;
  uint64_t slots = table.block_slots;
  table.blocks = reserve(2 * slots * sizeof *old);
  table.block_slots = 2 * slots;
  for (uint64_t slot = 0; slot < slots; slot++)
    if (old[slot].address) table.blocks[find_slot(old[slot].address)] = old[slot];
  munmap(old, slots * sizeof *old);
}

static void add_block(struct block block) { /* `lock` is held */
  uint64_t slot = find_slot(block.address);
  if (table.blocks[slot].address) { /* it was freed in a way that this library does not see */
    count_live(table.blocks[slot], false);
  } else {
    table.block_count++;
    atomic_fetch_add_explicit(&filter[mix(block.address) % FILTER], 1, memory_order_relaxed);
  }
  table.blocks[slot] = block;
  count_live(block, true);
}

static __attribute__((noinline)) void record(void* address, size_t requested, size_t block_size, void* from) {
  uintptr_t frames[DEPTH + SKIP];
  struct walk walk = {frames, 0};
  int saved = errno, first = 0;
  busy = true;
  _Unwind_Backtrace(step, &walk);
  busy = false;
  /* Leave out this library's own frames. */
  while (first < SKIP && first < walk.count && frames[first] != (uintptr_t)from) first++;
  if (first == SKIP || first >= walk.count) { /* no unwind information */
    first = 0;
    frames[0] = (uintptr_t)from;
    walk.count = 1;
  }
  int depth = walk.count - first < DEPTH ? walk.count - first : DEPTH;
  pthread_mutex_lock(&lock);
  if (table.block_count >= table.block_slots / 4 * 3 && table.block_slots < MAX_BLOCKS) grow_blocks();
  if (table.block_count < table.block_slots / 4 * 3) {
    struct block block = {(uintptr_t)address, requested, find_caller(block_size, frames + first, depth)};
    table.callers[block.caller].total++;
    table.callers[block.caller].total_requested += requested;
    add_block(block);
  } else {
    table.dropped++;
  }
  pthread_mutex_unlock(&lock);
  errno = saved;
}

/* Take a block that is about to be freed out of the table, and return its record. This must come
   before the free: right after it, another thread can get and record the same address. */
static __attribute__((noinline)) struct block take_block(uintptr_t address) {
  struct block found = {0};
  pthread_mutex_lock(&lock);
  uint64_t slot = find_slot(address), slots = table.block_slots;
  if (table.blocks[slot].address) {
    found = table.blocks[slot];
    /* Close the gap: move back every later block that could not be found across it. */
    for (uint64_t next = (slot + 1) % slots; table.blocks[next].address; next = (next + 1) % slots) {
      uint64_t home = mix(table.blocks[next].address) % slots;
      if ((next - home) % slots >= (next - slot) % slots) { /* slots is a power of two */
        table.blocks[slot] = table.blocks[next];
        slot = next;
      }
    }
    table.blocks[slot].address = 0;
    table.block_count--;
    atomic_fetch_sub_explicit(&filter[mix(address) % FILTER], 1, memory_order_relaxed);
    count_live(found, false);
  }
  pthread_mutex_unlock(&lock);
  return found;
}

static inline struct block forget(void* address) {
  if (address && atomic_load_explicit(&ready, memory_order_relaxed) &&
      atomic_load_explicit(&filter[mix((uintptr_t)address) % FILTER], memory_order_relaxed))
    return take_block((uintptr_t)address);
  return (struct block){0};
}

/* The next library's function of the same name. */
#define NEXT(name)                                                                  \
  ({                                                                                \
    static _Atomic(void*) cached;                                                   \
    void* function = atomic_load_explicit(&cached, memory_order_relaxed);           \
    if (__builtin_expect(!function, 0)) {                                           \
      function = dlsym(RTLD_NEXT, #name);                                           \
      if (!function) abort();                                                       \
      atomic_store_explicit(&cached, function, memory_order_relaxed);               \
    }                                                                               \
    (__typeof__(&name))function;                                                    \
  })

#define EXPORT __attribute__((visibility("default")))
#define ALLOCATED(address, size)                                                    \
  do {                                                                              \
    void* block_ = (address);                                                       \
    size_t size_ = (size);                                                          \
    if (block_ && due(size_))                                                       \
      record(block_, size_, NEXT(malloc_usable_size)(block_), __builtin_return_address(0)); \
  } while (0)

EXPORT size_t malloc_usable_size(void* address) { return NEXT(malloc_usable_size)(address); }

EXPORT void* malloc(size_t size) {
  void* address = NEXT(malloc)(size);
  ALLOCATED(address, size);
  return address;
}

EXPORT void* calloc(size_t count, size_t size) {
  void* address = NEXT(calloc)(count, size);
  ALLOCATED(address, count * size);
  return address;
}

/* What moved or changed size counts as freed and allocated again, by whoever did that. */
#define REALLOCATE(address, bytes, call)         \
  size_t wanted = (bytes);                       \
  struct block before = forget(address);         \
  void* moved = (call);                          \
  if (moved) {                                   \
    ALLOCATED(moved, wanted);                    \
  } else if (before.address && wanted) {         \
    pthread_mutex_lock(&lock);                   \
    add_block(before);                           \
    pthread_mutex_unlock(&lock);                 \
  }                                              \
  return moved

EXPORT void* realloc(void* address, size_t size) { REALLOCATE(address, size, NEXT(realloc)(address, size)); }

EXPORT void* reallocarray(void* address, size_t count, size_t size) {
  REALLOCATE(address, count * size, NEXT(reallocarray)(address, count, size));
}

EXPORT int posix_memalign(void** result, size_t alignment, size_t size) {
  int error = NEXT(posix_memalign)(result, alignment, size);
  if (!error) ALLOCATED(*result, size);
  return error;
}

EXPORT void* aligned_alloc(size_t alignment, size_t size) {
  void* address = NEXT(aligned_alloc)(alignment, size);
  ALLOCATED(address, size);
  return address;
}

EXPORT void* memalign(size_t alignment, size_t size) {
  void* address = NEXT(memalign)(alignment, size);
  ALLOCATED(address, size);
  return address;
}

EXPORT void free(void* address) {
  forget(address);
  NEXT(free)(address);
}

/* The C++ operators, by their mangled names; rimalloc has its own, which do not call `malloc`. */
#define NEW(name, parameters, arguments)          \
  EXPORT void* name parameters;                   \
  void* name parameters {                         \
    void* address = NEXT(name) arguments;         \
    ALLOCATED(address, size);                     \
    return address;                               \
  }
#define DELETE(name, parameters, arguments)       \
  EXPORT void name parameters;                    \
  void name parameters {                          \
    forget(address);                              \
    NEXT(name) arguments;                         \
  }
#define NEW_AND_DELETE(new, delete)                                                                                \
  NEW(new##m, (size_t size), (size))                                                                               \
  NEW(new##mRKSt9nothrow_t, (size_t size, const void* tag), (size, tag))                                           \
  NEW(new##mSt11align_val_t, (size_t size, size_t alignment), (size, alignment))                                   \
  NEW(new##mSt11align_val_tRKSt9nothrow_t, (size_t size, size_t alignment, const void* tag), (size, alignment, tag)) \
  DELETE(delete, (void* address), (address))                                                                       \
  DELETE(delete##m, (void* address, size_t size), (address, size))                                                 \
  DELETE(delete##RKSt9nothrow_t, (void* address, const void* tag), (address, tag))                                 \
  DELETE(delete##St11align_val_t, (void* address, size_t alignment), (address, alignment))                         \
  DELETE(delete##mSt11align_val_t, (void* address, size_t size, size_t alignment), (address, size, alignment))     \
  DELETE(delete##St11align_val_tRKSt9nothrow_t, (void* address, size_t alignment, const void* tag), (address, alignment, tag))
NEW_AND_DELETE(_Znw, _ZdlPv)
NEW_AND_DELETE(_Zna, _ZdaPv)

static void before_fork(void) { pthread_mutex_lock(&lock); }
static void after_fork(void) { pthread_mutex_unlock(&lock); }

/* Linked with `-z initfirst`, so that it sees what other libraries allocate as they start. That is
   also before the C library knows the environment, so `getenv` would find nothing. */
static __attribute__((constructor)) void start(int count, char** arguments, char** environment) {
  static const char name[] = "HEAPVIEW_INTERVAL=";
  (void)count, (void)arguments;
  table.interval = 1 << 16;
  for (; *environment; environment++)
    if (!strncmp(*environment, name, sizeof name - 1)) table.interval = strtoull(*environment + sizeof name - 1, NULL, 10);
  table.callers = reserve(CALLERS * sizeof *table.callers);
  table.caller_count = 1;
  table.blocks = reserve(FIRST_BLOCKS * sizeof *table.blocks);
  table.block_slots = FIRST_BLOCKS;
  caller_index = reserve(2 * CALLERS * sizeof *caller_index);
  filter = reserve(FILTER * sizeof *filter);
  pthread_atfork(before_fork, after_fork, after_fork);
  atomic_store_explicit(&ready, true, memory_order_release);
}
