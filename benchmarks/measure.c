/* measure OUTPUT LIBRARY PROGRAM ARGS... : run a program with LIBRARY preloaded ("-" for none)
   and write "cycles instructions user_us system_us peak_kib minor_faults major_faults status".

   A process starts with the peak memory of whatever forked it, so a launcher written in Python,
   or `perf stat`, hides the peak of any program smaller than itself. This one is tiny. The counts
   include child processes; cycles also include the kernel's, for page faults, where that is
   allowed (perf_event_paranoid below 2). They are 0 where counting is not allowed at all. */
#define _GNU_SOURCE
#include <linux/perf_event.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int counter(pid_t pid, uint64_t event, int kernel) {
  struct perf_event_attr attr;
  memset(&attr, 0, sizeof attr);
  attr.size = sizeof attr;
  attr.type = PERF_TYPE_HARDWARE;
  attr.config = event;
  attr.disabled = attr.enable_on_exec = attr.inherit = attr.exclude_hv = 1;
  attr.exclude_kernel = !kernel;
  int file = (int)syscall(SYS_perf_event_open, &attr, pid, -1, -1, PERF_FLAG_FD_CLOEXEC);
  return file < 0 && kernel ? counter(pid, event, 0) : file;
}

static unsigned long long value(int file) {
  uint64_t count = 0;
  return file >= 0 && read(file, &count, sizeof count) == sizeof count ? count : 0;
}

int main(int argc, char** argv) {
  int go[2], status;
  char byte = 0;
  struct rusage usage;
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
  int cycles = counter(pid, PERF_COUNT_HW_CPU_CYCLES, 1);
  int instructions = counter(pid, PERF_COUNT_HW_INSTRUCTIONS, 0);
  if (write(go[1], &byte, 1) != 1 || wait4(pid, &status, 0, &usage) != pid) return 125;
  FILE* output = fopen(argv[1], "w");
  if (!output) return 125;
  fprintf(output, "%llu %llu %lld %lld %ld %ld %ld %d\n", value(cycles), value(instructions),
          usage.ru_utime.tv_sec * 1000000LL + usage.ru_utime.tv_usec,
          usage.ru_stime.tv_sec * 1000000LL + usage.ru_stime.tv_usec, usage.ru_maxrss,
          usage.ru_minflt, usage.ru_majflt, status);
  return fclose(output) ? 125 : 0;
}
