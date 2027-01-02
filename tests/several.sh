#!/bin/bash
# several.sh MACHINE PEER [ROUNDS]: MACHINE, on worker-1, borrows of worker-2 and worker-3 at once, while check.c works inside it and PEER, another machine of its network, keeps eight checked TCP
# conversations open with it. First all that Virtax does to a running machine is done to it; then, ROUNDS times (20), one of its lenders is lost, or both at the same moment, and the worker borrows
# again by itself. MACHINE has 1 GB of memory, processors to grow by, and was made with --borrows 2 --lenders 2, both machines from an image with a shell (debian:13). vx is signed in, and WORKER_2
# and WORKER_3 say how ssh reaches the lenders' hosts. RESET=1 resets worker-3's host itself at the end.
set -u; cd "$(dirname "$0")"; vx=vx; m=$1 p=$2 rounds=${3:-20} bad=0; gcc -O2 -w -static -pthread -o check check.c; gcc -O2 -w -static -o talk talk.c; long=$((rounds * 12 + 120 + ${RESET:+180 +} 0))
# On a lender's host: kills the vmm that has lent processors, and fails if there is none.
kill='for p in $(pgrep -x virtax-vmm); do names=$(cat /proc/$p/task/*/comm); case "$names" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) sudo kill -9 $p && k=1;; esac; done; [ -n "$k" ]'
# Whether a vmm on the host lends processors now: after a kill, a new one is there only once the old loan is over and the machine has borrowed again.
lends='for p in $(pgrep -x virtax-vmm); do names=$(cat /proc/$p/task/*/comm); case "$names" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) exit 0;; esac; done; exit 1'
in_m() { $vx machine exec $m -- "$@"; }; get() { $vx --json machine get $m | python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
loans() { get "' and '.join(str(l['cpus']) + ' of ' + l['from'] for l in d.get('borrows',{}).get('loans',[])) or 'nothing'"; }
has() { local t=$(date +%s%N); for i in $(seq 300); do [ "$(in_m nproc 2>/dev/null)" = "$1" ] && { took=$((($(date +%s%N) - t) / 1000000)); return; }; sleep 0.05; done; echo "   NOT $1 PROCESSORS: $(in_m nproc 2>&1), waiting for: $(get "d.get('waiting')")"; bad=$((bad + 1)); }
# again PROCESSORS HOST...: until each HOST, whose lender was lost, lends again and the machine has PROCESSORS.
again() { local n=$1 h t=$(date +%s%N); shift; for i in $(seq 200); do for h in "$@"; do ssh $h "$lends" || { sleep 0.05; continue 2; }; done; [ "$(in_m nproc 2>/dev/null)" = $n ] && { took=$((($(date +%s%N) - t) / 1000000)); return; }; sleep 0.05; done; took=0; echo "   NOT $n PROCESSORS AGAIN: $(in_m nproc 2>&1), borrows $(loans)"; bad=$((bad + 1)); }
step() { say=$1; shift; s=$(date +%s%N); out=$("$@" 2>&1); r=$?; printf '%-52s %6d ms' "$say" $((($(date +%s%N) - s) / 1000000)); [ $r = 0 ] || { echo -n "   FAILED: $out" | cut -c1-400; bad=$((bad + 1)); }; echo; }
well() { a=$(in_m tail -n 1 /tmp/check.log 2>&1); echo "   on $(get "d['on']"), borrows $(loans), processors $(in_m cat /sys/devices/system/cpu/online): $a"; case "$a" in *" 0 wrong"*) ;; *) bad=$((bad + 1));; esac; }
for x in $m $p; do $vx machine fs write $x /root/talk --mode 755 < talk > /dev/null 2>&1; done; $vx machine fs write $m /root/check --mode 755 < check > /dev/null 2>&1; $vx machine give-back $m > /dev/null; own=$(in_m nproc)
at=$(in_m sh -c "awk '/32 host/ {print f} {f=\$2}' /proc/net/fib_trie | grep -v ^127 | head -1"); in_m sh -c "(setsid /root/talk serve 7000 > /dev/null 2>&1 &); (setsid /root/check $long 4 > /tmp/check.out 2>&1 &)"; sleep 1
$vx machine exec $p -- /root/talk ask $at 7000 $((long + 10)) 8 > talk.out 2>&1 & talker=$!; sleep 1
step "borrow 2 from worker-2" $vx machine borrow $m --from worker-2 --cpus 2; has $((own + 2)); step "and 2 from worker-3" $vx machine borrow $m --from worker-3 --cpus 2; has $((own + 4)); sleep 1; well
step "capture it as it runs" $vx machine capture $m --name several; has $((own + 4)); well
step "one more processor of its own" $vx machine resize $m --cpus $((own + 1)); has $((own + 5)); step "and one less" $vx machine resize $m --cpus $own; has $((own + 4)); well
step "pause" $vx machine pause $m --wait; step "resume" $vx machine resume $m --wait; has $((own + 4)); well
step "give back what is worker-2's" $vx machine give-back $m --from worker-2; has $((own + 2)); well; step "and borrow it again" $vx machine borrow $m --from worker-2 --cpus 2; has $((own + 4)); well
step "kill worker-2's vmm" ssh $WORKER_2 "$kill"; has $((own + 2)); echo "   it has $((own + 2)) processors $took ms later"; has $((own + 4)); well
step "move it to worker-2, its lender" $vx machine move $m --to worker-2 --wait; has $((own + 2)); well
step "borrow from worker-1 beside" $vx machine borrow $m --from worker-1 --cpus 2; has $((own + 4)); well
step "move it back" $vx machine move $m --to worker-1 --wait; step "and borrow from worker-2 again" $vx machine borrow $m --from worker-2 --cpus 2; has $((own + 4)); well
one=0 both=0 longest=0; began=$(date +%s)
for r in $(seq $rounds); do
    sleep 0.$((RANDOM % 10)); which=$((RANDOM / 64 % 3))
    case $which in
    0) ssh $WORKER_2 "$kill" || { echo "round $r: no lender to kill on worker-2"; bad=$((bad + 1)); }; one=$((one + 1)) lost=("$WORKER_2") ;;
    1) ssh $WORKER_3 "$kill" || { echo "round $r: no lender to kill on worker-3"; bad=$((bad + 1)); }; one=$((one + 1)) lost=("$WORKER_3") ;;
    2) at=$(($(date +%s%N) / 1000000 + 400)); killers=(); for w in "$WORKER_2" "$WORKER_3"; do ssh $w "while [ \$((\$(date +%s%N) / 1000000)) -lt $at ]; do :; done; $kill" & killers+=($!); done; for k in "${killers[@]}"; do wait $k || { echo "round $r: no lender to kill on one of them"; bad=$((bad + 1)); }; done; both=$((both + 1)) lost=("$WORKER_2" "$WORKER_3") ;;
    esac
    again $((own + 4)) "${lost[@]}"; [ $took -gt $longest ] && longest=$took; a=$(in_m tail -n 1 /tmp/check.log); case "$a" in *" 0 wrong"*) ;; *) echo "round $r: $a"; bad=$((bad + 1));; esac
