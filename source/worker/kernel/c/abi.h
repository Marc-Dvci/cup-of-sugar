#ifndef VIRTAX_ABI_H
#define VIRTAX_ABI_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define VIRTAX_NAME_SIZE 64
#define VIRTAX_NO_SUCH_MEMORY 5
#define VIRTAX_KIND 'x'
/*
 * The number of this ABI: the ioctls and their structs, here, in abi.zig and
 * in src/abi.rs, which must all say the same. Whoever changes any of them
 * makes it one more in all three. The module will not load when abi.zig
 * says another, and programs refuse a module whose number they do not know.
 */
#define VIRTAX_ABI 4

struct virtax_open {
	char layer[VIRTAX_NAME_SIZE];
	/* The layer's size, in bytes: a whole number of pages. */
	u64 size;
	u32 failure;
	u32 reserved;
};

struct virtax_runs {
	/* The address of the caller's array of `capacity` Pages. */
	u64 runs;
	/* How many Pages `runs` has room for (a count of entries). */
	u64 capacity;
	/* How many Pages the module wrote to `runs` (a count of entries). */
	u64 count;
};

/*
 * mode VIRTAX_TAKE_OPEN takes the memory open: write() may go on laying into
 * its regions until the taker seals it (VIRTAX_MEMORY_SEAL), which a vmm
 * does before it first runs the machine. Any other take is sealed at once.
 */
#define VIRTAX_TAKE_OPEN 1

struct virtax_take {
	char memory[VIRTAX_NAME_SIZE];
	/* The memory's size, in bytes, as the module answers it. */
	u64 size;
	u32 failure;
	u32 mode;
};

/*
 * A taken memory may be mapped a second time, at this offset past its own: for
 * the processors' page-table walkers, where the machine has them come by
 * addresses of their own (guest/linux/straddle). Both mappings show the same
 * pages; what is written through the second is only marks a walker makes, which
 * a straddling memory takes for no change of the page.
 */
#define VIRTAX_WALKED_AT (1ULL << 45)

#define VIRTAX_MEMORY_TAKE _IOWR(VIRTAX_KIND, 1, struct virtax_take)
#define VIRTAX_MEMORY_SEAL _IO(VIRTAX_KIND, 3)

struct virtax_release {
	/* The first page to give back, as a page's index in the memory (in pages, not bytes). */
	u64 first;
	/* How many pages to give back (in pages, not bytes). */
	u64 count;
	/* How many pages were given back (in pages, not bytes). */
	u64 released;
};

#define VIRTAX_MEMORY_RELEASE _IOWR(VIRTAX_KIND, 2, struct virtax_release)

/*
 * Has the taken memory lie on two hosts, this one and the one that `count`
 * connected TCP sockets lead to, whose module is asked the same with the other
 * `home`: one of the two is the home of the machine whose memory it is, which
 * has every page at first. From then on a page written on one host is never
 * read as it was before on the other. The sockets are the module's to use until
 * VIRTAX_MEMORY_GATHER, or until the memory's file is closed.
 *
 * At home it may be asked once for each of VIRTAX_MOST_LENDERS `lender`s: the memory then
 * lies on all of those hosts. Each knows of home alone, and is gathered or lost by itself.
 * Away, `lender` is 0.
 */
#define VIRTAX_MOST_LINKS 16
#define VIRTAX_MOST_LENDERS 4

struct virtax_across {
	u32 home;
	u32 count;
	s32 sockets[VIRTAX_MOST_LINKS];
	/* How long a page that has come stays before it may go again. */
	u32 hold_us;
	/* How long an answer is looked for before it is slept for. */
	u32 spin_us;
	/* How many pages at most come along with one that is asked for. */
	u32 ahead;
	/*
	 * Whether the memory settles, on both hosts or on neither: then away may be
	 * lost at any moment and home goes on from the last settlement, whole
	 * (VIRTAX_MEMORY_SETTLE). VIRTAX_SETTLES_LOGGED, away: every settlement is told
	 * which pages were written, and none of them is protected to find that out.
	 */
	u32 settles;
	u32 lender;
};

