#!/bin/bash
# many-losses.sh SECONDS PEER MACHINE...: the MACHINEs, all on worker-1, borrow two processors each of worker-2, and there one lending vmm after another is killed, any of them, three or so a
# second. A machine that lost its lender borrows again at once. check.c works in every MACHINE all along, and PEER, another machine of their network, keeps four checked TCP conversations open with
# each. At the end every machine must be the one that was started, its kernel with nothing to complain of, its checker and all its conversations right. The machines were made with --borrows 2,
# from an image with a shell (debian:13). vx is signed in, and WORKER_2 says how ssh reaches the lender's host.
set -u; cd "$(dirname "$0")"; vx=vx; secs=$1 peer=$2; shift 2; machines=("$@") bad=0; gcc -O2 -w -static -pthread -o check check.c; gcc -O2 -w -static -o talk talk.c; d=$(mktemp -d)
in_() { local m=$1; shift; timeout 60 $vx machine exec $m -- "$@"; }
ready() { local m=$1 i=$2; for f in check talk; do $vx machine fs write $m /root/$f --mode 755 < $f > /dev/null 2>&1; done; $vx machine give-back $m > /dev/null 2>&1; in_ $m nproc > $d/own.$i; in_ $m cat /proc/sys/kernel/random/boot_id > $d/boot.$i
    in_ $m sh -c "awk '/32 host/ {print f} {f=\$2}' /proc/net/fib_trie | grep -v ^127 | head -1" > $d/at.$i; in_ $m sh -c "(setsid /root/talk serve 7000 > /dev/null 2>&1 &); (setsid /root/check $((secs + 15)) 4 > /tmp/check.out 2>&1 &)"; }
$vx machine fs write $peer /root/talk --mode 755 < talk > /dev/null 2>&1; for i in "${!machines[@]}"; do ready ${machines[i]} $i & done; wait; sleep 1
for i in "${!machines[@]}"; do timeout $((secs + 90)) $vx machine exec $peer -- /root/talk ask $(cat $d/at.$i) 7000 $((secs + 10)) 4 > $d/talk.$i 2>&1 & done; sleep 1; over=$((SECONDS + secs))
# One machine: it borrows, runs on all its processors until a lender is lost, and borrows again.
runs() { local m=${machines[$1]} i=$1 own=$(cat $d/own.$1) n= loans=0; while [ $SECONDS -lt $over ]; do
        $vx machine borrow $m --from worker-2 --cpus 2 > /dev/null 2>&1; for k in $(seq 200); do n=$(in_ $m nproc 2>/dev/null); [ "$n" = $((own + 2)) ] && { loans=$((loans + 1)); break; }; sleep 0.05; done
        while [ $SECONDS -lt $over ]; do [ "$(in_ $m nproc 2>/dev/null)" = $own ] && break; sleep 0.1; done; $vx machine give-back $m > /dev/null 2>&1; done; echo $loans > $d/loans.$i; }
for i in "${!machines[@]}"; do runs $i & done
# On the lender's host: the vmms that lend processors now, and one of them killed, each counted once.
ssh $WORKER_2 "declare -A gone; over=\$((SECONDS + $secs)) n=0; while [ \$SECONDS -lt \$over ]; do lend=(); for p in \$(pgrep -x virtax-vmm); do [ -z \"\${gone[\$p]:-}\" ] || continue; names=\$(cat /proc/\$p/task/*/comm 2>/dev/null); case \"\$names\" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) lend+=(\$p);; esac; done
    [ \${#lend[@]} = 0 ] || { p=\${lend[RANDOM % \${#lend[@]}]}; sudo kill -9 \$p 2>/dev/null && n=\$((n + 1)) gone[\$p]=1; }; sleep 0.\$((RANDOM % 4))\$((RANDOM % 10)); done; echo \$n" > $d/killed
wait; loans=$(($(cat $d/loans.* | paste -sd+ -))); echo "${#machines[@]} machines lost $(cat $d/killed) lenders in $secs s, in $loans loans"; steps=0 answers=0
for i in "${!machines[@]}"; do m=${machines[i]}; [ "$(in_ $m cat /proc/sys/kernel/random/boot_id)" = "$(cat $d/boot.$i)" ] || { echo "machine $i started again"; bad=$((bad + 1)); }
    [ "$(in_ $m nproc)" = "$(cat $d/own.$i)" ] || { echo "machine $i has $(in_ $m nproc) processors"; bad=$((bad + 1)); }; c=$(in_ $m sh -c 'dmesg | grep -cE "Oops|general protection|BUG:|WARNING:|rcu:.*stall|hung_task|segfault"'); [ "$c" = 0 ] || { echo "machine $i: its kernel complains"; bad=$((bad + 1)); }
    for k in $(seq 60); do in_ $m grep -q "CHECK over" /tmp/check.out 2> /dev/null && break; [ "$($vx --json machine get $m | python3 -c "import json,sys; print(json.load(sys.stdin)['phase'])")" = running ] || break; sleep 1; done; said=$(in_ $m tail -n 1 /tmp/check.out); told=$(tail -n 1 $d/talk.$i); echo "machine $i, $(cat $d/loans.$i) loans: $said; $told"
    case "$said" in "CHECK over: all right"*) ;; *) bad=$((bad + 1));; esac; case "$told" in "TALK over"*" 0 wrong, 0 broke"*) ;; *) bad=$((bad + 1));; esac
    steps=$((steps + $(sed -n 's/.*right: \([0-9]*\) steps.*/\1/p' <<< "$said"))) answers=$((answers + $(sed -n 's/.*, \([0-9]*\) answers.*/\1/p' <<< "$told"))); done
echo "in all $steps steps and $answers answers, $bad not as they should be"; rm -rf $d; [ $bad = 0 ]