done
echo "$rounds losses in $(($(date +%s) - began)) s: one lender $one times, both at the same moment $both times; all $((own + 4)) processors were there again after $longest ms at most"; well
if [ -n "${RESET:-}" ]; then ssh -o ServerAliveInterval=1 -o ServerAliveCountMax=2 $WORKER_3 'sudo sh -c "echo 1 > /proc/sys/kernel/sysrq; echo b > /proc/sysrq-trigger"' > /dev/null 2>&1 & has $((own + 2)); echo "worker-3's host is reset: $((own + 2)) processors $took ms later, borrowing $(loans)"; well
    for i in $(seq 120); do ssh -o ConnectTimeout=2 $WORKER_3 true 2>/dev/null && break; sleep 1; done; for i in 1 2 3; do [ "$(in_m nproc)" = $((own + 4)) ] && break; has $((own + 4)); done; echo "and worker-3 is back: it borrows of both again by itself"; well; fi
step "give everything back" $vx machine give-back $m; has $own; well
for i in $(seq 500); do in_m grep -q "CHECK over" /tmp/check.out && break; sleep 1; done; last=$(in_m tail -n 1 /tmp/check.out); echo "inside:  ${last:-THE CHECKER NEVER ENDED}"; case "$last" in "CHECK over: all right"*) ;; *) bad=$((bad + 1));; esac
wait $talker; echo "outside: $(tail -n 1 talk.out)"; grep -q "TALK over: .* 0 wrong, 0 broke" talk.out || bad=$((bad + 1)); echo "$bad not as they should be"; [ $bad = 0 ]