#define VIRTAX_SETTLES 1
#define VIRTAX_SETTLES_LOGGED 2

/*
 * Away, where the memory settles, none of the machine's processors running here:
 * sends home every page changed since the last settlement, with `size` bytes at
 * `state` that home is told with them (VIRTAX_MEMORY_TOLD): the processors
 * themselves, and what they asked of anyone else. Home has all of it or none.
 * Says which settlement it was, counted from 1. Of a memory that is logged, `count`
 * numbers at `pages` say which of its pages the processors wrote since the last
 * settlement, in any order and as often as may be: at least each that they did.
 */
#define VIRTAX_MOST_STATE (16 << 20)
#define VIRTAX_MOST_LOGGED (16 << 20)

struct virtax_settle {
	u64 state;
	u64 size;
	u64 round;
	u64 pages;
	u64 count;
};

/*
 * At home: waits for the next settlement of `lender`'s and takes its state, at most `size`
 * bytes of it to `state`; `size` then says how large it is, and the state is kept
 * for a larger buffer when it did not fit. Settlement 0 says that the other host is
 * gone and there are no more.
 */
struct virtax_told {
	u64 state;
	u64 size;
	u64 round;
	u64 lender;
};

/*
 * At home: brings every page back that `lender` has, and the memory does not lie there any
 * more. Nothing of the machine may run on that host any more. `missing` says how
 * many pages it had and went with. Away: lets the memory go.
 */
struct virtax_gather {
	u64 missing;
	u64 lender;
};

/* What has crossed between the two hosts since, as this one counts it. */
#define VIRTAX_COUNT_SENT 0
#define VIRTAX_COUNT_SENT_PAGES 1
#define VIRTAX_COUNT_CAME_PAGES 2
#define VIRTAX_COUNT_FOR_READ 3
#define VIRTAX_COUNT_FOR_WRITE 4
#define VIRTAX_COUNT_BESIDE 5
#define VIRTAX_COUNT_LATER 6
#define VIRTAX_COUNT_WAITS 7
#define VIRTAX_COUNT_WAITED_NS 8
#define VIRTAX_COUNT_SETTLED 9
#define VIRTAX_COUNT_SETTLED_PAGES 10
/* Of the pages sent, those that went as what changed in them. */
#define VIRTAX_COUNT_SENT_CHANGES 11
#define VIRTAX_COUNTS 16

struct virtax_crossings {
	/* The other host is gone, or no longer answers. */
	u64 broken;
	u64 counts[VIRTAX_COUNTS];
	u64 lender;
};

#define VIRTAX_MEMORY_ACROSS _IOW(VIRTAX_KIND, 4, struct virtax_across)
#define VIRTAX_MEMORY_GATHER _IOWR(VIRTAX_KIND, 5, struct virtax_gather)
#define VIRTAX_MEMORY_CROSSINGS _IOWR(VIRTAX_KIND, 6, struct virtax_crossings)
#define VIRTAX_MEMORY_SETTLE _IOWR(VIRTAX_KIND, 7, struct virtax_settle)
/*
 * Away: waits until the next settlement is wanted, by home for a page only that can
 * give it or by VIRTAX_MEMORY_WANT here; -EPIPE once home is gone.
 */
#define VIRTAX_MEMORY_WANTED _IO(VIRTAX_KIND, 8)
#define VIRTAX_MEMORY_WANT _IO(VIRTAX_KIND, 9)
#define VIRTAX_MEMORY_TOLD _IOWR(VIRTAX_KIND, 10, struct virtax_told)

#define VIRTAX_STORAGE_OUTGOING _IOWR(VIRTAX_KIND, 1, struct virtax_open)
#define VIRTAX_STORAGE_INCOMING _IOWR(VIRTAX_KIND, 2, struct virtax_open)
#define VIRTAX_STORAGE_PAGES _IOWR(VIRTAX_KIND, 3, struct virtax_runs)
#define VIRTAX_STORAGE_FINISH _IO(VIRTAX_KIND, 4)

#endif
