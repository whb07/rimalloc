/* Records who allocates, and which calls are slow: preloaded in front of rimalloc by `heapview.py
   --callers` and `--slow`, which reads `table` below from outside, also from a core dump. The
   allocator itself is not changed.

   One allocation is recorded for every HEAPVIEW_INTERVAL bytes on average, at random, so a block
   of `size` bytes is recorded with probability 1 - exp(-size / interval), whatever the program's
   pattern; an interval of 1 records every block, and 0 none. A recorded block is forgotten when it
   is freed. Its call stack comes from the unwinder and needs no frame pointers.

   With HEAPVIEW_SLOW set, every call is timed. The times are counted by size, and the slowest calls
   are kept with their call stacks and what the kernel did meanwhile. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <malloc.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>
#include <unwind.h>

enum {
  DEPTH = 48,             /* frames kept of a call stack */
  CALLERS = 1 << 16,      /* call stacks and block sizes; once full, the rest counts as caller 0 */
  FIRST_BLOCKS = 1 << 12, /* slots for recorded blocks; doubled when three quarters are used, up to */
  MAX_BLOCKS = 1 << 22,
  FILTER = 1 << 20,
  SKIP = 4,               /* frames of this library that can precede the caller's */
  STEPS = 16,             /* parts of each power of two in which times are counted, so to 1/16 */
  TIMES = 40 * STEPS,
  SHARDS = 64,            /* threads that count without sharing cache lines */
  SLOWEST = 128,
  SLOW = 1000,            /* ns: faster calls are never kept */
  USAGE_AGE = 10000,      /* ns: how old a thread's page fault and switch counts may be before a call */
};
enum kind { ALLOCATE, REALLOCATE, FREE, KINDS };
enum system { MMAP, MUNMAP, MADVISE, MPROTECT, SYSTEMS };

/* One call stack that allocates blocks of one size. Caller 0 has the blocks of any size whose call
   stacks were too many to keep, and counts their sizes instead of the bytes asked for. */
struct caller {
  uint64_t block_size;
  uint64_t live, live_requested; /* recorded blocks that are not freed, and the bytes asked for */
  uint64_t hash;
  uint64_t depth;
  uintptr_t frames[DEPTH];
};

struct block {
  uintptr_t address; /* 0: a free slot */
  uint64_t requested;
  uint64_t caller;
};

/* How long calls took. */
struct shard {
  _Atomic uint64_t calls[KINDS][TIMES];
  _Atomic uint64_t time[KINDS];
} __attribute__((aligned(64)));

struct slow {
  uint64_t duration; /* ns; 0 while the rest is written */
  uint64_t began;    /* CLOCK_MONOTONIC, ns */
  uint64_t kind, requested, thread;
  uint64_t faults, waits;               /* page faults; times the thread gave up its processor, for a lock or the kernel */
  uint64_t system_calls, system_time[SYSTEMS];
  uint64_t depth;
  uintptr_t frames[DEPTH];
};

static struct {
  char magic[16]; /* change the digits when the reader must change with this table */
  /* These stay the same from the start on. They keep `shard`, which every call reads, on another
     cache line than what changes. */
  struct shard* shard; /* null: calls are not timed */
  uint64_t interval;
  struct caller* callers;
  struct slow* slow[2]; /* the slowest calls; second, those that the scheduler interrupted */
  uint64_t clock_cost;  /* ns that every time includes */
  uint64_t caller_size, block_size, shard_size, slow_size;
  uint64_t kinds, times, steps, shard_slots, slow_slots;
  /* These change. */
  uint64_t caller_count, block_slots, block_count;
  struct block* blocks;
  uint64_t dropped; /* recorded too many blocks: these are missing */
  uint64_t slow_count[2];
  uint64_t shards; /* used so far; more than `shard_slots` if threads share them */
} table = {.magic = "rimalloc-call-03", .caller_size = sizeof(struct caller), .block_size = sizeof(struct block),
           .shard_size = sizeof(struct shard), .slow_size = sizeof(struct slow), .kinds = KINDS, .times = TIMES,
           .steps = STEPS, .shard_slots = SHARDS, .slow_slots = SLOWEST};
_Static_assert(offsetof(__typeof__(table), caller_count) - offsetof(__typeof__(table), shard) >= 64, "on one cache line");

/* How many recorded blocks have an address with this hash. Nearly every `free` finds a 0 here
   and needs no lock. */
static _Atomic uint16_t* filter;
static uint32_t* caller_index; /* a hash table of positions in `table.callers`; 0 is free */
/* On a cache line of its own: every call reads the variables around it. */
static struct { pthread_mutex_t mutex; } __attribute__((aligned(64))) lock = {PTHREAD_MUTEX_INITIALIZER};
static _Atomic bool ready;

