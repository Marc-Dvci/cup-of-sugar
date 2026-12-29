/* fresh PROGRAMS MB: each program writes one word to every page of MB of memory nobody has written yet, all at once; says how long all took, and what one page took a program. */
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e3 + t.tv_nsec / 1e6; }
int main(int c, char **v) {
	int n = atoi(v[1]); size_t size = atol(v[2]) << 20; volatile int *go = mmap(0, 4096, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	for (int i = 0; i < n; i++) if (!fork()) { char *m = mmap(0, size, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); madvise(m, size, MADV_NOHUGEPAGE); while (!*go) ; for (size_t at = 0; at < size; at += 4096) m[at] = 1; _exit(0); }
	usleep(200000); double s = now(); *go = 1; while (wait(0) > 0); double ms = now() - s; printf("fresh %.0f ms, %.2f us a page\n", ms, ms * 1000 / (size / 4096)); return 0; }
