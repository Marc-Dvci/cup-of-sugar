/* talk serve PORT | talk ask ADDRESS PORT SECONDS CONNECTIONS: conversations over TCP, checked. Each connection stays open from the first word to the last;
 * every question carries its number and bytes made of it, the server answers with others made of the same, and the asker checks each. At the end: how many
 * answers, how many wrong, how many connections broke, and the longest any answer took. SIGTERM ends the asking before its time. */
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#define MOST 4096
struct head { uint64_t number; uint32_t size, kind; };
static uint64_t mix(uint64_t v) { v ^= v >> 30; v *= 0xbf58476d1ce4e5b9ull; v ^= v >> 27; return v * 0x94d049bb133111ebull; }
static void make(uint8_t *b, uint32_t n, uint64_t of) { for (uint32_t i = 0; i < n; i++) b[i] = mix(of + i / 8) >> (i % 8 * 8); }
static int all(int s, void *b, size_t n, int out) { for (size_t d = 0; d < n;) { ssize_t r = out ? send(s, (char *)b + d, n - d, MSG_NOSIGNAL) : recv(s, (char *)b + d, n - d, 0); if (r <= 0) { if (r < 0 && errno == EINTR) continue; return -1; } d += r; } return 0; }
static uint64_t now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000ull + t.tv_nsec / 1000; }
struct each { uint64_t answers, wrong, broke, longest; };
static volatile uint64_t *until;
static void stop(int s) { *until = s = 0; }
int main(int c, char **v) {
	int one = 1; struct sockaddr_in a = { .sin_family = AF_INET };
	if (!strcmp(v[1], "serve")) {
		int l = socket(AF_INET, SOCK_STREAM, 0); setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, 4); a.sin_port = htons(atoi(v[2])); if (bind(l, (void *)&a, sizeof a) || listen(l, 64)) return perror("listen"), 1;
		for (;;) { int s = accept(l, 0, 0); if (s < 0) continue; if (fork()) { close(s); while (waitpid(-1, 0, WNOHANG) > 0); continue; }
			setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, 4); struct head h; uint8_t b[MOST], want[MOST];
			while (!all(s, &h, sizeof h, 0)) { if (h.size > MOST || all(s, b, h.size, 0)) break; make(want, h.size, h.number); h.kind = memcmp(b, want, h.size) != 0; make(b, h.size, ~h.number); if (all(s, &h, sizeof h, 1) || all(s, b, h.size, 1)) break; }
			_exit(0); }
	}
	int secs = atoi(v[4]), n = atoi(v[5]); struct each *e = mmap(0, n * sizeof *e, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0); until = mmap(0, 4096, 3, MAP_SHARED | MAP_ANONYMOUS, -1, 0); *until = now() + secs * 1000000ull; a.sin_port = htons(atoi(v[3])); inet_pton(AF_INET, v[2], &a.sin_addr);
	for (int i = 0; i < n; i++) if (!fork()) {
		struct each *m = e + i; int s = socket(AF_INET, SOCK_STREAM, 0); if (connect(s, (void *)&a, sizeof a)) { m->broke = 1; perror("connect"); _exit(1); } setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, 4);
		uint8_t b[MOST], want[MOST]; for (uint64_t k = mix(i + 1); now() < *until; k++) {
			struct head h = { k, 8 + mix(k) % (MOST - 8), 0 }; uint64_t at = now(); make(b, h.size, k); if (all(s, &h, sizeof h, 1) || all(s, b, h.size, 1) || all(s, &h, sizeof h, 0) || h.size > MOST || all(s, b, h.size, 0)) { m->broke = 1; perror("talk"); _exit(1); }
			make(want, h.size, ~k); if (h.kind || h.number != k || memcmp(b, want, h.size)) m->wrong++; m->answers++; uint64_t took = now() - at; if (took > m->longest) m->longest = took; }
		_exit(0); }
	signal(SIGTERM, stop); while (wait(0) > 0 || errno == EINTR); struct each t = { 0 }; for (int i = 0; i < n; i++) { t.answers += e[i].answers; t.wrong += e[i].wrong; t.broke += e[i].broke; if (e[i].longest > t.longest) t.longest = e[i].longest; }
	printf("TALK over: %d connections, %lu answers, %lu wrong, %lu broke, the longest answer took %lu us\n", n, t.answers, t.wrong, t.broke, t.longest); return t.wrong || t.broke;
}