#define LOCAL static __thread __attribute__((tls_model("initial-exec")))
LOCAL int64_t countdown; /* bytes until this thread's next recorded allocation */
LOCAL uint64_t random_state;
LOCAL bool busy; /* recording: what the unwinder allocates is not recorded */
LOCAL bool inside; /* a timed call */
LOCAL uint64_t system_calls, system_time[SYSTEMS]; /* in this timed call */
LOCAL struct shard* own_shard;
LOCAL struct {
  uint64_t taken;
  long faults, waits, interruptions;
} usage; /* this thread's, at some time before the timed call */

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
  if (!table.interval) {
    countdown = INT64_MAX;
    return false;
  }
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

/* The call stack from the return address `from` on, without this library's own frames before it;
   returns its depth. */
static int walk_stack(uintptr_t frames[DEPTH + SKIP], void* from) {
  struct walk walk = {frames, 0};
  int first = 0;
  busy = true;
  _Unwind_Backtrace(step, &walk);
  busy = false;
  while (first < SKIP && first < walk.count && frames[first] != (uintptr_t)from) first++;
  if (first == SKIP || first >= walk.count) { /* no unwind information */
    frames[0] = (uintptr_t)from;
    return 1;
  }
  int depth = walk.count - first < DEPTH ? walk.count - first : DEPTH;
  memmove(frames, frames + first, (size_t)depth * sizeof *frames);
  return depth;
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
  int saved = errno, depth = walk_stack(frames, from);
  pthread_mutex_lock(&lock.mutex);
  if (table.block_count >= table.block_slots / 4 * 3 && table.block_slots < MAX_BLOCKS) grow_blocks();
  if (table.block_count < table.block_slots / 4 * 3) {
    struct block block = {(uintptr_t)address, requested, find_caller(block_size, frames, depth)};
    if (!block.caller) block.requested = block_size;
    add_block(block);
  } else {
    table.dropped++;
  }
  pthread_mutex_unlock(&lock.mutex);
  errno = saved;
}

/* Take a block that is about to be freed out of the table, and return its record. This must come
   before the free: right after it, another thread can get and record the same address. */
static __attribute__((noinline)) struct block take_block(uintptr_t address) {
  struct block found = {0};
  pthread_mutex_lock(&lock.mutex);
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
  pthread_mutex_unlock(&lock.mutex);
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

static uint64_t clock_now(void) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (uint64_t)now.tv_sec * 1000000000 + (uint64_t)now.tv_nsec;
}

static __attribute__((noinline)) void take_usage(uint64_t now) {
  struct rusage used;
  getrusage(RUSAGE_THREAD, &used);
  usage.taken = now;
  usage.faults = used.ru_minflt + used.ru_majflt;
  usage.waits = used.ru_nvcsw;
  usage.interruptions = used.ru_nivcsw;
}

/* Begin to time a call, unless it is part of another; returns 0 if it is not timed. The kernel's
   counts for this thread are read only when the last ones are old, because that costs far more
   than most calls. So what happened up to USAGE_AGE before a call can count as part of it. */
static inline uint64_t begin(void) {
  if (__builtin_expect(!table.shard, 1) || inside || busy) return 0;
  uint64_t now = clock_now();
  if (now - usage.taken > USAGE_AGE) {
    take_usage(now);
    now = clock_now();
  }
  inside = true;
  system_calls = 0;
  return now;
}

/* Where a call that took this long belongs: a free place, or that of the fastest one kept if that
   was faster, or SLOWEST if none. `lock` is held. */
static uint64_t slow_place(int list, uint64_t duration) {
  if (table.slow_count[list] < SLOWEST) return table.slow_count[list];
  uint64_t place = 0;
  for (uint64_t i = 1; i < SLOWEST; i++)
    if (table.slow[list][i].duration < table.slow[list][place].duration) place = i;
  return duration > table.slow[list][place].duration ? place : SLOWEST;
}

/* Keep a call if it is among the slowest. Those that the scheduler interrupted are kept apart:
   their time says nothing about the allocator, and they would hide the others. */
