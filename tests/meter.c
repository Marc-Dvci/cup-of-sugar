/* meter JOBS LEAD SECONDS COMMAND: starts COMMAND (sh -c, %d is the job's number) JOBS times, and after LEAD seconds says how much each has read a millisecond over
 * SECONDS, its own processor time and the kernel's, and on which side it is: FIRST (environment, 8) is the first borrowed processor. It starts nothing else. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
struct at { double read, user, sys; int cpu; };
static int slurp(const char *f, char *b, int n) { int d = open(f, O_RDONLY); if (d < 0) return 0; int r = read(d, b, n - 1); close(d); b[r > 0 ? r : 0] = 0; return r; }
static pid_t child_of(pid_t p) { char f[64], b[256]; snprintf(f, 64, "/proc/%d/task/%d/children", p, p); return slurp(f, b, 256) > 0 && atoi(b) ? child_of(atoi(b)) : p; }
static struct at look(pid_t p) { struct at a = { 0 }; char f[64], b[2048]; snprintf(f, 64, "/proc/%d/io", p); if (slurp(f, b, 2048) > 0) a.read = atof(strstr(b, "rchar:") + 6);
	snprintf(f, 64, "/proc/%d/stat", p); if (slurp(f, b, 2048) > 0) { char *s = strrchr(b, ')') + 2; int i = 3; for (char *t = strtok(s, " "); t; t = strtok(0, " "), i++) { if (i == 14) a.user = atof(t); if (i == 15) a.sys = atof(t); if (i == 39) a.cpu = atoi(t); } } return a; }
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e3 + t.tv_nsec / 1e6; }
int main(int c, char **v) {
	int n = atoi(v[1]), lead = atoi(v[2]), secs = atoi(v[3]), first = getenv("FIRST") ? atoi(getenv("FIRST")) : 8; pid_t p[256]; struct at a[256], b[256]; setpgid(0, 0);
	for (int i = 0; i < n; i++) if (!(p[i] = fork())) { char s[4096]; snprintf(s, 4096, v[4], i + 1); execl("/bin/sh", "sh", "-c", s, (char *)0); _exit(127); }
	sleep(lead); for (int i = 0; i < n; i++) p[i] = child_of(p[i]); double s = now(); for (int i = 0; i < n; i++) a[i] = look(p[i]); sleep(secs); for (int i = 0; i < n; i++) b[i] = look(p[i]); double ms = now() - s, all = 0;
	for (int far = 0; far < 2; far++) { double t = 0, u = 0, y = 0; int m = 0; char l[4096] = ""; for (int i = 0; i < n; i++) if ((b[i].cpu >= first) == far) { double k = (b[i].read - a[i].read) / 1024 / ms; m++; t += k; u += b[i].user - a[i].user; y += b[i].sys - a[i].sys; sprintf(l + strlen(l), " %.2f", k); }
		if (m) printf("%s: %d jobs, %.1f KB/ms, %.2f each; %.0f%% in the program, %.0f%% in the kernel:%s\n", far ? "borrowed" : "own     ", m, t, t / m, u * 1000 / ms / m, y * 1000 / ms / m, l); all += t; }
	printf("all: %.1f KB/ms\n", all); fflush(stdout); signal(SIGTERM, SIG_IGN); for (int i = 0; i < n; i++) kill(p[i], SIGKILL); kill(0, SIGTERM); while (wait(0) > 0); return 0;
}
