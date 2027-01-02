#!/bin/bash
# whole.sh MACHINE CPUS: all that Virtax does to a running machine, done to one that runs on two servers, with check.c at work inside all along.
# MACHINE has 1 GB of memory and was made with room to borrow CPUS and to grow, from an image with a shell (debian:13); the two workers are worker-1 and
# worker-2. vx is signed in, and WORKER_1 and WORKER_2 say how ssh reaches their hosts, where the lender's vmm is killed.
set -u; cd "$(dirname "$0")"; vx=vx; m=$1; bad=0; n=${2:-2}; gcc -O2 -w -static -pthread -o check check.c
# On the lender's host: kills the vmm that has lent processors, and fails if there is none.
kill='for p in $(pgrep -x virtax-vmm); do names=$(cat /proc/$p/task/*/comm); case "$names" in *virtax-cpu-*virtax-lent*|*virtax-lent*virtax-cpu-*) sudo kill -9 $p && k=1;; esac; done; [ -n "$k" ]'
in_m() { $vx machine exec $m -- "$@"; }
get() { $vx --json machine get $m | python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
online() { in_m cat /sys/devices/system/cpu/online; }
has() { for i in $(seq 150); do [ "$(in_m nproc 2>/dev/null)" = "$1" ] && return; sleep 0.1; done; echo "   NOT $1 PROCESSORS: $(in_m nproc 2>&1), waiting for: $(get "d.get('waiting')")"; bad=$((bad+1)); }
step() { say=$1; shift; s=$(date +%s%N); out=$("$@" 2>&1); r=$?; printf '%-46s %6d ms' "$say" $(( ($(date +%s%N)-s)/1000000 )); [ $r = 0 ] || { echo "   FAILED: $out" | cut -c1-400; bad=$((bad+1)); }; echo; }
well() { a=$(in_m cat /tmp/check.log 2>&1 | tail -1); echo "   on $(get "d['on']"), borrows $(get "' and '.join(str(l['cpus']) + ' from ' + l['from'] for l in d.get('borrows',{}).get('loans',[])) or 'nothing'"), processors $(online): $a"; case "$a" in *" 0 wrong"*) ;; *) bad=$((bad+1));; esac; }
own=$(in_m nproc); on=$(get "d['on']"); lender=$([ "$on" = worker-1 ] && echo worker-2 || echo worker-1)
$vx machine give-back $m >/dev/null; $vx machine fs write $m /root/check --mode 755 < check 2>/dev/null || { $vx machine fs write $m /root/check --mode 755 < check > /dev/null 2>&1; }
in_m sh -c 'for p in /proc/[0-9]*; do [ "$(cat $p/comm 2>/dev/null)" = check ] && kill -9 ${p#/proc/}; done; sleep 0.2; (setsid /root/check 100 6 > /tmp/check.out 2>&1 &)'; sleep 1; own=$(in_m nproc)
step "borrow $n from $lender" $vx machine borrow $m --from $lender --cpus $n; has $((own+n)); sleep 2; well
step "capture it as it runs" $vx machine capture $m --name whole; sleep 1; has $((own+n)); well
step "one more processor of its own" $vx machine resize $m --cpus $((own+1)); has $((own+1+n)); well
step "and one less" $vx machine resize $m --cpus $own; has $((own+n)); well
total() { in_m awk '/MemTotal/ {print int($2/1024)}' /proc/meminfo; }; was=$(total)
step "512 MB more memory" $vx machine resize $m --memory 1536M; for i in $(seq 100); do [ $(total) -gt $((was+400)) ] && break; sleep 0.1; done; [ $(total) -gt $((was+400)) ] || { echo "   $(total) MB, it had $was"; bad=$((bad+1)); }; well
step "and as much less" $vx machine resize $m --memory 1G; for i in $(seq 100); do [ $(total) -lt $((was+100)) ] && break; sleep 0.1; done; [ $(total) -lt $((was+100)) ] || { echo "   $(total) MB, it had $was"; bad=$((bad+1)); }; well
irq=$(in_m awk '/virtio.*(input|req)/ {sub(":","",$1); print $1}' /proc/interrupts | head -1)
step "a borrowed processor takes an interrupt over" $vx machine exec $m -- taskset -c $((own+1)) sh -c "echo $((own+2)) > /proc/irq/$irq/smp_affinity_list && dd if=/dev/vda of=/dev/null bs=4k count=300 iflag=direct 2>/dev/null; echo 0-$own > /proc/irq/$irq/smp_affinity_list"; well
extra=$($vx --json disk create 1G --name extra-$RANDOM | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])"); $vx disk wait $extra >/dev/null
step "plug a disk in" $vx machine plug $m block extra $extra; for i in $(seq 50); do in_m test -b /dev/vdb && break; sleep 0.1; done
step "write to it from a borrowed processor" $vx machine exec $m -- sh -c "taskset -c $((own+1)) dd if=/root/check of=/dev/vdb bs=4k count=200 conv=fsync 2>/dev/null && taskset -c 0 head -c 819200 /dev/vdb | cmp -n 819200 - /root/check"
step "take it out" $vx machine unplug $m extra; well
step "pause" $vx machine pause $m --wait; step "resume" $vx machine resume $m --wait; has $((own+n)); well
step "hibernate" $vx machine hibernate $m --wait; step "wake" $vx machine wake $m --wait; now=$(get "d['on']")
# Virtax wakes it on whichever worker has room: on its lender it borrows no more, and is told to borrow from where it was.
[ "$now" = "$on" ] || { lender=$on on=$now; has $own; well; step "it woke on its lender: borrow from $lender" $vx machine borrow $m --from $lender --cpus $n; }; has $((own+n)); well
step "kill the lender's vmm" ssh $([ $lender = worker-2 ] && echo $WORKER_2 || echo $WORKER_1) "$kill"; has $((own+n)); well
step "move it to its lender" $vx machine move $m --to $lender --wait; sleep 1; has $own; well
step "borrow from where it was" $vx machine borrow $m --from $on --cpus $n; has $((own+n)); sleep 1; well
step "give back" $vx machine give-back $m; has $own; well
for i in $(seq 100); do in_m grep -q "CHECK over" /tmp/check.out && break; sleep 1; done; last=$(in_m tail -1 /tmp/check.out); echo "${last:-THE CHECKER NEVER ENDED}"; case "$last" in "CHECK over: all right"*) ;; *) bad=$((bad+1));; esac; echo "$bad not as they should be"; [ $bad = 0 ]