static __attribute__((noinline)) void keep_slow(uint64_t began, uint64_t duration, enum kind kind, size_t requested, void* from) {
  uintptr_t frames[DEPTH + SKIP];
  long faults = usage.faults, waits = usage.waits, interruptions = usage.interruptions;
  take_usage(began + duration);
  int list = usage.interruptions != interruptions, saved = errno;
  pthread_mutex_lock(&lock.mutex);
  uint64_t place = slow_place(list, duration);
  pthread_mutex_unlock(&lock.mutex);
  if (place == SLOWEST) return;
  int depth = walk_stack(frames, from);
  pthread_mutex_lock(&lock.mutex);
  place = slow_place(list, duration); /* other threads kept theirs meanwhile */
  if (place == SLOWEST) {
    pthread_mutex_unlock(&lock.mutex);
    errno = saved;
    return;
  }
  if (place == table.slow_count[list]) table.slow_count[list]++;
  struct slow* slow = &table.slow[list][place];
  __atomic_store_n(&slow->duration, 0, __ATOMIC_SEQ_CST);
  slow->began = began;
  slow->kind = kind;
  slow->requested = requested;
  slow->thread = (uint64_t)gettid();
  slow->faults = (uint64_t)(usage.faults - faults);
  slow->waits = (uint64_t)(usage.waits - waits);
  slow->system_calls = system_calls;
  for (int i = 0; i < SYSTEMS; i++) slow->system_time[i] = system_calls ? system_time[i] : 0;
  slow->depth = (uint64_t)depth;
  memcpy(slow->frames, frames, (size_t)depth * sizeof *frames);
  __atomic_store_n(&slow->duration, duration, __ATOMIC_SEQ_CST);
  pthread_mutex_unlock(&lock.mutex);
  errno = saved;
}

static inline void finish(uint64_t* began, enum kind kind, size_t requested, void* from) {
  if (!*began) return;
  uint64_t duration = clock_now() - *began, time = duration < STEPS ? STEPS : duration;
  int power = 63 - __builtin_clzll(time); /* at least 4, for 16 steps */
  uint64_t index = (uint64_t)(power - 4) * STEPS + (time >> (power - 4)) - STEPS;
  if (!own_shard) own_shard = &table.shard[__atomic_fetch_add(&table.shards, 1, __ATOMIC_RELAXED) % SHARDS];
  atomic_fetch_add_explicit(&own_shard->calls[kind][index < TIMES ? index : TIMES - 1], 1, memory_order_relaxed);
  atomic_fetch_add_explicit(&own_shard->time[kind], duration, memory_order_relaxed);
  if (__builtin_expect(duration >= SLOW, 0)) keep_slow(*began, duration, kind, requested, from);
}

/* However the call ends: `operator new` can throw. */
static inline void leave(uint64_t* began) {
  if (*began) inside = false;
}

/* Time the rest of the enclosing function up to `TIMED_UNTIL_HERE`. */
#define TIMED __attribute__((cleanup(leave))) uint64_t began = begin()
#define TIMED_UNTIL_HERE(kind, size) finish(&began, kind, size, __builtin_return_address(0))

#define EXPORT __attribute__((visibility("default")))
#define ALLOCATED(address, size)                                                    \
  do {                                                                              \
    void* block_ = (address);                                                       \
    size_t size_ = (size);                                                          \
    if (block_ && due(size_))                                                       \
      record(block_, size_, NEXT(malloc_usable_size)(block_), __builtin_return_address(0)); \
  } while (0)
/* A function that allocates `size` bytes with `call`. */
#define ALLOCATE_WITH(call, size)                                                   \
  TIMED;                                                                            \
  void* address = (call);                                                           \
  TIMED_UNTIL_HERE(ALLOCATE, size);                                                 \
  ALLOCATED(address, size);                                                         \
  return address

/* System calls that the allocator makes in a timed call. */
#define SYSTEM(system, type, name, parameters, arguments)                           \
  EXPORT type name parameters {                                                     \
    if (!inside) return NEXT(name) arguments;                                       \
    uint64_t began = clock_now();                                                   \
    type result = NEXT(name) arguments;                                             \
    if (!system_calls++) memset(system_time, 0, sizeof system_time);                \
    system_time[system] += clock_now() - began;                                     \
    return result;                                                                  \
  }
SYSTEM(MMAP, void*, mmap, (void* at, size_t size, int access, int flags, int file, off_t offset), (at, size, access, flags, file, offset))
SYSTEM(MUNMAP, int, munmap, (void* at, size_t size), (at, size))
SYSTEM(MADVISE, int, madvise, (void* at, size_t size, int advice), (at, size, advice))
SYSTEM(MPROTECT, int, mprotect, (void* at, size_t size, int access), (at, size, access))

EXPORT void* malloc(size_t size) { ALLOCATE_WITH(NEXT(malloc)(size), size); }

EXPORT void* calloc(size_t count, size_t size) { ALLOCATE_WITH(NEXT(calloc)(count, size), count * size); }

