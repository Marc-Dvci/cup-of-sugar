#!/bin/bash
# talk.sh MACHINE PEER [ROUNDS] [CPUS]: PEER, another machine on the same network, keeps eight checked TCP conversations open with MACHINE, while MACHINE borrows CPUS
# processors, uses them and gives them back, ROUNDS times, and in about half of the rounds loses its lender first. Every answer is checked and counted, and each
# connection must be the same from the first word to the last. vx is signed in; WORKER_1 and WORKER_2 say how ssh reaches the two workers' hosts.
set -u; cd "$(dirname "$0")"; vx=vx; m=$1 p=$2 rounds=${3:-20} n=${4:-2}; gcc -O2 -w -static -o talk talk.c
kill='for p in $(pgrep -x virtax-vmm); do names=$(cat /proc/$p/task/*/comm); case "$names" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) sudo kill -9 $p && k=1;; esac; done; [ -n "$k" ]'
in_m() { $vx machine exec $m -- "$@"; }; on() { $vx --json machine get $m | python3 -c "import json,sys; print(json.load(sys.stdin)['on'])"; }
for x in $m $p; do $vx machine fs write $x /root/talk --mode 755 < talk > /dev/null 2>&1; done
at=$(in_m sh -c "awk '/32 host/ {print f} {f=\$2}' /proc/net/fib_trie | grep -v ^127 | head -1")
$vx machine give-back $m > /dev/null 2>&1; in_m sh -c '(setsid /root/talk serve 7000 > /dev/null 2>&1 &)'; own=$(in_m nproc); sleep 1
$vx machine exec $p -- /root/talk ask $at 7000 $((rounds * 3 + 3)) 8 > talk.out 2>&1 & bad=0 killed=0; sleep 1
for r in $(seq $rounds); do
    lender=$([ "$(on)" = worker-1 ] && echo worker-2 || echo worker-1); $vx machine borrow $m --from $lender --cpus $n > /dev/null || bad=$((bad + 1))
    for i in $(seq 60); do [ "$(in_m nproc)" = $((own + n)) ] && break; sleep 0.05; done
    [ "$(in_m nproc)" = $((own + n)) ] || { echo "round $r: $(in_m nproc) processors"; bad=$((bad + 1)); }
    if [ $((RANDOM % 2)) = 0 ]; then
        ssh $([ $lender = worker-2 ] && echo $WORKER_2 || echo $WORKER_1) "$kill" || { echo "round $r: no lender to kill"; bad=$((bad + 1)); }; killed=$((killed + 1)); sleep 0.5
    fi
    $vx machine give-back $m > /dev/null || bad=$((bad + 1)); sleep 0.$((RANDOM % 5))
done
wait; echo "$rounds rounds, the lender killed in $killed of them, $bad not as they should be"; cat talk.out; [ $bad = 0 ] && grep -q " 0 wrong, 0 broke" talk.out
