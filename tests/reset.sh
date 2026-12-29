#!/bin/bash
# reset.sh MACHINE [ROUNDS] [CPUS]: the lending server itself is reset in the middle of the work, as if its power had gone: its kernel stops at once and says nothing to anyone. check.c works in
# MACHINE all along. Once the server is up again the machine borrows again by itself, and the next round begins. vx is signed in, and WORKER_1 and WORKER_2 say how ssh reaches the two workers' hosts.
# IT RESETS THE LENDER'S HOST ROUNDS TIMES.
set -u; cd "$(dirname "$0")"; vx=vx; m=$1 rounds=${2:-3} n=${3:-8} bad=0; gcc -O2 -w -static -pthread -o check check.c
in_m() { $vx machine exec $m -- "$@"; }; on=$($vx --json machine get $m | python3 -c "import json,sys; print(json.load(sys.stdin)['on'])")
lender=$([ "$on" = worker-1 ] && echo worker-2 || echo worker-1); at=$([ $lender = worker-2 ] && echo $WORKER_2 || echo $WORKER_1)
has() { for i in $(seq ${2:-1200}); do [ "$(in_m nproc 2>/dev/null)" = "$1" ] && return 0; sleep 0.1; done; echo "   NOT $1 PROCESSORS: $(in_m nproc)"; bad=$((bad + 1)); return 1; }
$vx machine give-back $m > /dev/null 2>&1; own=$(in_m nproc); $vx machine fs write $m /root/check --mode 755 < check > /dev/null 2>&1
in_m sh -c "(setsid /root/check $((rounds * 110 + 30)) 8 > /tmp/check.out 2>&1 &)"; $vx machine borrow $m --from $lender --cpus $n > /dev/null || exit 1
for r in $(seq $rounds); do
    has $((own + n)) || break; sleep $((RANDOM % 4 + 1)).$((RANDOM % 10)); began=$(date +%s%N)
    (ssh -o ConnectTimeout=3 -o ServerAliveInterval=1 -o ServerAliveCountMax=2 $at 'sudo sh -c "echo 1 > /proc/sys/kernel/sysrq; echo b > /proc/sysrq-trigger"' > /dev/null 2>&1 &)
    has $own 200; took=$((($(date +%s%N) - began) / 1000000)); sleep 1.2; said=$(in_m tail -1 /tmp/check.log); echo "round $r: $lender reset; $own processors again $took ms later; $said"
    case "$said" in *" 0 wrong"*) ;; *) bad=$((bad + 1));; esac
    for i in $(seq 100); do ssh -o ConnectTimeout=2 $at true 2>/dev/null && break; sleep 1; done
done
has $((own + n)) && echo "borrows again by itself"; $vx machine give-back $m > /dev/null; echo "$rounds resets, $bad not as they should be"; [ $bad = 0 ]
