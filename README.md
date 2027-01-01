# Cup of Sugar

[![checks](https://github.com/Marc-Dvci/cup-of-sugar/actions/workflows/checks.yml/badge.svg)](https://github.com/Marc-Dvci/cup-of-sugar/actions/workflows/checks.yml)

**Cup of Sugar lets one running [Virtax](https://github.com/boxd-sh/virtax) machine use the processors of two servers at once.** One command borrows them from the server next door, another gives
them back. The machine's programs are unchanged and keep running, and when the lending server is reset in the middle of the work, the machine carries on with its own processors, its memory,
its files and its clock intact.

[One command shows it on a single server](#on-one-server-in-about-a-minute). In [a public run](https://github.com/Marc-Dvci/cup-of-sugar/actions/runs/52519408097) of that command, ten machines lost their lender 100 times each. All ten went on, 1,000 times out of 1,000.

[![The film, 2 min 53 s: sixteen files through xz take 39.5 s on eight processors of its own, 26.3 s with eight borrowed ones, unguarded.](docs/film.png)](https://youtu.be/WSWJ9j4iZ9o)

```text
$ vx machine create dsk_… --cpus 8 --memory 16G --borrows 8 -- /work       # with room to borrow 8 more later
$ vx machine borrow mch_… --from worker-2 --cpus 8
The machine mch_… borrows 8 processors from worker-2.
$ vx machine exec mch_… -- nproc
16
$ vx machine give-back mch_…
```

Virtax can already move a whole machine to a bigger server, when there is one with room for all of it. Cup of Sugar is for the other days: your server is full, the job is running, and the
free processors are next door. In the code, a machine that sits on two servers *straddles* them, which is where that word in the names of files comes from.

Here is what eight borrowed processors add to eight of its own, for sixteen processes on two real servers of 24 cores each:

![Times faster than on eight processors of its own, with eight more borrowed, unguarded, and with sixteen of its own on one server. Compressing with xz: 1.63 and 1.96. Encoding video: 1.58 and 1.89. Hashing: 1.50 and 1.99. Compressing with gzip: 1.44 and 2.00.](docs/results.png)

These are with `--unguarded`, for work that can simply be started again. Unless told otherwise a machine borrows *guarded*, and then it outlives its lender: hashing still runs 1.49 times as fast and `gzip` 1.34 times. [The whole table](#speed) has every job both ways.

## For judges

| Time | Look at | What it shows |
|---|---|---|
| 1 min | [The public run](https://github.com/Marc-Dvci/cup-of-sugar/actions/runs/52519408097) | Ten machines lose their lender 100 times each, and go on 1,000 times out of 1,000 |
| 2 min, one server | [`sudo tests/one-server.sh`](#on-one-server-in-about-a-minute) | The same on your own server, 20 times, with no cluster |
| 5 min | [`protocol.zig`](source/worker/kernel/zig/protocol.zig) | Who may use a page: all the rules, and the test that walks every state they can reach |
| 5 min | [`settle.rs`](source/worker/vmm/src/vm/straddle/settle.rs) | What home may see of a borrowed processor, and how it goes on without the lender |
| 5 min | [`stand_in.rs`](source/worker/vmm/src/vm/straddle/stand_in.rs) | How an interrupt finds a processor that KVM does not have |
| 5 min | [Two things found on the way](#two-things-found-on-the-way) | A fault of Virtax's module, fixed in 0.1.27 from my report, and one of KVM's log of written pages |
| 10 min | [The 42 commits](https://github.com/Marc-Dvci/virtax/compare/f7d0ce586aff58cce5ab99763cbe4f42e5c55f2f...cup-of-sugar) | What was changed in Virtax, step by step |

## The hard part

A machine expects three things at every instant: all its processors see one memory, an interrupt sent is an interrupt received, and time is the same everywhere. KVM keeps all three inside
one server. Cup of Sugar keeps them between two, over the ordinary TCP between them, with KVM unchanged.

![One machine on two servers. On worker-1, its home: processors 0 to 7, stand-ins for 8 to 15 that pass interrupts on, the disks and the network card, the last settlement, and the host module. On worker-2: processors 8 to 15 and the host module. Pages go both ways between the two modules.](docs/how.png)

### One memory

Each 4 KiB page has one writer or any number of readers. A processor that touches a page it may not use takes a fault in Virtax's host module, which already answers every memory access of a
machine; the module now asks the other server, waits, and maps the page.

The rules fit in one file with no lock, page or socket in it ([`protocol.zig`](source/worker/kernel/zig/protocol.zig)), because its test has to hold them whole. It walks **every state a
page can reach between the two servers**, 32,266 of them, with messages that overtake one another, asks that arrive late and settlements in between. In each state it checks that whoever may read has the last
write, that nothing is mapped beyond its right, that nobody waits for nothing, and that home could go on alone from there. I then broke thirteen of the rules, one at a time, and the walk caught all
thirteen ([`broken-rules.sh`](tests/broken-rules.sh)).

Being right is the easy half. Two processors that want the same page would send it back and forth for ever, each losing it before it could use it, so a page stays until it has been of use
([`Keeping.zig`](source/worker/kernel/zig/Keeping.zig)). A program that changes server needs its memory there, hundreds of megabytes of it, so 64 pages travel together, and the
lender keeps those it turns out to be using. A block of pages that two programs keep wanting back from each other goes page by page from then on. Four connections carry pages, each sending, copying
and mapping beside the others, and a fifth carries only the asks, so that a processor which needs one page never queues behind a thousand that another one asked for.

With nested paging, the part of a processor that walks the page tables counts as a writer of every table it reads. Two servers could then never both hold a table, and every address
translation would cross the network. So the guest kernel names its tables by a second address, with one more high bit, and the module can tell the walker from the kernel: the walker may
mark a table it can only read, each server's marks are kept in its own copy, and they are merged when the page travels.

### Interrupts

Processors interrupt each other thousands of times a second, and KVM delivers that itself, so a lent processor would never hear of it. Its place at home is therefore taken by a stand-in:
the same KVM processor, with the machine's interrupt controller untouched, running a 4 KiB program instead of the machine. It sleeps. An interrupt wakes it, its handler writes the vector to a
port, the port leaves KVM, and the VMM sends one message to the server where the processor really is. Whatever sent the interrupt, a processor or a network card, cannot tell the difference.

### Time

Linux reads the time from the processor's counter and trusts it. The two servers' counters are compared by asking and halving the round trip. What error remains is shorter than the time
any message needs to cross, so no program can see a borrowed processor's clock run ahead of a home one. The counters drift by some microseconds a second, and are corrected while the
machine runs, never backwards.

### Losing the lender

A borrowed processor may have changed pages that exist nowhere else, and if its server dies, they are gone. So the lender runs ahead and home is shown nothing until it could do
without it. Whenever home asks for a page a borrowed processor changed, or one of them sends an interrupt or reaches for a disk, the lender holds its processors for a moment and sends one
settlement: their registers, what they ask for, and every page changed since the last. Home takes a settlement whole or not at all. When the lender vanishes, home starts the borrowed
processors itself from the last one. What they did since, nobody saw, so they do it again.

A page that has settled before goes as the 8-byte words that changed in it. The lender keeps what it sent last, home's own copy is exactly that, and home checks a sum of the whole page before
it makes the changes: a page that would come out any other way ends the loan, and home goes on from the settlement before. Under sixteen
`xz`, the network carries about a tenth of what whole pages would cost.

One program on each of the sixteen processors, doing nothing but watching the clock, shows what a loss costs. When the lending VMM is killed, its connections close and home hears of it
at once: the borrowed processors' programs run again 10 to 27 ms later. When worker-2 itself is reset, its kernel stops without a word, so home waits for a second of silence before it takes worker-2 for lost. The
borrowed programs then go on from the last settlement, 205 ms before the reset in this run:

![What the sixteen programs noticed. When worker-2 is reset, all of them stop. 1005 ms after the reset all sixteen run again, on worker-1.](docs/loss.png)

What the guard costs depends on how much a program rewrites, because a settlement goes through every page that changed since the last. Hashing and `gzip` keep their gain. `xz` and video encoders rewrite their
memory all the time, but they can also simply be started again, which is what `--unguarded` is for.

### A kernel that knows

Unmodified Linux runs on this, slowly: every tick writes a page all processors read, and the scheduler looks at every run queue. The guest kernel's patch (751 lines, active only on
a machine that may borrow) puts what both servers write on pages of its own, lets each server's idle processors look after their own side, and moves a program across when it has run for two
seconds, has spent a quarter of its time waiting for a processor, and would find one on the other side. All its threads go together, since they share its memory. A compiler's processes are over long
before that, so they stay at home.

## Two things found on the way

**The first write to memory nobody has touched interrupted the machine's other processors.** Before it maps a new page in the place of an old one, the module has to take the old one out of the
machine's page tables. It asked the kernel whether that page was mapped *anywhere*, and for memory that was never written the old one is the zero page, which always is. So those writes sent about four
interrupts each, to unmap nothing. I reported it with its cause, a test that counts the unmaps ([`first-writes.rs`](tests/first-writes.rs), in this repository's checks) and a patch
([#3019](https://github.com/boxd-sh/virtax/issues/3019)). Virtax confirmed it and fixed it in [0.1.27](https://github.com/boxd-sh/virtax/releases/tag/v0.1.27), whose notes give the measurement from the report: 7.4 s against 2.6 s
for 5 GiB of first writes. In my patch one bit for each page says whether anything was ever mapped *there*. It has nothing to do with borrowing and stands alone, 27 lines against the module of 0.1.23 ([`0001`](patches/0001-The-first-write-to-a-page-interrupts-no-processor-th.patch)).
Eight programs that fill 5 GB of new memory on a machine that has just started ([`fresh.c`](tests/fresh.c)) take 6.7 s on the virtual servers below with the module of 0.1.23 and 2.8 s with this patch, and the host's processors
interrupt each other 4,300 times instead of 5.6 million (medians of three runs each, 8 processors).

**KVM's log of written pages can lose a write, and then every write after it.** Settlements read which pages changed from KVM's dirty rings. KVM may take a processor off its core in the middle
of logging a page, and just then it writes a mark of its own into the machine's memory ("this processor is not running"), which it logs too, in the same slot. One write is lost, the ring is
left with a hole, and KVM's reset never gets past a hole, so from then on nothing that processor writes is logged. After 110 seconds of video encoding, 63,925 pages at home
were out of date and nothing had noticed. Linux took a fix in December 2026
([8edb2a45c382](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/commit/?id=8edb2a45c382)), which the Ubuntu 26.04 kernel of these servers does not have yet. So a lent processor runs without that
mark: KVM on the lender never hears where the machine wants it ([`stolen.rs`](source/worker/vmm/src/vm/straddle/stolen.rs)), and a log with a hole is never taken for whole ([`written.rs`](source/worker/vmm/src/vm/straddle/written.rs)): the lender is given up instead.

## In Virtax

| Part | What was added |
|---|---|
| Host module (`worker/kernel`) | The page protocol, the connections, settling: a memory that lies on two hosts |
| VMM (`worker/vmm`) | Handing a running processor over and back, stand-ins, clock, settlements, going on alone |
| Worker (`worker/bin`) | Lends a spare VMM to another worker's machine; keeps a machine borrowing as the cluster wants, and borrows again after a loss |
| Cluster (`cluster`) | Two changes under new rules 13; what is lent counts as room given; a worker that drains lends nothing |
| Control API, Rust SDK, `vx` | `Borrow` and `GiveBack`, `machine.borrow(…)`, `vx machine borrow` and `give-back` |
| Guest kernel (`guest/linux/straddle`) | A second kernel, booted only by machines with room to borrow |

Everything else a machine can do still works while it straddles: `capture`, `resize`, `plug`, `pause`, `resume`, `hibernate`, `wake` and `move`, onto the lender too.

## Tested

On two pairs of rented servers, each pair in one placement group. The real ones are AWS m5zn.metal: 24 cores, 48 threads and a 100 Gb network card each, with nothing under KVM. The virtual ones are c8i.4xlarge, 16 threads each, virtual
machines themselves, so KVM is nested there and each exit and each flush costs more; the film was shot on those. Both pairs ran the release built from these patches as described below; the comparison of memories and Virtax's own
tests ran on builds of the same source made for tests. The logs are in [`results`](results), those of the real servers in [`results/real-servers`](results/real-servers).

| On two servers | Real | Virtual |
|---|---|---|
| Everything Virtax does to a running machine, done to one that straddles ([`whole.sh`](tests/whole.sh)): capture, resize, plug, pause, hibernate, the lender killed, moved onto its lender | 8,099,256 checked steps, 0 wrong | 9,737,513 checked steps, 0 wrong |
| Eight TCP connections held open through 20 borrows, the lender killed in some of them ([`talk.sh`](tests/talk.sh)) | 6 killed: 3,437,574 checked answers, 0 wrong, no connection broken | 9 killed: 1,752,289 checked answers, 0 wrong, no connection broken |
| Eight stays of 75 s under sixteen video encoders or sixteen `xz`, the lender compiling beside them, with a module that compares the memory of both servers as each stay ends ([`compare-memory.patch`](tests/compare-memory.patch)) | 0 pages differ, of 414,539 to 894,086 the lender held as each stay ended | 0 pages differ |
| Twenty borrows under sixteen video encoders and the checker, the lender killed in some of them ([`often.sh`](tests/often.sh)) | 7 killed: 0 wrong, the machine never restarted | 8 killed: 0 wrong, the machine never restarted |
| The lending server reset in the middle of the work (`sysrq b`), the checker running on eight processors of its own and eight borrowed ([`reset.sh`](tests/reset.sh)) | twice, once under the checker: 0 wrong; eight processors again after 1.3 s; borrows again by itself once the server is back | three times: 0 wrong; eight processors again after 1.2 to 1.4 s; borrows again by itself once the server is back |

| On one server, or none | Result |
|---|---|
| Every state a page can reach, and thirteen broken rules ([`broken-rules.sh`](tests/broken-rules.sh), in this repository's checks too) | 32,266 states hold, 13 of 13 caught |
| One machine on [one server](#on-one-server-in-about-a-minute), its lender lost 1,000 times: 900 times killed, 100 times frozen ([`one-server.sh`](tests/one-server.sh), [its log](results/one-server-1000.txt)) | 26,124,348 checked steps inside and 13,856,578 checked answers over eight TCP connections, 0 wrong, none broken, never started again; on its own processors again within 0.3 s of a kill and 1.3 s of a silence |
| The same on GitHub's servers, in [a public run](https://github.com/Marc-Dvci/cup-of-sugar/actions/runs/52519408097): ten machines, each losing its lender 100 times | 23,142,605 checked steps and 7,386,396 checked answers, 0 wrong, no connection broken, none started again |
| Virtax's own tests, with the patches, on the virtual servers | 5,725 of 5,728 in the workspace and 121 of 129 in the host module pass, 20 of them for straddling. Seven of the module's other eight fail on Virtax's own module on these servers too |

[`check.c`](tests/check.c) is what "checked" means in the first row: processes that share memory, locks, pipes and files, hop from processor to processor, and check everything they read.

### Speed

On the real servers: medians of three rounds, and for guarded `xz` of the five runs that finished ([every run](results/real-servers/timings.txt)). In brackets, how many times faster than on its own eight processors.
[`jobs.sh`](tests/jobs.sh) has the jobs, Debian 13's own programs, in a machine of 16 GB.

| Job | 8 of its own | 8 + 8, unguarded | 8 + 8, guarded | 16 on one server |
|---|---:|---:|---:|---:|
| sha256, GB/s | 4.6 | 6.9 (1.50×) | 6.9 (1.49×) | 9.2 (1.99×) |
| xz, 16 files of 48 MB, s | 37.6 | 23.1 (1.63×) | 88.8 (0.42×) | 19.2 (1.96×) |
| gzip, 16 files of 48 MB, s | 13.6 | 9.4 (1.44×) | 10.1 (1.34×) | 6.8 (2.00×) |
| H.264, 16 encoders, s | 80.0 | 50.5 (1.58×) | 96.2 (0.83×) | 42.3 (1.89×) |
| Redis from source, make, s | 9.8 | 11.2 (0.87×) | 11.8 (0.83×) | 6.8 (1.44×) |
| PostgreSQL, pgbench -S, thousand transactions/s | 214.9 | 124.9 (0.58×) | 129.4 (0.60×) | 419.0 (1.95×) |
| threads on one lock, s | 2.3 | 1.9 (1.21×) | 1.9 (1.21×) | 1.9 (1.19×) |

On the virtual servers, unguarded: 1.48 times for sha256, 1.44 for `xz`, 1.28 for `gzip` and 1.22 for H.264 ([every run](results/timings.txt)).

## Run it

### On one server, in about a minute

No cluster and no second server: two of Virtax's monitors run side by side, and the second plays the lender. One machine borrows two processors, works on all four, and loses its lender, twenty
times over. `check.c` works inside it all along and eight checked TCP connections stay open from outside. It needs x86-64, `/dev/kvm` and Linux 6.17 or later, here on Ubuntu 26.04:

```bash
sudo apt install -y build-essential linux-headers-$(uname -r) busybox-static e2fsprogs iproute2 curl
git clone https://github.com/Marc-Dvci/cup-of-sugar && cd cup-of-sugar
sudo tests/one-server.sh                                     # 20 losses; it fetches 22 MB and takes its module out again
```

```text
building the host module for 7.0.0-1021-aws
one machine: 2 processors of its own, 2 to borrow; second 0: 148897 steps/s, 0 wrong
10 lenders lost in 21 s; the machine runs on: second 21: 3703 steps/s, 0 wrong
20 lenders lost in 40 s; the machine runs on: second 39: 235 steps/s, 0 wrong

20 of 20 losses survived in 40 s, by one machine that never started again
  its own processors alone again after a kill:   half within 78 ms, all within 111
  after a lender that fell silent:               half within 1014 ms, all within 1037   (home waits for a second of silence)
  between the two meanwhile:                      29000 settlements, 693368 pages
  inside:  CHECK over: all right: 1132011 steps, 45280440 additions, 282633 turns, 0 wrong, 0 died, clock back 0 ns at most
  outside: TALK over: 8 connections, 713618 answers, 0 wrong, 0 broke, the longest answer took 948094 us
```

The checker is the hardest case there is, on purpose: all its processes write the same pages, so while processors are lent nearly every step waits for a page to cross. That is why it counts fewer steps a second then.

`UNGUARDED=1` before it shows what the guard is for: the machine ends with its first lender. [The public run](https://github.com/Marc-Dvci/cup-of-sugar/actions/runs/52519408097) does both on GitHub's servers.

### On two servers

Two servers with x86-64, KVM and Linux 6.17 or later, and passwordless `sudo` over SSH, as for any Virtax worker, and an NVMe-oF pool both reach ([`tools/pool`](tools/pool) makes one out of a file).

**Install the finished release.** It is Virtax 0.1.23 with the programs, the host module and the second guest kernel built from these patches, and Virtax's own installer, unchanged:

```bash
git clone https://github.com/Marc-Dvci/cup-of-sugar && cd cup-of-sugar
curl -fL https://github.com/Marc-Dvci/cup-of-sugar/releases/download/v1.0.1/cup-of-sugar-release.tar | tar x     # release/
(cd release && python3 -m http.server 8099 &)
$EDITOR tools/cluster.toml                                   # your two servers, and where the release is served
release/releases/0.1.23-straddle.3/virtax-install-linux-x86_64 up tools/cluster.toml
```

**Or build it,** which took a quarter of an hour on 16 threads:

```bash
git clone https://github.com/Marc-Dvci/cup-of-sugar
git clone https://github.com/boxd-sh/virtax && cd virtax && git checkout f7d0ce586aff58cce5ab99763cbe4f42e5c55f2f
git am --whitespace=nowarn ../cup-of-sugar/patches/000*.patch
./setup --release --without-go-modules                       # Virtax's own build tools
guest/linux/straddle/build ~/straddle-kernel                 # the second guest kernel
../cup-of-sugar/tools/make-release . ~/official ~/straddle-kernel/bzImage-straddle ~/release
```

`make-release` takes the files of the official release 0.1.23 into `~/official` and puts these programs, this host module and one more kernel in their place. `~/release` is then served as above.

Then, with the `vx` of that release, the commands at the top of this page. `tests/whole.sh MACHINE 2`, `tests/talk.sh MACHINE PEER`, `tests/often.sh MACHINE` and `tests/reset.sh MACHINE` (which resets the
lender's host) repeat the checks above on your own two workers, and `tests/jobs.sh`, inside a machine, the timings.

### What it needs

- Both servers are x86-64 with KVM. Mine were two of the same type, both times.
- The machine is made with room to borrow (`--borrows`), since it then boots the second guest kernel. It borrows from one other worker at a time.
- The two servers share a private network. A secret made for each loan opens the connections between them; the pages themselves travel as they are, not encrypted.
- Borrowing pays for work that keeps to its own memory, such as compressing, encoding or hashing. Processes that share what they write, like a database's, run best at home.

## What is new

All of it was written during the hackathon, from 27 December 2026 on, against Virtax at commit `f7d0ce586`:
[the 42 commits, one by one](https://github.com/Marc-Dvci/virtax/compare/f7d0ce586aff58cce5ab99763cbe4f42e5c55f2f...cup-of-sugar). The patches add 15,772 lines and take out 136, so a machine
without room to borrow runs as it did. Virtax gave it the ground to stand on: a host module that answers every fault of a machine's memory, a VMM that can save and restore one
processor at a time, and a cluster whose every node applies the same changes in the same order.

## Who did this before

Running one machine on several servers is an old wish. [GiantVM](https://github.com/GiantVM) does it on QEMU, ScaleMP and TidalScale sold it, and
[FragVisor](https://ssrg.ece.vt.edu/papers/eurosys23.pdf) moves processors between servers while the machine runs, over InfiniBand. FragVisor's checkpoints stop every processor of the machine,
and it leaves a server that is about to fail before it does. Cup of Sugar works over the Ethernet between two ordinary servers and expects the lender to vanish without a word. The rule that
makes this possible, show nothing you could not go on from, is the one [Remus](https://www.usenix.org/legacy/event/nsdi08/tech/full_papers/cully/cully_html/index.html) used in 2008 to keep a twin of a whole machine.

## Licence

The host module's code and the guest kernel's patch are GPL-2.0-only, like what they change. The patches to the rest of Virtax stay under
[Virtax's own licence](https://github.com/boxd-sh/virtax/blob/main/LICENSE). The tools and tests in this repository are MIT.
