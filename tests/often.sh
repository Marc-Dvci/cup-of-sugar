#!/bin/bash
# often.sh MACHINE [ROUNDS] [CPUS]: MACHINE, under sixteen video encoders and check.c, borrows CPUS processors ROUNDS times, guarded or not, and each time gives them back or, guarded, loses its
# lender. After every round it must answer, have the kernel it had, with nothing to complain of, and the checker must have found nothing. It has 16 GB, for the encoders and their films, and `jobs.sh prepare` has run in it. vx is signed in, and
# WORKER_1 and WORKER_2 say how ssh reaches the two workers' hosts, where the lender's vmm is killed.
set -u; cd "$(dirname "$0")"; vx=vx; m=$1 rounds=${2:-20} n=${3:-8}; gcc -O2 -w -static -pthread -o check check.c; gcc -O2 -w -static -o meter meter.c
kill='for p in $(pgrep -x virtax-vmm); do names=$(cat /proc/$p/task/*/comm); case "$names" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) sudo kill -9 $p && k=1;; esac; done; [ -n "$k" ]'
in_m() { timeout 60 $vx machine exec $m -- "$@"; }; on=$($vx --json machine get $m | python3 -c "import json,sys; print(json.load(sys.stdin)['on'])")
lender=$([ "$on" = worker-1 ] && echo worker-2 || echo worker-1); at=$([ $lender = worker-2 ] && echo $WORKER_2 || echo $WORKER_1)
for f in check meter; do $vx machine fs write $m /root/$f --mode 755 < $f > /dev/null 2>&1; done; $vx machine give-back $m > /dev/null 2>&1; own=$(in_m nproc) long=$((rounds * 8 + 60))
in_m sh -c "cd /root/work && cat film.mkv > /dev/null && (setsid /root/meter 16 $long 1 'exec ffmpeg -loglevel error -y -threads 1 -stream_loop -1 -i film.mkv -c:v libx264 -preset medium -threads 1 -f null - < /dev/null' > /dev/null 2>&1 &); (setsid /root/check $long 4 > /tmp/check.out 2>&1 &)"; sleep 2
boot=$(in_m cat /proc/sys/kernel/random/boot_id); killed=0 back=0; bad() { echo "round $r: $*"; exit 1; }
for r in $(seq $rounds); do
    how=$((RANDOM % 3)); $vx machine borrow $m --from $lender --cpus $n $([ $how = 0 ] && echo --unguarded) > /dev/null || bad "it does not borrow"
    for i in $(seq 100); do has=$(in_m nproc 2>/dev/null); [ "$has" = $((own + n)) ] && break; [ -z "$has" ] && break; sleep 0.05; done; [ "$has" = $((own + n)) ] || bad "${has:-no answer}, not $((own + n)) processors"
    sleep $((RANDOM % 2)).$((RANDOM % 10))
    if [ $how = 1 ]; then ssh $at "$kill" || bad "no lender to kill"; killed=$((killed + 1)); sleep 0.3; else back=$((back + 1)); fi
    timeout 60 $vx machine give-back $m > /dev/null 2>&1 || bad "it does not give back"
    said=$(in_m tail -1 /tmp/check.log); case "$said" in *" 0 wrong"*) ;; *) bad "${said:-the checker says nothing}";; esac
    now=$(in_m sh -c 'cat /proc/sys/kernel/random/boot_id; dmesg | grep -cE "Oops|general protection|BUG:|WARNING:|rcu:.*stall|hung_task|segfault"'); [ "$now" = "$boot
0" ] || bad "it started again, or its kernel complains: $now"
done
echo "$rounds rounds: $back given back, the lender killed in $killed; $said"
in_m sh -c 'for p in /proc/[0-9]*; do case $(cat $p/comm 2>/dev/null) in ffmpeg|meter|check) kill -9 ${p#/proc/} 2>/dev/null;; esac; done; true'
