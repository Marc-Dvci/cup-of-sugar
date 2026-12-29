/* check SECONDS PROCESSES: processes that share memory, locks, pipes and files, and move from processor to processor, checking all they
   read. What each did it also counts by itself: at the end the shared counts must be the sum. Prints a line a second to /tmp/check.log,
   and "CHECK over" with what was wrong at the end; it lives through whatever happens to the processors it runs on. SIGTERM ends it before its time. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#define MOST 64
#define COUNTERS 40
#define WORDS 500
struct record { pthread_mutex_t lock; uint64_t version; uint64_t words[WORDS]; };
struct shared {
	_Atomic uint64_t counters[COUNTERS]; char a[4096];
	struct record records[8]; char b[4096];
	_Atomic uint64_t clock; char c[4096];
	struct { _Atomic uint64_t added, turns, steps, wrong, back_ns, passed, taken; char pad[4040]; } each[MOST];
	_Atomic int over; pthread_mutex_t says; char last[256];
};
static struct shared *s; static int n; static uint64_t x; static int me;
static uint64_t next(void) { x ^= x << 13; x ^= x >> 7; x ^= x << 17; return x; }
static uint64_t now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000ull + t.tv_nsec; }
static void wrong(const char *f, ...) { va_list a; va_start(a, f); s->each[me].wrong++; pthread_mutex_lock(&s->says); vsnprintf(s->last, 255, f, a); pthread_mutex_unlock(&s->says); va_end(a); }
static uint64_t mix(uint64_t v) { v ^= v >> 30; v *= 0xbf58476d1ce4e5b9ull; v ^= v >> 27; return v * 0x94d049bb133111ebull; }
static void memory(void) {
	size_t words = 512 << (next() % 10); uint64_t seed = next(), *p = mmap(0, words * 8, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (p == MAP_FAILED) return;
	for (size_t i = 0; i < words; i++) p[i] = mix(seed + i);
	if (next() % 3 == 0) sched_yield();
	for (size_t i = 0; i < words; i++) if (p[i] != mix(seed + i)) { wrong("memory: word %zu of %zu is %lx", i, words, p[i]); break; }
	munmap(p, words * 8);
}
static void lock(pthread_mutex_t *m) { if (pthread_mutex_lock(m) == EOWNERDEAD) pthread_mutex_consistent(m); }
static void turn(void) {
	struct record *r = &s->records[next() % 8]; lock(&r->lock); uint64_t v = r->version;
	for (int i = 0; i < WORDS; i += 3) { if (r->words[i] != v) { wrong("record: word %d is %lu of version %lu", i, r->words[i], v); break; } }
	for (int i = 0; i < WORDS; i += 3) r->words[i] = v + 1;
	r->version = v + 1; s->each[me].turns++; pthread_mutex_unlock(&r->lock);
}
static void look(void) {
	uint64_t seen = atomic_load(&s->clock), is = now();
	if (is < seen) { uint64_t by = seen - is; if (by > s->each[me].back_ns) s->each[me].back_ns = by; }
	while (is > seen && !atomic_compare_exchange_weak(&s->clock, &seen, is));
}
static void file(void) {
	char name[64]; snprintf(name, 64, "/root/check.%d", me); uint64_t b[1024], c[1024], seed = next();
	for (int i = 0; i < 1024; i++) b[i] = mix(seed + i);
	int f = open(name, O_RDWR | O_CREAT | O_TRUNC, 0600); if (f < 0) return;
	if (write(f, b, 8192) != 8192 || fsync(f) || posix_fadvise(f, 0, 0, POSIX_FADV_DONTNEED) || pread(f, c, 8192, 0) != 8192) wrong("file: %s", strerror(errno));
	else if (memcmp(b, c, 8192)) wrong("file: it reads otherwise than it was written");
	close(f);
}
static void work(int id, int in, int out) {
	me = id; x = 88172645463325252ull * (id + 1) + time(0); uint64_t sends = 0, waits = 0; long cpus = sysconf(_SC_NPROCESSORS_CONF);
	fcntl(in, F_SETFL, O_NONBLOCK); fcntl(out, F_SETFL, O_NONBLOCK);
	while (!s->over) {
		for (int i = 0; i < 40; i++) { atomic_fetch_add(&s->counters[next() % COUNTERS], 1); s->each[me].added++; }
		if (next() % 4 == 0) turn();
		look(); if (next() % 8 == 0) memory(); if (next() % 4000 == 0) file();
		if (write(out, &sends, 8) == 8) { sends++; s->each[me].passed++; }
		uint64_t got; while (read(in, &got, 8) == 8) { if (got != waits) wrong("pipe: %lu came, not %lu", got, waits); waits = got + 1; s->each[me].taken++; }
		if (next() % 500 == 0) { cpu_set_t set; CPU_ZERO(&set); if (next() % 3) for (int c = 0; c < cpus; c++) CPU_SET(c, &set); else CPU_SET(next() % cpus, &set); sched_setaffinity(0, sizeof set, &set); }
		s->each[me].steps++;
	}
	_exit(0);
}
static volatile sig_atomic_t enough;
static void stop(int s) { enough = s; }
int main(int c, char **v) {
	int seconds = atoi(v[1]); n = atoi(v[2]); s = mmap(0, sizeof *s, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	pthread_mutexattr_t a; pthread_mutexattr_init(&a); pthread_mutexattr_setpshared(&a, PTHREAD_PROCESS_SHARED); pthread_mutexattr_setrobust(&a, PTHREAD_MUTEX_ROBUST);
	for (int i = 0; i < 8; i++) pthread_mutex_init(&s->records[i].lock, &a); pthread_mutex_init(&s->says, &a);
	int pipes[MOST][2]; for (int i = 0; i < n; i++) if (pipe(pipes[i])) return 9;
	pid_t p[MOST]; for (int i = 0; i < n; i++) if (!(p[i] = fork())) work(i, pipes[i][0], pipes[(i + 1) % n][1]);
	uint64_t before = 0; int died = 0; signal(SIGTERM, stop);
	for (int t = 0; t < seconds && !enough; t++) {
		sleep(1); uint64_t steps = 0, bad = 0, back = 0; for (int i = 0; i < n; i++) { steps += s->each[i].steps; bad += s->each[i].wrong; if (s->each[i].back_ns > back) back = s->each[i].back_ns; }
		FILE *f = fopen("/tmp/check.log", "w"); if (f) { fprintf(f, "second %d: %lu steps/s, %lu wrong, clock back %lu ns, %s\n", t, steps - before, bad, back, s->last); fclose(f); } before = steps;
	}
	s->over = 1; for (int i = 0; i < n; i++) { int st; waitpid(p[i], &st, 0); if (!WIFEXITED(st) || WEXITSTATUS(st)) { died++; printf("process %d ended by %d\n", i, st); } }
	uint64_t all = 0, added = 0, turns = 0, versions = 0, bad = 0, back = 0, steps = 0;
	for (int i = 0; i < COUNTERS; i++) all += s->counters[i]; for (int i = 0; i < 8; i++) versions += s->records[i].version;
	for (int i = 0; i < n; i++) { added += s->each[i].added; turns += s->each[i].turns; bad += s->each[i].wrong; steps += s->each[i].steps; if (s->each[i].back_ns > back) back = s->each[i].back_ns; }
	if (all != added) printf("%lu additions made, %lu there\n", added, all); if (versions != turns) printf("%lu turns made, %lu there\n", turns, versions);
	printf("CHECK over: %s: %lu steps, %lu additions, %lu turns, %lu wrong, %d died, clock back %lu ns at most %s\n", bad || died || all != added || versions != turns ? "WRONG" : "all right", steps, added, turns, bad, died, back, s->last);
	return 0;
}
