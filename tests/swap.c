/* swap SECONDS JOBS MB: each job has MB of memory, more than its share of what there is, so that Linux keeps taking pages out to disk and back. It
 * reads a page first, checks that it is as the job last wrote it, and only then writes it: the write is known by the processor's own mark alone. A
 * page whose mark was lost is dropped as clean, and comes back as it was before. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#define W 512
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
int main(int c, char **v) {
	double secs = atof(v[1]); int jobs = atoi(v[2]); size_t pages = atol(v[3]) * 256;
	uint64_t *out = mmap(0, 4096 * 2, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0); mlock(out, 8192);
	for (int j = 0; j < jobs; j++) if (!fork()) {
		uint64_t *m = mmap(0, pages * 4096, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), x = 88172645463325252ull * (j + 1), turns = 0, wrong = 0;
		uint32_t *is = calloc(pages, 4); madvise(m, pages * 4096, MADV_NOHUGEPAGE); mlock(is, pages * 4);
		double s = now(), said = s;
		while (now() - s < secs) for (int i = 0; i < 200; i++, turns++) {
			x ^= x << 13; x ^= x >> 7; x ^= x << 17; size_t p = x % pages; uint64_t *q = m + p * W, want = is[p] ? is[p] * 1000003ull + p : 0;
			for (int k = 0; k < W; k += 73) if (((volatile uint64_t *)q)[k] != (want ? want + k : 0)) { if (wrong++ < 3) fprintf(stderr, "job %d page %zu word %d: %llu, not %llu (write %u)\n", j, p, k, (unsigned long long)q[k], (unsigned long long)(want ? want + k : 0), is[p]); break; }
			uint64_t next = ++is[p] * 1000003ull + p; for (int k = 0; k < W; k += 73) q[k] = next + k;
			out[j] = turns; out[64 + j] = wrong;
		}
		_exit(0);
	}
	while (wait(0) > 0); uint64_t t = 0, w = 0; for (int j = 0; j < jobs; j++) t += out[j], w += out[64 + j];
	printf("SWAP over: %llu pages checked and written, %llu wrong\n", (unsigned long long)t, (unsigned long long)w); return w > 0;
}