/* What moved or changed size counts as freed and allocated again, by whoever did that. */
#define REALLOCATE(address, bytes, call)         \
  size_t wanted = (bytes);                       \
  struct block before = forget(address);         \
  TIMED;                                         \
  void* moved = (call);                          \
  TIMED_UNTIL_HERE(REALLOCATE, wanted);          \
  if (moved) {                                   \
    ALLOCATED(moved, wanted);                    \
  } else if (before.address && wanted) {         \
    pthread_mutex_lock(&lock.mutex);                   \
    add_block(before);                           \
    pthread_mutex_unlock(&lock.mutex);                 \
  }                                              \
  return moved

EXPORT void* realloc(void* address, size_t size) { REALLOCATE(address, size, NEXT(realloc)(address, size)); }

EXPORT void* reallocarray(void* address, size_t count, size_t size) {
  REALLOCATE(address, count * size, NEXT(reallocarray)(address, count, size));
}

EXPORT int posix_memalign(void** result, size_t alignment, size_t size) {
  TIMED;
  int error = NEXT(posix_memalign)(result, alignment, size);
  TIMED_UNTIL_HERE(ALLOCATE, size);
  if (!error) ALLOCATED(*result, size);
  return error;
}

EXPORT void* aligned_alloc(size_t alignment, size_t size) { ALLOCATE_WITH(NEXT(aligned_alloc)(alignment, size), size); }

EXPORT void* memalign(size_t alignment, size_t size) { ALLOCATE_WITH(NEXT(memalign)(alignment, size), size); }

EXPORT void* valloc(size_t size) { ALLOCATE_WITH(NEXT(valloc)(size), size); }

EXPORT void* pvalloc(size_t size) { ALLOCATE_WITH(NEXT(pvalloc)(size), size); }

/* The size of a slow free is not known: looking it up would load what the free then needs. */
#define FREE_WITH(call)                          \
  forget(address);                               \
  TIMED;                                         \
  call;                                          \
  TIMED_UNTIL_HERE(FREE, 0)

EXPORT void free(void* address) { FREE_WITH(NEXT(free)(address)); }

/* The C++ operators, by their mangled names; rimalloc has its own, which do not call `malloc`. */
#define NEW(name, parameters, arguments)          \
  EXPORT void* name parameters;                   \
  void* name parameters { ALLOCATE_WITH(NEXT(name) arguments, size); }
#define DELETE(name, parameters, arguments)       \
  EXPORT void name parameters;                    \
  void name parameters { FREE_WITH(NEXT(name) arguments); }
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

static void before_fork(void) { pthread_mutex_lock(&lock.mutex); }
static void after_fork(void) { pthread_mutex_unlock(&lock.mutex); }
/* A child has its parent's blocks, but has made no calls yet. */
static void after_fork_in_child(void) {
  if (table.shard) {
    memset(table.shard, 0, (table.shards < SHARDS ? table.shards : SHARDS) * sizeof *table.shard);
    table.slow_count[0] = table.slow_count[1] = 0;
  }
  after_fork();
}

/* Linked with `-z initfirst`, so that it sees what other libraries allocate as they start. That is
   also before the C library knows the environment, so `getenv` would find nothing. */
static __attribute__((constructor)) void start(int count, char** arguments, char** environment) {
  static const char interval[] = "HEAPVIEW_INTERVAL=", slow[] = "HEAPVIEW_SLOW=";
  (void)count, (void)arguments;
  table.interval = 1 << 16;
  for (; *environment; environment++) {
    if (!strncmp(*environment, interval, sizeof interval - 1))
      table.interval = strtoull(*environment + sizeof interval - 1, NULL, 10);
    if (!strncmp(*environment, slow, sizeof slow - 1) && !table.shard) {
      table.slow[0] = reserve(2 * SLOWEST * sizeof *table.slow[0]);
      table.slow[1] = table.slow[0] + SLOWEST;
      uint64_t first = clock_now();
      for (int i = 0; i < 1000; i++) clock_now();
      table.clock_cost = (clock_now() - first) / 1001;
      table.shard = reserve(SHARDS * sizeof *table.shard); /* from here on, calls are timed */
    }
  }
  table.callers = reserve(CALLERS * sizeof *table.callers);
  table.caller_count = 1;
  table.blocks = reserve(FIRST_BLOCKS * sizeof *table.blocks);
  table.block_slots = FIRST_BLOCKS;
  caller_index = reserve(2 * CALLERS * sizeof *caller_index);
  filter = reserve(FILTER * sizeof *filter);
  pthread_atfork(before_fork, after_fork, after_fork_in_child);
  atomic_store_explicit(&ready, true, memory_order_release);
}
