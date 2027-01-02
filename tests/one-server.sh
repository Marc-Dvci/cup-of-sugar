#!/bin/bash
# one-server.sh [LOSSES] [CPUS]: Cup of Sugar on one server, with no cluster. One machine runs under one monitor (virtax-vmm); a second monitor on the same server plays worker-2 and lends it CPUS
# processors (2). Over and over the machine borrows them, works on both, and then the lender is lost: nine times in ten its monitor is killed, once in ten it is frozen, so that it says nothing and
# home has to notice by itself. One loan in four is tried with another lender first, which is killed while the machine is still borrowing of it. check.c works in the machine all along, and talk.c keeps eight checked TCP connections open to it from the first loss to the last.
# Needs root, x86-64, /dev/kvm, Linux 6.17 or later with its headers, gcc, make and busybox-static (Ubuntu 26.04: apt install build-essential linux-headers-$(uname -r) busybox-static e2fsprogs
# iproute2 curl). It fetches 22 MB, loads Virtax's host module with the patches, takes it out again at the end, and leaves everything else as it was. PARTS says where the parts are, if not on GitHub.
# UNGUARDED=1 borrows without the guard, to see what it is for: the machine ends with its first lender.
# LENDERS=2 (4 at most) has the machine borrow CPUS processors of each of so many lenders at once. Each time one of them is lost, or one time in four all at once: it goes on with the others.
set -u; here=$(cd "$(dirname "$0")" && pwd); losses=${1:-20} cpus=${2:-2}; own=${OWN:-2} mib=${MIB:-1024} lenders=${LENDERS:-1} W=${WORK:-/var/tmp/cup-of-sugar}
parts=https://github.com/Marc-Dvci/cup-of-sugar/releases/download/v2.0.0/one-server.tar.gz
die() { echo "one-server: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run it with sudo"; [ "$(uname -m)" = x86_64 ] && [ -e /dev/kvm ] || die "it needs x86-64 and /dev/kvm"; grep -q '^virtax_host ' /proc/modules && die "Virtax's host module is loaded: this server runs Virtax"
for x in gcc make busybox mke2fs ip curl; do command -v $x > /dev/null || die "no $x: apt install build-essential linux-headers-$(uname -r) busybox-static e2fsprogs iproute2 curl"; done
mkdir -p "$W" && cd "$W" || exit 1; rm -rf root ./*.sock ./*.log talk.out
[ -n "${PARTS:-}" ] && { rm -rf parts; ln -s "$PARTS" parts; }; [ -e parts ] || { echo "fetching $parts"; mkdir parts.new && curl -fsSL "$parts" | tar xz -C parts.new && mv parts.new parts || die "cannot fetch the parts"; }
drive=$W/parts/drive vmm=$W/parts/virtax-vmm; tap=sugar0 talker=
# The host module, for the kernel that runs here.
if [ ! -e "module.$(uname -r)/virtax_host.ko" ]; then echo "building the host module for $(uname -r)"; rm -rf "module.$(uname -r)"; cp -r parts/module "module.$(uname -r)"; make -C "module.$(uname -r)" > module.log 2>&1 || { tail -5 module.log; die "the host module does not build"; }; fi
over() { [ -z "$talker" ] || kill $talker 2>/dev/null; for p in $(pgrep -f "^$vmm " ) $(pgrep -f "^$drive "); do kill -9 $p 2>/dev/null; done; sleep 0.5; ip link del $tap 2>/dev/null; for i in $(seq 20); do rmmod virtax_host 2>/dev/null && break; sleep 0.2; done; }
trap over EXIT; trap 'exit 1' INT TERM; modprobe tls || die "the kernel has no module tls, which seals the connections"; insmod "module.$(uname -r)/virtax_host.ko" || die "the host module does not load"
# The machine: busybox, the checker and the talker on a small disk, and the kernel that knows of two servers.
mkdir -p root/{bin,proc,sys,dev,tmp,root} && cp "$(command -v busybox)" root/bin/busybox && cp "$here/one-server/init" root/init && chmod +x root/init
gcc -O2 -w -static -pthread -o root/check "$here/check.c" && gcc -O2 -w -static -o root/talk "$here/talk.c" || die "the checkers do not build"; rm -f root.ext4; mke2fs -q -t ext4 -d root root.ext4 256M > /dev/null || die "no disk"
ip tuntap add dev $tap mode tap multi_queue vnet_hdr && ip addr add 192.168.77.1/24 dev $tap && ip link set $tap up || die "no $tap"
start() { last=$(VIRTAX_LOG=info setsid "$vmm" --orders "$W/$1.sock" > "$1.log" 2>&1 < /dev/null & echo $!); for i in $(seq 200); do [ -S "$1.sock" ] && return; sleep 0.01; done; die "a monitor does not start: $(tail -2 "$1.log")"; }
"$drive" --orders x memory home $mib > /dev/null || die "no memory"; start home; seconds=$((losses * 20 + 120))
(setsid "$drive" --orders "$W/home.sock" start --kernel "$W/parts/bzImage-straddle" --root "$W/root.ext4" --memory home --mib $mib --cpus $own --most $own --borrows $((cpus * lenders)) --lenders $lenders --tap $tap --words "nokaslr seconds=$seconds processes=6" > console.log 2>&1 < /dev/null &)
say() { mapfile -t said < <(timeout 5 bash -c "exec 3<> /dev/tcp/192.168.77.2/7001 && cat <&3" 2>/dev/null); }
for i in $(seq 150); do say; [ ${#said[@]} = 4 ] && [[ ${said[1]} == second* ]] && break; sleep 0.2; done; [ ${#said[@]} = 4 ] || { tail -15 console.log; die "the machine does not answer"; }
echo "one machine: $own processors of its own, $cpus to borrow$([ $lenders = 1 ] || echo " of each of $lenders lenders at once"); ${said[1]%%, clock*}"
# Which processors the machine has with the lenders named: each lends it the ones at its place, and Linux names them in runs.
having() { local k c runs= from= last=; for c in $(seq 0 $((own - 1))) $(for k in $(tr ' ' '\n' <<< "$*" | sort -n); do seq $((own + k * cpus)) $((own + k * cpus + cpus - 1)); done); do
    if [ -z "$from" ]; then from=$c; elif [ $c != $((last + 1)) ]; then runs+=$from$([ $from = $last ] || echo -$last),; from=$c; fi; last=$c; done; echo "$runs$from$([ $from = $last ] || echo -$last)"; }
"$W/root/talk" ask 192.168.77.2 7000 $seconds 8 > talk.out 2>&1 & talker=$!
online() { local until=$((SECONDS + 20)); while [ $SECONDS -lt $until ]; do say; [ "${said[0]:-}" = "$1" ] && return 0; done; return 1; }
bad() { echo "loss $r: $*"; tail -4 home.log | sed "s/\x1b\[[0-9;]*m//g" | cut -c1-300; exit 1; }
began=$(date +%s) killed=() frozen=() settled=0 pages=0 together=0 soon=0; declare -A lends memory_of
lend() {  # lender $1 has a monitor of its own, and the machine borrows of it
    memory_of[$1]=$("$drive" --orders x memory away-$1-$r $mib) || bad "no memory for a lender"; rm -f away$1.sock; start away$1; lends[$1]=$last; local secret=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n') at
    at=$("$drive" --orders "$W/away$1.sock" lend 127.0.0.1:0 away-$1-$r $secret) || bad "it does not lend"
    "$drive" --orders "$W/home.sock" borrow $at $secret $cpus --from away$1 ${UNGUARDED:+--unsettled} > borrow.log 2>&1 || bad "it does not borrow: $(cat borrow.log)"; }
early() {  # lender $1 is killed while the machine still borrows of it, at any moment of that: the machine is then as it was
    local name=away-$1-$r-early others=$(for k in "${!lends[@]}"; do [ -z "${lends[$k]}" ] || echo $k; done) memory borrowing lender secret=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n') at
    memory=$("$drive" --orders x memory $name $mib) || bad "no memory for a lender"; rm -f away$1.sock; start away$1; lender=$last; at=$("$drive" --orders "$W/away$1.sock" lend 127.0.0.1:0 $name $secret) || bad "it does not lend"
    "$drive" --orders "$W/home.sock" borrow $at $secret $cpus --from away$1 ${UNGUARDED:+--unsettled} > borrow.log 2>&1 & borrowing=$!
    sleep 0.$(printf %03d $((RANDOM % 150))); kill -9 $lender; wait $borrowing; online "$(having $others)" || bad "lost while it borrowed: processors ${said[0]:-unknown}, not $(having $others)"; soon=$((soon + 1))
    while kill -0 $lender 2>/dev/null; do sleep 0.005; done; for i in $(seq 100); do "$drive" --orders x forget "$memory" 2>/dev/null && break; sleep 0.02; done; }
for r in $(seq $losses); do
    for k in $(seq 0 $((lenders - 1))); do [ -n "${lends[$k]:-}" ] || { [ -n "${UNGUARDED:-}" ] || [ $((RANDOM % 4)) != 0 ] || early $k; lend $k; }; done
    online "$(having $(seq 0 $((lenders - 1))))" || bad "processors ${said[0]:-unknown}, not $(having $(seq 0 $((lenders - 1))))"; sleep 0.$((RANDOM % 9))$((RANDOM % 10)); [ $((RANDOM % 4)) = 0 ] && sleep 1
    did=$("$drive" --orders "$W/home.sock" crossings); n() { sed -n "s/.* $1: \([0-9]*\).*/\1/p" <<< "$did"; }; settled=$((settled + $(n settled))) pages=$((pages + $(n pages_in) + $(n pages_out)))
    gone=$((RANDOM % lenders)); [ $lenders -gt 1 ] && [ $((RANDOM % 4)) = 0 ] && { gone=$(seq -s ' ' 0 $((lenders - 1))); together=$((together + 1)); }
    left=; for k in $(seq 0 $((lenders - 1))); do [[ " $gone " == *" $k "* ]] || left+="$k "; done; lost=; for k in $gone; do lost+="${lends[$k]} "; done
    how=kill; [ $((r % 10)) = 0 ] && how=freeze; t=$(date +%s%N); if [ $how = kill ]; then kill -9 $lost; else kill -STOP $lost; fi
    online "$(having $left)" || bad "$how: processors ${said[0]:-unknown}, not $(having $left)"; took=$((($(date +%s%N) - t) / 1000000)); [ $how = kill ] && killed+=($took) || { frozen+=($took); kill -9 $lost; }
    [[ ${said[1]} == *" 0 wrong"* ]] || bad "$how: ${said[1]}"; [ "${said[3]:-1}" = 0 ] || bad "$how: the machine's kernel complains"
    for k in $gone; do while kill -0 ${lends[$k]} 2>/dev/null; do sleep 0.005; done; for i in $(seq 100); do "$drive" --orders x forget "${memory_of[$k]}" 2>/dev/null && break; sleep 0.02; done; lends[$k]=; done
    [ $((r % ${EVERY:-10})) = 0 ] && echo "$r lenders lost in $(($(date +%s) - began)) s; the machine runs on: ${said[1]%%, clock*}"
done
middle() { printf '%s\n' "$@" | sort -n | awk '{a[NR] = $1} END {if (NR) printf "half within %d ms, all within %d", a[int((NR + 1) / 2)], a[NR]; else printf "none"}'; }
kill -TERM $talker; wait $talker; asked=$?; talker=; timeout 5 bash -c "exec 3<> /dev/tcp/192.168.77.2/7002; cat <&3" > /dev/null 2>&1; for i in $(seq 40); do say; [[ ${said[2]:-} == *"CHECK over"* ]] && break; sleep 1; done
echo; echo "$losses of $losses losses survived in $(($(date +%s) - began)) s, by one machine that never started again"
echo "  its own processors alone again after a kill:   $(middle ${killed[@]+"${killed[@]}"})"; echo "  after a lender that fell silent:               $(middle ${frozen[@]+"${frozen[@]}"})   (home waits for a second of silence)"; [ $lenders = 1 ] || echo "  all $lenders lenders lost at the same moment:          $together times"; echo "  more lenders lost while it still borrowed:      $soon"; echo "  between the servers meanwhile:                  $settled settlements, $pages pages"
echo "  inside:  ${said[2]:-THE CHECKER NEVER ENDED}"; echo "  outside: $(cat talk.out)"; [[ ${said[2]:-} == *"all right"* ]] && [ $asked = 0 ]
