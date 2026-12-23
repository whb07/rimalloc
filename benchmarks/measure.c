/* measure OUTPUT LIBRARY PROGRAM ARGS... : run a program with LIBRARY preloaded ("-" for none)
   and write "cycles instructions cache_misses tlb_misses user_us system_us peak_kib minor_faults
   major_faults status".

   measure -p PID : count in a running process instead, until standard input ends. Prints an empty
   line once it counts, and at the end the first four of these numbers.

   A process starts with the peak memory of whatever forked it, so a launcher written in Python,
   or `perf stat`, hides the peak of any program smaller than itself. This one is tiny. The counts
   include child processes; cycles also include the kernel's, for page faults, where that is
   allowed (perf_event_paranoid below 2).

   What a miss is depends on the processor. On AMD's Zen, cache misses are reads that miss the L2
   cache, and on Intel those that miss the last cache before memory. TLB misses are loads that need
   a walk through the page tables. ARM counts what misses the first cache and the first TLB.

   A count is 0 if it is not known: where counting is not allowed, or if the processor has too few
   free counters for all of these. The kernel then takes turns, and the count would be a part. */
#define _GNU_SOURCE
#include <dirent.h>
#include <linux/perf_event.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

enum { CYCLES, COUNTS = 4, MAX_THREADS = 200 };

/* The first two get their counters before the others do. */
static const struct { uint32_t type; int first; uint64_t event; } counts[COUNTS] = {
  {PERF_TYPE_HARDWARE, 1, PERF_COUNT_HW_CPU_CYCLES},
  {PERF_TYPE_HARDWARE, 1, PERF_COUNT_HW_INSTRUCTIONS},
  {PERF_TYPE_HARDWARE, 0, PERF_COUNT_HW_CACHE_MISSES},
  {PERF_TYPE_HW_CACHE, 0, PERF_COUNT_HW_CACHE_DTLB | PERF_COUNT_HW_CACHE_OP_READ << 8 | PERF_COUNT_HW_CACHE_RESULT_MISS << 16},
};
static int files[MAX_THREADS][COUNTS];
static int threads;

/* Count in this thread, and in the threads and processes it starts from now on. */
static void count(pid_t thread, int from_exec) {
  for (int i = 0; i < COUNTS; i++) {
    struct perf_event_attr attr;
    memset(&attr, 0, sizeof attr);
    attr.size = sizeof attr;
    attr.type = counts[i].type;
    attr.config = counts[i].event;
    attr.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;
    attr.inherit = attr.exclude_hv = 1;
    attr.disabled = attr.enable_on_exec = from_exec;
    attr.pinned = counts[i].first;
    attr.exclude_kernel = i != CYCLES;
    int file = (int)syscall(SYS_perf_event_open, &attr, thread, -1, -1, PERF_FLAG_FD_CLOEXEC);
    if (file < 0 && i == CYCLES) {
      attr.exclude_kernel = 1;
      file = (int)syscall(SYS_perf_event_open, &attr, thread, -1, -1, PERF_FLAG_FD_CLOEXEC);
    }
    files[threads][i] = file;
  }
  threads++;
}

static unsigned long long value(int i) {
  unsigned long long sum = 0;
  for (int thread = 0; thread < threads; thread++) {
    struct { uint64_t count, enabled, running; } seen;
    int file = files[thread][i];
    if (file < 0 || read(file, &seen, sizeof seen) != sizeof seen || seen.running != seen.enabled) return 0;
    sum += seen.count;
  }
  return sum;
}

static void write_counts(FILE* output) {
  for (int i = 0; i < COUNTS; i++) fprintf(output, "%llu ", value(i));
}

static int attach(const char* pid) {
  char path[64], byte;
  snprintf(path, sizeof path, "/proc/%s/task", pid);
  DIR* directory = opendir(path);
  if (!directory) return 125;
  for (struct dirent* entry; (entry = readdir(directory));) {
    if (entry->d_name[0] == '.') continue;
    if (threads == MAX_THREADS) return 125;
    count(atoi(entry->d_name), 0);
  }
  closedir(directory);
  puts("");
  fflush(stdout);
  while (read(0, &byte, 1) > 0) {}
  write_counts(stdout);
  return puts("") < 0;
}

int main(int argc, char** argv) {
  int go[2], status;
  char byte = 0;
  struct rusage usage;
  if (argc == 3 && !strcmp(argv[1], "-p")) return attach(argv[2]);
  if (argc < 4 || pipe(go)) return 125;
  pid_t pid = fork();
  if (pid < 0) return 125;
  if (pid == 0) {
    close(go[1]);
    if (read(go[0], &byte, 1) != 1) _exit(125);
    close(go[0]);
    if (strcmp(argv[2], "-")) setenv("LD_PRELOAD", argv[2], 1);
    execvp(argv[3], argv + 3);
    _exit(127);
  }
  count(pid, 1);
  if (write(go[1], &byte, 1) != 1 || wait4(pid, &status, 0, &usage) != pid) return 125;
  FILE* output = fopen(argv[1], "w");
  if (!output) return 125;
  write_counts(output);
  fprintf(output, "%lld %lld %ld %ld %ld %d\n",
          usage.ru_utime.tv_sec * 1000000LL + usage.ru_utime.tv_usec,
          usage.ru_stime.tv_sec * 1000000LL + usage.ru_stime.tv_usec, usage.ru_maxrss,
          usage.ru_minflt, usage.ru_majflt, status);
  return fclose(output) ? 125 : 0;
}
