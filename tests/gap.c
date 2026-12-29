/* gap SECONDS MIN_US: one process on each processor does nothing but look at the clock and count. Prints every time it was held still for MIN_US or more:
 * which processor, when, for how long, and how far it had counted: what a program notices of a borrow, a give-back or a loss. */
#define _GNU_SOURCE
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
struct gap { uint64_t at, us, count; };
struct each { uint64_t count, n; struct gap gaps[2000]; };
static uint64_t now(void) { struct timespec t; clock_gettime(CLOCK_REALTIME, &t); return t.tv_sec * 1000000000ull + t.tv_nsec; }
int main(int c, char **v) {
	int cpus = sysconf(_SC_NPROCESSORS_ONLN); uint64_t secs = atoi(v[1]), min = atoi(v[2]) * 1000ull;
	struct each *e = mmap(0, cpus * sizeof *e, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0); uint64_t until = now() + secs * 1000000000ull;
	for (int i = 0; i < cpus; i++) if (!fork()) {
		cpu_set_t on; CPU_ZERO(&on); CPU_SET(i, &on); sched_setaffinity(0, sizeof on, &on); struct each *m = e + i; uint64_t last = now(), t;
		while ((t = now()) < until) { if (t - last >= min && m->n < 2000) m->gaps[m->n++] = (struct gap){ last, (t - last) / 1000, m->count }; last = t; m->count++; }
		_exit(0);
	}
	while (wait(0) > 0); for (int i = 0; i < cpus; i++) { printf("processor %d counted %llu, held still %llu times\n", i, (unsigned long long)e[i].count, (unsigned long long)e[i].n); for (uint64_t k = 0; k < e[i].n; k++) printf("gap %d %llu.%06llu %llu\n", i, (unsigned long long)(e[i].gaps[k].at / 1000000000), (unsigned long long)(e[i].gaps[k].at / 1000 % 1000000), (unsigned long long)e[i].gaps[k].us); }
}
