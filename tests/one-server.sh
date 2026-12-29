#!/bin/bash
# one-server.sh [LOSSES] [CPUS]: Cup of Sugar on one server, with no cluster. One machine runs under one monitor (virtax-vmm); a second monitor on the same server plays worker-2 and lends it CPUS
# processors (2). Over and over the machine borrows them, works on both, and then the lender is lost: nine times in ten its monitor is killed, once in ten it is frozen, so that it says nothing and
# home has to notice by itself. check.c works in the machine all along, and talk.c keeps eight checked TCP connections open to it from the first loss to the last.
# Needs root, x86-64, /dev/kvm, Linux 6.17 or later with its headers, gcc, make and busybox-static (Ubuntu 26.04: apt install build-essential linux-headers-$(uname -r) busybox-static e2fsprogs
# iproute2 curl). It fetches 22 MB, loads Virtax's host module with the patches, takes it out again at the end, and leaves everything else as it was. PARTS says where the parts are, if not on GitHub.
# UNGUARDED=1 borrows without the guard, to see what it is for: the machine ends with its first lender.
set -u; here=$(cd "$(dirname "$0")" && pwd); losses=${1:-20} cpus=${2:-2}; own=${OWN:-2} mib=${MIB:-1024} W=${WORK:-/var/tmp/cup-of-sugar}
parts=https://github.com/Marc-Dvci/cup-of-sugar/releases/latest/download/one-server.tar.gz
die() { echo "one-server: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run it with sudo"; [ "$(uname -m)" = x86_64 ] && [ -e /dev/kvm ] || die "it needs x86-64 and /dev/kvm"; grep -q '^virtax_host ' /proc/modules && die "Virtax's host module is loaded: this server runs Virtax"
for x in gcc make busybox mke2fs ip curl; do command -v $x > /dev/null || die "no $x: apt install build-essential linux-headers-$(uname -r) busybox-static e2fsprogs iproute2 curl"; done
mkdir -p "$W" && cd "$W" || exit 1; rm -rf root ./*.sock ./*.log talk.out
[ -n "${PARTS:-}" ] && { rm -rf parts; ln -s "$PARTS" parts; }; [ -e parts ] || { echo "fetching $parts"; mkdir parts.new && curl -fsSL "$parts" | tar xz -C parts.new && mv parts.new parts || die "cannot fetch the parts"; }
drive=$W/parts/drive vmm=$W/parts/virtax-vmm; tap=sugar0 talker=
# The host module, for the kernel that runs here.
if [ ! -e "module.$(uname -r)/virtax_host.ko" ]; then echo "building the host module for $(uname -r)"; rm -rf "module.$(uname -r)"; cp -r parts/module "module.$(uname -r)"; make -C "module.$(uname -r)" > module.log 2>&1 || { tail -5 module.log; die "the host module does not build"; }; fi
over() { [ -z "$talker" ] || kill $talker 2>/dev/null; for p in $(pgrep -f "^$vmm " ) $(pgrep -f "^$drive "); do kill -9 $p 2>/dev/null; done; sleep 0.5; ip link del $tap 2>/dev/null; for i in $(seq 20); do rmmod virtax_host 2>/dev/null && break; sleep 0.2; done; }
trap over EXIT; trap 'exit 1' INT TERM; insmod "module.$(uname -r)/virtax_host.ko" || die "the host module does not load"
# The machine: busybox, the checker and the talker on a small disk, and the kernel that knows of two servers.
mkdir -p root/{bin,proc,sys,dev,tmp,root} && cp "$(command -v busybox)" root/bin/busybox && cp "$here/one-server/init" root/init && chmod +x root/init
gcc -O2 -w -static -pthread -o root/check "$here/check.c" && gcc -O2 -w -static -o root/talk "$here/talk.c" || die "the checkers do not build"; rm -f root.ext4; mke2fs -q -t ext4 -d root root.ext4 256M > /dev/null || die "no disk"
ip tuntap add dev $tap mode tap multi_queue vnet_hdr && ip addr add 192.168.77.1/24 dev $tap && ip link set $tap up || die "no $tap"
start() { last=$(VIRTAX_LOG=info setsid "$vmm" --orders "$W/$1.sock" > "$1.log" 2>&1 < /dev/null & echo $!); for i in $(seq 200); do [ -S "$1.sock" ] && return; sleep 0.01; done; die "a monitor does not start: $(tail -2 "$1.log")"; }
"$drive" --orders x memory home $mib > /dev/null || die "no memory"; start home; seconds=$((losses * 20 + 120))
(setsid "$drive" --orders "$W/home.sock" start --kernel "$W/parts/bzImage-straddle" --root "$W/root.ext4" --memory home --mib $mib --cpus $own --most $own --borrows $cpus --tap $tap --words "nokaslr seconds=$seconds processes=6" > console.log 2>&1 < /dev/null &)
say() { mapfile -t said < <(timeout 5 bash -c "exec 3<> /dev/tcp/192.168.77.2/7001 && cat <&3" 2>/dev/null); }
for i in $(seq 150); do say; [ ${#said[@]} = 4 ] && [[ ${said[1]} == second* ]] && break; sleep 0.2; done; [ ${#said[@]} = 4 ] || { tail -15 console.log; die "the machine does not answer"; }
echo "one machine: $own processors of its own, $cpus to borrow; ${said[1]%%, clock*}"
mine=0-$((own - 1)) both=0-$((own + cpus - 1)); "$W/root/talk" ask 192.168.77.2 7000 $seconds 8 > talk.out 2>&1 & talker=$!
online() { local until=$((SECONDS + 20)); while [ $SECONDS -lt $until ]; do say; [ "${said[0]:-}" = "$1" ] && return 0; done; return 1; }
bad() { echo "loss $r: $*"; tail -4 home.log | sed "s/\x1b\[[0-9;]*m//g" | cut -c1-300; exit 1; }
began=$(date +%s) killed=() frozen=() settled=0 pages=0
for r in $(seq $losses); do
    region=$("$drive" --orders x memory away-$r $mib) || bad "no memory for a lender"; rm -f away.sock; start away; lender=$last secret=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
    at=$("$drive" --orders "$W/away.sock" lend 127.0.0.1:0 away-$r $secret) || bad "it does not lend"; "$drive" --orders "$W/home.sock" borrow $at $secret $cpus ${UNGUARDED:+--unsettled} > borrow.log 2>&1 || bad "it does not borrow: $(cat borrow.log)"
    online $both || bad "processors ${said[0]:-unknown}, not $both"; sleep 0.$((RANDOM % 9))$((RANDOM % 10)); [ $((RANDOM % 4)) = 0 ] && sleep 1
    did=$("$drive" --orders "$W/home.sock" crossings); n() { sed -n "s/.* $1: \([0-9]*\).*/\1/p" <<< "$did"; }; settled=$((settled + $(n settled))) pages=$((pages + $(n pages_in) + $(n pages_out)))
    how=kill; [ $((r % 10)) = 0 ] && how=freeze; t=$(date +%s%N); if [ $how = kill ]; then kill -9 $lender; else kill -STOP $lender; fi
    online $mine || bad "$how: processors ${said[0]:-unknown}, not $mine"; took=$((($(date +%s%N) - t) / 1000000)); [ $how = kill ] && killed+=($took) || { frozen+=($took); kill -9 $lender; }
    [[ ${said[1]} == *" 0 wrong"* ]] || bad "$how: ${said[1]}"; [ "${said[3]:-1}" = 0 ] || bad "$how: the machine's kernel complains"
    while kill -0 $lender 2>/dev/null; do sleep 0.005; done; for i in $(seq 100); do "$drive" --orders x forget "$region" 2>/dev/null && break; sleep 0.02; done
    [ $((r % ${EVERY:-10})) = 0 ] && echo "$r lenders lost in $(($(date +%s) - began)) s; the machine runs on: ${said[1]%%, clock*}"
done
middle() { printf '%s\n' "$@" | sort -n | awk '{a[NR] = $1} END {if (NR) printf "half within %d ms, all within %d", a[int((NR + 1) / 2)], a[NR]; else printf "none"}'; }
kill -TERM $talker; wait $talker; asked=$?; talker=; timeout 5 bash -c "exec 3<> /dev/tcp/192.168.77.2/7002; cat <&3" > /dev/null 2>&1; for i in $(seq 40); do say; [[ ${said[2]:-} == *"CHECK over"* ]] && break; sleep 1; done
echo; echo "$losses of $losses losses survived in $(($(date +%s) - began)) s, by one machine that never started again"
echo "  its own processors alone again after a kill:   $(middle ${killed[@]+"${killed[@]}"})"; echo "  after a lender that fell silent:               $(middle ${frozen[@]+"${frozen[@]}"})   (home waits for a second of silence)"; echo "  between the two meanwhile:                      $settled settlements, $pages pages"
echo "  inside:  ${said[2]:-THE CHECKER NEVER ENDED}"; echo "  outside: $(cat talk.out)"; [[ ${said[2]:-} == *"all right"* ]] && [ $asked = 0 ]
