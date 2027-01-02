#!/bin/bash
# jobs.sh prepare|KIND: in a machine of the published image debian:13 with Debian's own programs. KIND's time in ms, on all the processors there are.
#   xz     one file for each job, compressed by one process each          video  one clip of 720p encoded to H.264 by each of as many processes
#   gzip   as xz, by gzip                                                     files  four times as much for gzip: four files for each process
#   build  redis from source, make -j                                      hash   openssl speed on every processor: work that touches almost no memory
#   sql    pgbench against PostgreSQL: many processes that share memory    lock   threads of one process that fight over one lock: the worst there is
set -u; J=${J:-16}; D=/root/work; mkdir -p $D; cd $D
case $1 in
prepare)
  export DEBIAN_FRONTEND=noninteractive; apt-get update -qq >/dev/null; apt-get install -y -qq --no-install-recommends xz-utils ffmpeg gcc make libc6-dev openssl curl ca-certificates postgresql pkg-config >/dev/null 2>&1
  tar cf - /usr/lib /usr/share 2>/dev/null | head -c ${XZ_MB:-48}M > one; for i in $(seq $J); do cp one xz.$i; done
  ffmpeg -loglevel error -y -f lavfi -i "mandelbrot=size=1280x720:rate=24" -t ${FILM_S:-32} -c:v libx264 -preset ultrafast -qp 0 film.mkv
  ffmpeg -loglevel error -y -ss 12 -t 4 -i film.mkv -c copy clip.mkv; for i in $(seq $J); do cp clip.mkv clip.$i.mkv; done
  curl -fsSL https://download.redis.io/releases/redis-7.2.5.tar.gz | tar xz; (cd redis-7.2.5 && make -j$(nproc) MALLOC=libc >/dev/null 2>&1)
  cat > lock.c <<'C'
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
static pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER; static long n; static int each;
static void *work(void *x) { for (int i = 0; i < each; i++) { pthread_mutex_lock(&m); n++; pthread_mutex_unlock(&m); } return 0; }
int main(int c, char **v) { int t = atoi(v[1]); each = 24000000 / t; pthread_t p[256]; for (int i = 0; i < t; i++) pthread_create(p + i, 0, work, 0); for (int i = 0; i < t; i++) pthread_join(p[i], 0); printf("%ld\n", n); }
C
  gcc -O2 -pthread -o lock lock.c
  service postgresql start >/dev/null 2>&1; sleep 2; su postgres -c "createdb bench; pgbench -q -i -s 20 bench" >/dev/null 2>&1; for x in xz ffmpeg openssl ./lock ./redis-7.2.5/src/redis-server; do command -v $x >/dev/null || { echo "no $x"; exit 1; }; done; su postgres -c 'pgbench -n -S -t 10 bench' >/dev/null 2>&1 || { echo 'no database'; exit 1; }; echo prepared | tee ready; exit ;;
esac
s=$(date +%s%N); note=
case $1 in
xz) for i in $(seq $J); do xz -6 -T1 -c xz.$i > /dev/null & done; wait ;;
gzip) for i in $(seq $J); do gzip -9 -c xz.$i > /dev/null & done; wait ;;
video) for i in $(seq $J); do ffmpeg -loglevel error -y -threads 1 -stream_loop $(( ${LOOPS:-4} - 1 )) -i clip.$i.mkv -c:v libx264 -preset medium -threads 1 -f null - < /dev/null & done; wait ;;
files) for i in $(seq 0 $((J - 1))); do gzip -9 -c xz.$((i + 1)) xz.$(((i + 1) % J + 1)) xz.$(((i + 2) % J + 1)) xz.$(((i + 3) % J + 1)) > /dev/null & done; wait ;;
build) (cd redis-7.2.5 && make distclean >/dev/null 2>&1; s=$(date +%s%N); make -j$(( $(nproc) + 2 )) MALLOC=libc >/dev/null 2>&1; echo $s > ../t; [ -x src/redis-server ] || echo "NOT BUILT" >&2); s=$(cat t) ;;
hash) note="$(openssl speed -seconds 10 -bytes 16384 -multi $(nproc) sha256 2>/dev/null | awk '/^sha256/ {print $2}')" ;;
sql) service postgresql start >/dev/null 2>&1; note="$(su postgres -c "pgbench -n -S -c $(nproc) -j $(nproc) -T 8 bench" 2>/dev/null | awk '/tps/ {print int($3)" tps"}')" ;;
lock) ./lock $(nproc) >/dev/null ;;
esac
echo "$1 $(( ($(date +%s%N)-s)/1000000 )) ms $note"
