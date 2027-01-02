/*
 * The link of a memory that lies on two hosts (zig/Straddle.zig): what each may
 * do with every page, the messages about them, and the faults that wait.
 *
 * At home a memory may have several, each to another host that knows of home alone. They are in a
 * list that is read under a page's bucket, and changed under the module's lock: one taken out
 * of it is let go of only once every bucket was free since.
 *
 * A straddling memory has a few TCP connections to the other host, made and
 * trusted by whoever hands them over. A page's messages all go by one of them,
 * so that they arrive in the order they were sent: but for what away asks, which has
 * the last of them to itself and waits behind no page. Each is read by a thread of
 * its own, which never waits for the other host: whoever has something to send
 * sends it at once if the connection takes it, and leaves it to a work
 * otherwise, so that two hosts never wait for each other to read.
 *
 * Where the memory settles, away keeps account of the pages that change. While its
 * vmm has the machine's processors there held still it tells those pages from the
 * rest, and what changed in them. Home keeps what comes apart, link by link, until every
 * link that brings settlements has said that this one is whole, and only then takes it: a link
 * that ends before leaves home with the settlement before, and nothing of this one.
 *
 * Settlements have links of their own, where there are enough: a settlement may be tens of
 * megabytes, and a page that home asks for, which away only read, is not to wait behind
 * them. So an answer about a page says in which settlement the page was told last, and
 * home leaves it until that one is its own.
 *
 * A page is told as the words that changed in it since home had it last (changes.h): away
 * keeps it as home gave it, or as it told it last, and home's own copy is as it was then. Both keep a sum of it, and
 * before a settlement is whole home looks whether every page would come out with the sum it is
 * told with: a page that would not ends the link, and home goes on from the settlement
 * before.
 */
#include <linux/bitops.h>
#include <linux/delay.h>
#include <linux/file.h>
#include <linux/hash.h>
#include <linux/highmem.h>
#include <linux/kref.h>
#include <linux/kthread.h>
#include <linux/ktime.h>
#include <linux/net.h>
#include <linux/prefetch.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <net/sock.h>
#include <net/tcp.h>
#include <net/tcp_states.h>

#include "abi.h"
#include "virtax.h"
#include "changes.h"

/* protocol.zig's kinds and rights, as they are sent. */
#define VIRTAX_ASK 1
#define VIRTAX_TAKE 3
#define VIRTAX_SWEEP 9
/* Those that are about no page. */
#define VIRTAX_FLUSH 0x40
#define VIRTAX_FLUSHED 0x41
/* All of a settlement has been said on this link: `page` says which it is. */
#define VIRTAX_WHOLE 0x42
/* Pages of a settlement, each a struct virtax_record. */
#define VIRTAX_CHUNK 0x43
#define VIRTAX_LEFT 4
#define VIRTAX_BACK 5

/* protocol.zig's Settling. */
#define VIRTAX_NEVER 0
#define VIRTAX_BETWEEN 1
#define VIRTAX_NOW 2

/* protocol.zig's contents; bytes that are all zeros are not sent. */
#define VIRTAX_BYTES 1
#define VIRTAX_MARKS 2
#define VIRTAX_ZEROS 3
/* As much as one message of a settlement has at most. */
#define VIRTAX_CHUNK_BYTES (64U << 10)
/* So many pages are kept as they were sent at most: a GiB. */
#define VIRTAX_KEPT_MOST (1ULL << (30 - PAGE_SHIFT))

/* protocol.Page's `leaves`. */
#define VIRTAX_LEAVES BIT(14)

struct virtax_said {
	__le64 page;
	/*
	 * Of VIRTAX_TAKE and VIRTAX_SWEEP: which others of the 64 pages around `page` it is about too, a bit
	 * for each. Of VIRTAX_LEFT and VIRTAX_BACK: the settlement the page was told in last.
	 */
	__le64 also;
	u8 kind;
	u8 right;
	/* What comes with it: nothing (0), zeros, or the page's bytes or marks after it. */
	u8 content;
	u8 reserved;
	/* Of VIRTAX_WHOLE: the bytes of the settlement's state after it. Of VIRTAX_CHUNK: of its records. */
	__le32 size;
} __packed;

struct virtax_going {
	struct list_head list;
	struct virtax_said said;
	struct page *page;
	/* Of VIRTAX_WHOLE: the settlement's state. Of VIRTAX_CHUNK: its records, in a room that is used again or not. */
	void *state;
	bool room;
	/* How much of it the connection has taken. */
	u32 taken;
#ifdef VIRTAX_TEST_HOOKS
	bool refused;
#endif
};

/* A page away owes home. */
struct virtax_owed {
	struct list_head list;
	u64 offset;
};

/* A chunk of a settlement, kept apart by home until that is whole. */
struct virtax_chunk {
	struct list_head list;
	struct work_struct work;
	struct virtax_link *link;
	u32 size;
	u8 bytes[] __aligned(8);
};

/* An answer about a page that came before the settlement it was told in. */
struct virtax_early {
	struct list_head list;
	struct virtax_said said;
	struct page *page;
};

/* A whole settlement's state, for home's vmm. */
struct virtax_state {
	struct list_head list;
	u64 round;
	u32 size;
	u8 bytes[];
};

struct virtax_link {
	struct virtax_straddle *straddle;
	struct socket *socket;
	struct task_struct *reader;
	/* What is to be sent, in order; and who sends now. */
	spinlock_t lock;
	struct list_head going;
	atomic_t queued;
	struct mutex sending;
	struct work_struct rest;
#ifdef VIRTAX_TEST_HOOKS
	u32 refusals;
#endif
	struct completion flushed;
	/*
	 * Home: what this link brought of the settlement that is not whole yet, how many chunks of it are
	 * looked at or put in place now, and what was wrong with one.
	 */
	struct list_head apart;
	atomic_t working;
	int wrong;
	wait_queue_head_t rested;
};

/* A message left for later, or an ask parked until this host has its answer. */
struct virtax_late {
	struct list_head list;
	u64 page;
	u32 kind;
	u32 right;
	ktime_t due;
};

#define VIRTAX_WAITS_BITS 8
#define VIRTAX_USERS 256
/* More than this many messages waiting to be sent hold up who can wait. */
#define VIRTAX_QUEUED_MOST 2048

struct virtax_straddle {
	struct kref refs;
	void *memory;
	/* The next of the memory's. */
	struct virtax_straddle *next;
	bool home;
	bool broken;
	bool ending;
	/* Home: everything is being brought back, and nothing more is given beside. */
	bool flushing;
	/* The memory settles, and is told what was written; away, it does so now. */
	bool settles;
	bool logged;
	bool settling;
	u32 hold_us;
	u32 spin_us;
	u32 ahead;
	u64 pages;
	/*
	 * For each page: its protocol.Page, and its Keeping.Seen; for each 64, their
	 * Keeping.Group; for each thread that uses the memory, by its number, its
	 * Keeping.User.
	 */
	u16 *states;
	u64 *seen;
	u64 *groups;
	u64 users[VIRTAX_USERS];
	u32 count;
	/*
	 * How many of the links have pages, from the first; and those that have settlements, from `tells`
	 * on: others, when there are enough.
	 */
	u32 paged;
	u32 tells;
	u32 telling;
	struct virtax_link links[VIRTAX_MOST_LINKS];
	wait_queue_head_t waits[1 << VIRTAX_WAITS_BITS];
	spinlock_t late_lock;
	struct list_head late;
	struct list_head parked;
	atomic_t late_added;
	wait_queue_head_t late_wait;
	struct task_struct *later;
	/* Away: the links home has asked for everything back on. */
	atomic_t flushes;
	struct work_struct flush;
	/*
	 * Away: the groups of 64 pages in which some changed since the last settlement,
	 * each once (`noted`), in one of two lists: the other is being settled. And the
	 * pages owed to home at the next, whose word is `round`.
	 */
	spinlock_t changed_lock;
	unsigned long *noted;
	u32 *changed[2];
	u32 changes;
	u8 noting;
	struct list_head owed;
	bool wanted;
	wait_queue_head_t want_wait;
	struct mutex settle_lock;
	u64 round;
	/* The settlement under way: the groups it is in, which are the list not noted in, and its state. */
	bool cut;
	u32 cut_groups;
	u32 cut_size;
	void *cut_state;
	struct work_struct copying;
	/*
	 * For each page, the settlement it changed in last, and in how many in a row; of
	 * those that stay open, in how many it did not, and what was sent of it last.
	 */
	u32 *changed_in;
	/* Where pages are logged: the settlement each was looked at for last. */
	u32 *looked_in;
	u8 *times;
	struct xarray sent;
	/* Where pages are logged: each as home had it last, while it is away's to write; and of how many. */
	struct page **kept;
	atomic64_t keeps;
	/* Both: the sum of each page as home had it last, 0 while nobody reckoned it. */
	u64 *sums;
	/* That of a page of zeros. */
	u64 zeros;
	/*
	 * Home: how many links have said all of the next settlement, the last that is whole,
	 * how many links still put it in place, and the states of settlements untaken.
	 */
	u32 words;
	u64 whole;
	atomic_t takers;
	wait_queue_head_t whole_wait;
	struct list_head told;
	/* Home: answers about pages of a settlement that is not its own yet. */
	struct list_head early;
	atomic_t ended;
	/* Apart from what whoever counts also reads. */
	atomic64_t counts[VIRTAX_COUNTS] ____cacheline_aligned_in_smp;
};

static struct workqueue_struct *virtax_rest;
/* Copying and sending: the machine waits for both. */
static struct workqueue_struct *virtax_side_by_side;
/* Home: looking at what settled, and putting it in place. */
static struct workqueue_struct *virtax_taking;
static struct kmem_cache *virtax_goings;

/*
 * Room for the chunks of settlements, used again: many kernels clear what they allocate, and
 * to clear 64 KiB takes longer than to fill them.
 */
#define VIRTAX_ROOM (sizeof(struct virtax_chunk) + VIRTAX_CHUNK_BYTES)
#define VIRTAX_ROOMS_MOST 512

static DEFINE_SPINLOCK(virtax_rooms_lock);
static LIST_HEAD(virtax_rooms);
static u32 virtax_rooms_kept;

static void *virtax_room_get(void)
{
	struct list_head *room = NULL;

	spin_lock(&virtax_rooms_lock);
	if (!list_empty(&virtax_rooms)) {
		room = virtax_rooms.next;
		list_del(room);
		virtax_rooms_kept--;
	}
	spin_unlock(&virtax_rooms_lock);
	return room ?: kvmalloc(VIRTAX_ROOM, GFP_KERNEL | __GFP_NOFAIL);
}

static void virtax_room_put(void *room)
{
	spin_lock(&virtax_rooms_lock);
	if (virtax_rooms_kept < VIRTAX_ROOMS_MOST) {
		list_add((struct list_head *)room, &virtax_rooms);
		virtax_rooms_kept++;
		room = NULL;
	}
	spin_unlock(&virtax_rooms_lock);
	kvfree(room);
}

static void virtax_rooms_free(void)
{
	struct list_head *room, *next;

	list_for_each_safe(room, next, &virtax_rooms)
		kvfree(room);
	INIT_LIST_HEAD(&virtax_rooms);
	virtax_rooms_kept = 0;
}

static void virtax_count(struct virtax_straddle *straddle, u32 which, u64 by)
{
	atomic64_add(by, &straddle->counts[which]);
}

bool virtax_straddle_is_home(void *of)
{
	return ((struct virtax_straddle *)of)->home;
}

void *virtax_straddle_next(void *of)
{
	return smp_load_acquire(&((struct virtax_straddle *)of)->next);
}

void virtax_straddle_set_next(void *of, void *next)
{
	smp_store_release(&((struct virtax_straddle *)of)->next, next);
}

bool virtax_straddle_is_broken(void *of)
{
	return READ_ONCE(((struct virtax_straddle *)of)->broken);
}

u16 *virtax_straddle_states(void *of)
{
	return ((struct virtax_straddle *)of)->states;
}

u32 virtax_straddle_settling(void *of)
{
	struct virtax_straddle *straddle = of;

	if (!straddle->settles)
		return VIRTAX_NEVER;
	return READ_ONCE(straddle->settling) ? VIRTAX_NOW : VIRTAX_BETWEEN;
}

u32 virtax_straddle_ahead(void *of)
{
	return READ_ONCE(((struct virtax_straddle *)of)->ahead);
}

bool virtax_straddle_is_flushing(void *of)
{
	return READ_ONCE(((struct virtax_straddle *)of)->flushing);
}

void virtax_straddle_gave_beside(void *of)
{
	virtax_count(of, VIRTAX_COUNT_BESIDE, 1);
}

/* Keeping.Clock: the time in about microseconds, never 0. */
u32 virtax_straddle_now(void)
{
	return (u32)(ktime_get_ns() >> 10) | 1;
}

u64 *virtax_straddle_seen(void *of)
{
	return ((struct virtax_straddle *)of)->seen;
}

u64 *virtax_straddle_users(void *of)
{
	return ((struct virtax_straddle *)of)->users;
}

u64 *virtax_straddle_groups(void *of)
{
	return ((struct virtax_straddle *)of)->groups;
}

/* The thread that asks, by its place among the users. */
u32 virtax_straddle_user(void)
{
	return (u32)current->pid % VIRTAX_USERS;
}

u32 virtax_straddle_hold_us(void *of)
{
	return READ_ONCE(((struct virtax_straddle *)of)->hold_us);
}

static void virtax_straddle_free(struct kref *refs)
{
	struct virtax_straddle *straddle = container_of(refs, struct virtax_straddle, refs);
	unsigned long offset;
	struct page *sent;

	for (offset = 0; straddle->kept && offset < straddle->pages; offset++)
		if (straddle->kept[offset])
			put_page(straddle->kept[offset]);
	kvfree(straddle->kept);
	kvfree(straddle->sums);
	kvfree(straddle->states);
	kvfree(straddle->seen);
	kvfree(straddle->groups);
	kvfree(straddle->noted);
	kvfree(straddle->changed[0]);
	kvfree(straddle->changed[1]);
	kvfree(straddle->changed_in);
	kvfree(straddle->looked_in);
	kvfree(straddle->times);
	xa_for_each(&straddle->sent, offset, sent)
		put_page(sent);
	xa_destroy(&straddle->sent);
	kvfree(straddle->cut_state);
	kvfree(straddle);
}

void virtax_straddle_hold(void *of)
{
	kref_get(&((struct virtax_straddle *)of)->refs);
}

void virtax_straddle_put(void *of)
{
	kref_put(&((struct virtax_straddle *)of)->refs, virtax_straddle_free);
}

static wait_queue_head_t *virtax_straddle_waits(struct virtax_straddle *straddle, u64 offset)
{
	return &straddle->waits[hash_64(offset, VIRTAX_WAITS_BITS)];
}

void virtax_straddle_wake(void *of, u64 offset)
{
	wait_queue_head_t *waits = virtax_straddle_waits(of, offset);

	if (wq_has_sleeper(waits))
		wake_up_all(waits);
}

static void virtax_straddle_wake_all(struct virtax_straddle *straddle)
{
	u32 at;

	for (at = 0; at < ARRAY_SIZE(straddle->waits); at++)
		wake_up_all(&straddle->waits[at]);
}

/* The other host is gone, or said what it never says: nobody waits for it any more. */
static void virtax_straddle_break(struct virtax_straddle *straddle, const char *why, int error)
{
	u32 at;

	if (xchg(&straddle->broken, true))
		return;
	if (!READ_ONCE(straddle->ending))
		pr_info("virtax_host: a straddling memory has lost its other host: %s (%d)\n", why, error);
	smp_mb();
	virtax_straddle_wake_all(straddle);
	for (at = 0; at < straddle->count; at++) {
		kernel_sock_shutdown(straddle->links[at].socket, SHUT_RDWR);
		complete_all(&straddle->links[at].flushed);
	}
	wake_up_all(&straddle->late_wait);
	wake_up_all(&straddle->want_wait);
	wake_up_all(&straddle->whole_wait);
}

/*
 * Whether a fault on the page can do something: the page may be used so, or
 * the answer asked for has come. protocol.Page has `here` in its lowest two
 * bits and `asked` in its third two; and VIRTAX_LEAVES, which has who would write
 * the page wait until it has gone. Where the memory settles, home waits past
 * the loss of the other host, until it has gathered what it goes on with.
 */
static bool virtax_straddle_answered(struct virtax_straddle *straddle, u64 offset, bool write)
{
	u16 state = READ_ONCE(straddle->states[offset]);

	if ((state & 3) >= (write ? 2 : 1))
		return !write || !(state & VIRTAX_LEAVES) || READ_ONCE(straddle->broken);
	if (READ_ONCE(straddle->broken))
		return !(straddle->settles && straddle->home);
	return !(state >> 4 & 3);
}

bool virtax_straddle_wait(void *of, u64 offset, bool write, struct vm_fault *vmf, u32 most_us)
{
	struct virtax_straddle *straddle = of;
	wait_queue_head_t *waits = virtax_straddle_waits(straddle, offset);
	unsigned int state = TASK_UNINTERRUPTIBLE;
	ktime_t began = ktime_get();
	ktime_t until = ktime_add_us(began, READ_ONCE(straddle->spin_us));
	ktime_t most = ktime_add_us(began, most_us);
	bool answered;
	DEFINE_WAIT(wait);

	if (most_us || vmf->flags & FAULT_FLAG_INTERRUPTIBLE)
		state = TASK_INTERRUPTIBLE;
	else if (vmf->flags & FAULT_FLAG_KILLABLE)
		state = TASK_KILLABLE;
	/*
	 * An answer takes about as long as going to sleep and being woken does:
	 * the processor has nothing else to do for its machine meanwhile.
	 */
	while (!virtax_straddle_answered(straddle, offset, write)) {
		if (need_resched() || signal_pending(current) || ktime_after(ktime_get(), until))
			break;
		cpu_relax();
	}
	for (;;) {
		prepare_to_wait(waits, &wait, state);
		answered = virtax_straddle_answered(straddle, offset, write);
		/* Who may not wait for long holds locks that home needs to go on alone. */
		if (answered || signal_pending_state(state, current) || (most_us && READ_ONCE(straddle->broken)))
			break;
		if (!most_us)
			schedule();
		else if (!schedule_hrtimeout(&most, HRTIMER_MODE_ABS))
			break;
	}
	finish_wait(waits, &wait);
	virtax_count(straddle, VIRTAX_COUNT_WAITS, 1);
	virtax_count(straddle, VIRTAX_COUNT_WAITED_NS, ktime_to_ns(ktime_sub(ktime_get(), began)));
	return answered;
}

/* Sending. */

static struct virtax_link *virtax_link_of(struct virtax_straddle *straddle, u64 offset)
{
	return &straddle->links[(offset >> 6) % straddle->paged];
}

/*
 * The link away asks for the page by: one without pages, until it gives everything back.
 * An ask must not overtake the page it is about, and what is given back is not asked for.
 */
static struct virtax_link *virtax_link_for_ask(struct virtax_straddle *straddle, u64 offset)
{
	if (atomic_read(&straddle->flushes))
		return virtax_link_of(straddle, offset);
	return &straddle->links[straddle->count - 1];
}

/* How much a message counts for among those that wait: a page's as one, a chunk as what it has. */
static u32 virtax_going_weight(const struct virtax_going *going)
{
	return 1 + le32_to_cpu(going->said.size) / SZ_1K;
}

static void virtax_link_add(struct virtax_link *link, struct virtax_going *going)
{
#ifdef VIRTAX_TEST_HOOKS
	going->refused = false;
#endif
	atomic_add(virtax_going_weight(going), &link->queued);
	spin_lock(&link->lock);
	list_add_tail(&going->list, &link->going);
	spin_unlock(&link->lock);
}

static void virtax_link_queue(struct virtax_link *link, u64 page, u8 kind, u8 right, u8 content, u64 also,
			      struct page *bytes)
{
	struct virtax_going *going = kmem_cache_alloc(virtax_goings, GFP_KERNEL | __GFP_NOFAIL);

	going->said = (struct virtax_said){
		.page = cpu_to_le64(page),
		.also = cpu_to_le64(also),
		.kind = kind,
		.right = right,
		.content = content,
	};
	going->page = bytes;
	going->state = NULL;
	going->room = false;
	going->taken = 0;
	virtax_link_add(link, going);
}

/* Says that the settlement is whole, with its state of `size` bytes, which it takes over. */
static void virtax_link_queue_whole(struct virtax_link *link, u64 round, void *state, u32 size)
{
	struct virtax_going *going = kmem_cache_alloc(virtax_goings, GFP_KERNEL | __GFP_NOFAIL);

	*going = (struct virtax_going){
		.said = {
			.page = cpu_to_le64(round),
			.kind = VIRTAX_WHOLE,
			.size = cpu_to_le32(size),
		},
		.state = state,
	};
	virtax_link_add(link, going);
}

/* The next message to send, if any, and whether another comes after it. */
static struct virtax_going *virtax_link_next(struct virtax_link *link, bool *more)
{
	struct virtax_going *going;

	spin_lock(&link->lock);
	going = list_first_entry_or_null(&link->going, struct virtax_going, list);
	*more = going && !list_is_last(&going->list, &link->going);
	spin_unlock(&link->lock);
	return going;
}

static void virtax_going_free(struct virtax_going *going)
{
	if (going->page)
		put_page(going->page);
	if (going->room)
		virtax_room_put(going->state);
	else
		kvfree(going->state);
	kmem_cache_free(virtax_goings, going);
}

static void virtax_link_sent(struct virtax_link *link, struct virtax_going *going)
{
	spin_lock(&link->lock);
	list_del(&going->list);
	spin_unlock(&link->lock);
	atomic_sub(virtax_going_weight(going), &link->queued);
	virtax_going_free(going);
}

/* Makes the changes `told` in the page: nobody else reads or writes it. */
void virtax_straddle_change(struct page *page, const void *told)
{
	u64 *words = kmap_local_page(page);

	if (((const struct virtax_told_page *)told)->how == VIRTAX_TOLD_WORDS)
		memset(words, 0, PAGE_SIZE);
	virtax_told_make(told, words);
	kunmap_local(words);
}

/* Sends what is left of one message: 0 once all of it is taken. */
static int virtax_link_send_one(struct virtax_link *link, struct virtax_going *going, int flags)
{
	struct msghdr message = { .msg_flags = flags | MSG_NOSIGNAL };
	u32 size = going->page ? PAGE_SIZE : le32_to_cpu(going->said.size);
	u32 whole = sizeof(going->said) + size;
	struct kvec parts[2];
	void *bytes = NULL;
	int count = 0;
	int sent;

	parts[count++] = (struct kvec){ &going->said, sizeof(going->said) };
	if (size) {
		if (going->page)
			bytes = kmap_local_page(going->page);
		parts[count++] = (struct kvec){ bytes ?: going->state, size };
	}
	iov_iter_kvec(&message.msg_iter, ITER_SOURCE, parts, count, whole);
	iov_iter_advance(&message.msg_iter, going->taken);
#ifdef VIRTAX_TEST_HOOKS
	/* As a connection that is full: it takes nothing of some at first. */
	if (!going->refused && ++link->refusals % 7 == 0) {
		going->refused = true;
		sent = -EAGAIN;
	} else
#endif
	sent = sock_sendmsg(link->socket, &message);
	if (bytes)
		kunmap_local(bytes);
	if (sent < 0)
		return sent;
	if (!sent)
		return -EPIPE;
	going->taken += sent;
	return going->taken == whole ? 0 : -EAGAIN;
}

/* Sends all there is, by whoever has `sending`; -EAGAIN when the connection takes no more now. */
static int virtax_link_send_all(struct virtax_link *link, bool wait)
{
	struct virtax_going *going;
	bool more;
	int error;

	while ((going = virtax_link_next(link, &more))) {
		/* Pages that follow each other share the largest packets there are. */
		int flags = (wait ? 0 : MSG_DONTWAIT) | (more ? MSG_MORE : 0);

		if (READ_ONCE(link->straddle->broken)) {
			virtax_link_sent(link, going);
			continue;
		}
		do {
			error = virtax_link_send_one(link, going, flags);
		} while (error == -EAGAIN && wait && !READ_ONCE(link->straddle->broken));
		if (error == -EAGAIN)
			return error;
		if (error)
			virtax_straddle_break(link->straddle, "it takes nothing more", error);
		else
			virtax_link_sent(link, going);
	}
	return 0;
}

/*
 * Sends what is queued without waiting. Whoever finds another at it leaves it to
 * that one, which looks again once it has let go.
 */
static void virtax_link_pump(struct virtax_link *link)
{
	while (!list_empty_careful(&link->going)) {
		int error;

		if (!mutex_trylock(&link->sending))
			return;
		error = virtax_link_send_all(link, false);
		mutex_unlock(&link->sending);
		if (error) {
			queue_work(virtax_side_by_side, &link->rest);
			return;
		}
		/* Pairs with the lock of a trylock that failed after its message was queued. */
		smp_mb();
	}
}

static void virtax_link_rest(struct work_struct *work)
{
	struct virtax_link *link = container_of(work, struct virtax_link, rest);

	while (!list_empty_careful(&link->going)) {
		mutex_lock(&link->sending);
		virtax_link_send_all(link, true);
		mutex_unlock(&link->sending);
		smp_mb();
	}
}

/* Every link sends what it has, each by a thread of its own. */
static void virtax_straddle_send_all(struct virtax_straddle *straddle)
{
	u32 at;

	for (at = 0; at < straddle->count; at++)
		if (!list_empty_careful(&straddle->links[at].going))
			queue_work(virtax_side_by_side, &straddle->links[at].rest);
}

void virtax_straddle_send(void *of, u64 offset, u32 kind, u32 right, u32 content, u64 also, struct page *going)
{
	struct virtax_straddle *straddle = of;

	virtax_link_queue(kind == VIRTAX_ASK ? virtax_link_for_ask(straddle, offset) : virtax_link_of(straddle, offset),
			  offset, kind, right,
			  going || content != VIRTAX_BYTES ? content : VIRTAX_ZEROS, also, going);
	virtax_count(straddle, VIRTAX_COUNT_SENT, 1);
	if (going)
		virtax_count(straddle, VIRTAX_COUNT_SENT_PAGES, 1);
	if (kind == VIRTAX_ASK || kind == VIRTAX_TAKE || kind == VIRTAX_SWEEP)
		virtax_count(straddle, right == 1 ? VIRTAX_COUNT_FOR_READ : VIRTAX_COUNT_FOR_WRITE, 1);
}

/* The page is away's to write no more, and home may change it; or it is all zeros now. Under its bucket. */
void virtax_straddle_forget(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	struct page *kept = straddle->kept ? straddle->kept[offset] : NULL;

	if (!kept)
		return;
	straddle->kept[offset] = NULL;
	atomic64_dec(&straddle->keeps);
	put_page(kept);
}

/* Room to keep a page as it is told now, or NULL: then it is told whole each time. */
static struct page *virtax_straddle_keep(struct virtax_straddle *straddle, u64 offset, struct page *of)
{
	struct page *kept;

	if (!straddle->kept)
		return NULL;
	if (atomic64_inc_return(&straddle->keeps) > VIRTAX_KEPT_MOST)
		goto none;
	/* Beside the machine's own, in the memory of the same processors: the two are compared. */
	kept = alloc_pages_node(page_to_nid(of), GFP_HIGHUSER | __GFP_NOWARN, 0);
	if (!kept)
		goto none;
	straddle->kept[offset] = kept;
	return kept;
none:
	atomic64_dec(&straddle->keeps);
	return NULL;
}

/*
 * A program here is about to write a page for the first time since home gave it: home's own
 * copy is the same, and it can be told by what changes from now on. Under its bucket.
 */
void virtax_straddle_same(void *of, u64 offset, struct page *page)
{
	struct virtax_straddle *straddle = of;
	struct page *kept;

	/* Of a page of zeros home has nothing: what comes into it is told by itself. */
	if (!straddle->kept || straddle->kept[offset] || virtax_page_is_zero(page))
		return;
	kept = virtax_straddle_keep(straddle, offset, page);
	if (!kept)
		return;
	copy_highpage(kept, page);
	set_page_private(kept, 0);
	straddle->sums[offset] = 0;
}

/*
 * Whether the page, NULL for zeros, is as home was told it last, or gave it. Under its
 * bucket, and nothing here can write it any more.
 */
bool virtax_straddle_is_told(void *of, u64 offset, struct page *page)
{
	struct virtax_straddle *straddle = of;
	struct page *kept = straddle->kept ? straddle->kept[offset] : NULL;

	return kept && page && virtax_page_is_same(page, kept);
}

/* The page is compared with what is kept of it soon: that is most likely not in any cache. */
void virtax_straddle_soon(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	struct page *kept = straddle->kept ? READ_ONCE(straddle->kept[offset]) : NULL;
	u32 at;

	if (kept)
		for (at = 0; at < 4 * L1_CACHE_BYTES; at += L1_CACHE_BYTES)
			prefetch(page_address(kept) + at);
}

/* The settlement the page was told in last, 0 for none. Under its bucket. */
u64 virtax_straddle_told_in(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;

	return straddle->changed_in ? straddle->changed_in[offset] : 0;
}

/* Home gives a page away to be written: what its sum was is no longer said. */
void virtax_straddle_unsum(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;

	if (straddle->sums)
		straddle->sums[offset] = 0;
}

/*
 * Writes down what the page is now, NULL for zeros, at `record`: by what changed in it since
 * it was told last, when home has it as it was then. That was not in this very settlement,
 * which home does not have yet. Returns how many bytes that took, 0 when nothing changed
 * and home has it as it is. Under the page's bucket, and nothing writes the page.
 */
static u32 virtax_straddle_record(struct virtax_straddle *straddle, struct virtax_record *record, u64 offset,
				  struct page *page, u32 *changes)
{
	unsigned long round = straddle->round + 1;
	struct page *kept;
	const u64 *is;
	u64 *was, sum;
	u32 size = 0;

	if (!page || virtax_page_is_zero(page)) {
		straddle->changed_in[offset] = round;
		virtax_straddle_forget(straddle, offset);
		return virtax_record_zeros(record, offset);
	}
	kept = straddle->kept ? straddle->kept[offset] : NULL;
	is = kmap_local_page(page);
	if (!kept || page_private(kept) != round) {
		u32 how = kept ? VIRTAX_TOLD_CHANGES : VIRTAX_TOLD_WORDS;

		kept = kept ?: virtax_straddle_keep(straddle, offset, page);
		if (kept) {
			was = kmap_local_page(kept);
			if (how == VIRTAX_TOLD_WORDS)
				memset(was, 0, PAGE_SIZE);
			if (how == VIRTAX_TOLD_WORDS || !straddle->sums[offset])
				straddle->sums[offset] = virtax_page_sum(was);
			size = virtax_record_changes(record, offset, is, was, &straddle->sums[offset], how);
			kunmap_local(was);
			if (how == VIRTAX_TOLD_CHANGES && size == sizeof(*record)) {
				kunmap_local(is);
				return 0;
			}
			set_page_private(kept, round);
			*changes += size && how == VIRTAX_TOLD_CHANGES;
		}
	} else {
		/* Told twice in one settlement: whole, as home has nothing of the first yet. */
		was = kmap_local_page(kept);
		memcpy(was, is, PAGE_SIZE);
		kunmap_local(was);
		straddle->sums[offset] = virtax_page_sum(is);
	}
	straddle->changed_in[offset] = round;
	if (!size) {
		sum = kept ? straddle->sums[offset] : virtax_page_sum(is);
		size = virtax_record_bytes(record, offset, is, sum);
	}
	kunmap_local(is);
	return size;
}

/* Who tells many pages of a settlement: a chunk that is being filled for each link that has them. */
struct virtax_teller {
	struct virtax_straddle *straddle;
	struct virtax_going *open[VIRTAX_MOST_LINKS];
	/* Counted here, and all at once at the end: many tell at the same time. */
	u32 sent;
	u32 pages;
	u32 changes;
};

/* With room for many records, or for one. */
static struct virtax_going *virtax_chunk_going(bool many)
{
	struct virtax_going *going = kmem_cache_alloc(virtax_goings, GFP_KERNEL | __GFP_NOFAIL);

	*going = (struct virtax_going){
		.said.kind = VIRTAX_CHUNK,
		.state = many ? virtax_room_get() : kvmalloc(VIRTAX_RECORD_MOST, GFP_KERNEL | __GFP_NOFAIL),
		.room = many,
	};
	return going;
}

/* A chunk is full, or the last: it goes at once, while others are filled. One with nothing in it does not. */
static void virtax_chunk_goes(struct virtax_link *link, struct virtax_going *going)
{
	if (!going->said.size) {
		virtax_going_free(going);
		return;
	}
	virtax_link_add(link, going);
	queue_work(virtax_side_by_side, &link->rest);
}

static void virtax_teller_done(struct virtax_teller *teller)
{
	u32 at;

	virtax_count(teller->straddle, VIRTAX_COUNT_SENT, teller->sent);
	virtax_count(teller->straddle, VIRTAX_COUNT_SENT_PAGES, teller->pages);
	virtax_count(teller->straddle, VIRTAX_COUNT_SENT_CHANGES, teller->changes);

	for (at = 0; at < teller->straddle->telling; at++) {
		if (teller->open[at])
			virtax_chunk_goes(&teller->straddle->links[teller->straddle->tells + at], teller->open[at]);
		teller->open[at] = NULL;
	}
}

/*
 * Tells home what a page of the settlement under way is, NULL for zeros: in a chunk of the
 * teller's, or by itself when there is none. Under its bucket, and nothing writes it.
 */
void virtax_straddle_tell_page(void *of, u64 offset, struct page *page, void *by)
{
	struct virtax_straddle *straddle = of;
	struct virtax_teller alone = { .straddle = straddle };
	struct virtax_teller *teller = by ?: &alone;
	u32 at = (offset >> 6) % straddle->telling;
	struct virtax_link *link = &straddle->links[straddle->tells + at];
	struct virtax_going *going = teller->open[at];
	u32 has, more;

	if (going && le32_to_cpu(going->said.size) + VIRTAX_RECORD_MOST > VIRTAX_CHUNK_BYTES) {
		virtax_chunk_goes(link, going);
		going = NULL;
	}
	if (!going)
		going = virtax_chunk_going(by);
	has = le32_to_cpu(going->said.size);
	more = virtax_straddle_record(straddle, going->state + has, offset, page, &teller->changes);
	going->said.size = cpu_to_le32(has + more);
	teller->open[at] = going;
	teller->sent += more != 0;
	teller->pages += more && page;
	if (!by)
		virtax_teller_done(teller);
}

void virtax_straddle_pump(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;

	virtax_link_pump(virtax_link_of(straddle, offset));
	if (!straddle->home)
		virtax_link_pump(&straddle->links[straddle->count - 1]);
}

/* As virtax_straddle_pump, for whoever holds a lock: another thread sends it. */
void virtax_straddle_pump_soon(void *of, u64 offset)
{
	queue_work(virtax_side_by_side, &virtax_link_of(of, offset)->rest);
}

void virtax_straddle_drain(void *of)
{
	struct virtax_straddle *straddle = of;
	u32 at;

	for (at = 0; at < straddle->count; at++)
		while (atomic_read(&straddle->links[at].queued) > VIRTAX_QUEUED_MOST && !READ_ONCE(straddle->broken))
			usleep_range(50, 100);
}

/* What is left for later. */

static void virtax_late_add(struct virtax_straddle *straddle, struct list_head *to, u64 offset, u32 kind, u32 right,
			    u32 in_us)
{
	struct virtax_late *late = kmalloc(sizeof(*late), GFP_KERNEL | __GFP_NOFAIL);

	*late = (struct virtax_late){
		.page = offset,
		.kind = kind,
		.right = right,
		.due = ktime_add_us(ktime_get(), in_us),
	};
	spin_lock(&straddle->late_lock);
	list_add_tail(&late->list, to);
	spin_unlock(&straddle->late_lock);
}

static void virtax_late_tell(struct virtax_straddle *straddle)
{
	atomic_inc(&straddle->late_added);
	wake_up(&straddle->late_wait);
}

void virtax_straddle_later(void *of, u64 offset, u32 kind, u32 right, u32 in_us)
{
	struct virtax_straddle *straddle = of;

	virtax_late_add(straddle, &straddle->late, offset, kind, right, in_us);
	virtax_count(straddle, VIRTAX_COUNT_LATER, 1);
	virtax_late_tell(straddle);
}

void virtax_straddle_park(void *of, u64 offset, u32 right)
{
	struct virtax_straddle *straddle = of;

	virtax_late_add(straddle, &straddle->parked, offset, VIRTAX_ASK, right, 0);
}

void virtax_straddle_unpark(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	struct virtax_late *late, *next;
	bool found = false;

	spin_lock(&straddle->late_lock);
	list_for_each_entry_safe(late, next, &straddle->parked, list) {
		if (late->page != offset)
			continue;
		late->due = ktime_get();
		list_move_tail(&late->list, &straddle->late);
		found = true;
	}
	spin_unlock(&straddle->late_lock);
	if (found)
		virtax_late_tell(straddle);
}

/* One of the memory's other links is no more: whatever waited for a page of it looks again. */
void virtax_straddle_unpark_all(void *of)
{
	struct virtax_straddle *straddle = of;

	spin_lock(&straddle->late_lock);
	list_splice_tail_init(&straddle->parked, &straddle->late);
	spin_unlock(&straddle->late_lock);
	virtax_late_tell(straddle);
}

/* The late message due first, and when, or NULL. */
static struct virtax_late *virtax_late_first(struct virtax_straddle *straddle, ktime_t *due)
{
	struct virtax_late *late, *first = NULL;

	spin_lock(&straddle->late_lock);
	list_for_each_entry(late, &straddle->late, list)
		if (!first || ktime_before(late->due, first->due))
			first = late;
	if (first)
		*due = first->due;
	if (first && !ktime_after(first->due, ktime_get()))
		list_del(&first->list);
	else
		first = NULL;
	spin_unlock(&straddle->late_lock);
	return first;
}

static int virtax_late_thread(void *of)
{
	struct virtax_straddle *straddle = of;

	while (!kthread_should_stop()) {
		int added = atomic_read(&straddle->late_added);
		ktime_t due = KTIME_MAX;
		struct virtax_late *late = virtax_late_first(straddle, &due);
		ktime_t now;

		if (late) {
			int error = virtax_straddle_arrived(straddle->memory, straddle, late->page, late->kind,
							    late->right, 0, 0, NULL);

			if (error)
				virtax_straddle_break(straddle, "a page it asked for cannot be given", error);
			virtax_straddle_pump(straddle, late->page);
			kfree(late);
			continue;
		}
		now = ktime_get();
		if (due != KTIME_MAX && ktime_us_delta(due, now) < 60) {
			/* Too near to sleep for. */
			while (ktime_before(ktime_get(), due) && !kthread_should_stop())
				cpu_relax();
			cond_resched();
			continue;
		}
		wait_event_interruptible_hrtimeout(straddle->late_wait,
						   kthread_should_stop() || atomic_read(&straddle->late_added) != added,
						   due == KTIME_MAX ? ms_to_ktime(1000) : ktime_sub(due, now));
	}
	return 0;
}

/* Settling, away. */

/* A page was written for the first time since the last settlement. Under its bucket. */
void virtax_straddle_changed(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	u32 group = offset >> 6;

	if (test_bit(group, straddle->noted))
		return;
	spin_lock(&straddle->changed_lock);
	if (!__test_and_set_bit(group, straddle->noted))
		straddle->changed[straddle->noting][straddle->changes++] = group;
	spin_unlock(&straddle->changed_lock);
}

u32 virtax_straddle_times(void *of, u64 offset)
{
	return ((struct virtax_straddle *)of)->times[offset];
}

/* The next settlement's number is `round` and one: it is given once all of it is sent. */
void virtax_straddle_changed_again(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	u32 round = straddle->round + 1;
	bool in_a_row = straddle->changed_in[offset] == round - 1;

	straddle->times[offset] = in_a_row ? min(straddle->times[offset] + 1, U8_MAX) : 1;
	straddle->changed_in[offset] = round;
}

void virtax_straddle_unchanged(void *of, u64 offset)
{
	((struct virtax_straddle *)of)->times[offset]++;
}

struct page *virtax_straddle_sent(void *of, u64 offset)
{
	return xa_load(&((struct virtax_straddle *)of)->sent, offset);
}

/* Keeps what was sent of a page that stays open, or, with none, no more of it. */
void virtax_straddle_keep_sent(void *of, u64 offset, struct page *sent)
{
	struct virtax_straddle *straddle = of;
	struct page *before;

	straddle->times[offset] = 0;
	/* Without memory for it, the page is sent whole again: nothing kept says zeros. */
	before = xa_store(&straddle->sent, offset, sent, GFP_KERNEL | __GFP_NOFAIL);
	if (sent)
		get_page(sent);
	if (before && !xa_is_err(before))
		put_page(before);
}

void virtax_straddle_owes(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;
	struct virtax_owed *owed = kmalloc(sizeof(*owed), GFP_KERNEL | __GFP_NOFAIL);

	*owed = (struct virtax_owed){ .offset = offset };
	spin_lock(&straddle->late_lock);
	list_add_tail(&owed->list, &straddle->owed);
	spin_unlock(&straddle->late_lock);
	wake_up(&straddle->want_wait);
}

void virtax_straddle_want(void *of)
{
	struct virtax_straddle *straddle = of;

	WRITE_ONCE(straddle->wanted, true);
	wake_up(&straddle->want_wait);
}

static bool virtax_straddle_is_wanted(struct virtax_straddle *straddle)
{
	return READ_ONCE(straddle->wanted) || !list_empty_careful(&straddle->owed) || READ_ONCE(straddle->broken);
}

/*
 * The settlement under way, if any, is copied, sent and said to be whole, the
 * machine's processors running again. Under `settle_lock`.
 */
static int virtax_straddle_finish(struct virtax_straddle *straddle)
{
	u32 *groups = straddle->changed[straddle->noting ^ 1];
	struct virtax_teller teller = { .straddle = straddle };
	struct virtax_owed *owed, *next;
	LIST_HEAD(answered);
	int error = 0;
	u32 at;

	if (!straddle->cut)
		return 0;
	straddle->cut = false;
	for (at = 0; at < straddle->cut_groups && !error && !READ_ONCE(straddle->broken); at++) {
		u64 first = (u64)groups[at] << 6;

		error = virtax_straddle_copy_group(straddle->memory, straddle, first, &teller);
		cond_resched();
	}
	virtax_teller_done(&teller);
	if (error || READ_ONCE(straddle->broken)) {
		/* Half a settlement is none: home goes on from the one before. */
		kvfree(straddle->cut_state);
		straddle->cut_state = NULL;
		virtax_straddle_break(straddle, "it could not settle", error);
		return error ?: -EPIPE;
	}
	straddle->round++;
	for (at = 0; at < straddle->telling; at++)
		virtax_link_queue_whole(&straddle->links[straddle->tells + at], straddle->round,
					at ? NULL : straddle->cut_state, at ? 0 : straddle->cut_size);
	straddle->cut_state = NULL;
	WRITE_ONCE(straddle->settling, false);
	/* Pairs with the lock under which a page is owed: from here on none is for want of this. */
	smp_mb();
	spin_lock(&straddle->late_lock);
	list_splice_init(&straddle->owed, &answered);
	spin_unlock(&straddle->late_lock);
	list_for_each_entry_safe(owed, next, &answered, list) {
		if (!error)
			error = virtax_straddle_answer_owed(straddle->memory, straddle, owed->offset);
		kfree(owed);
	}
	if (error)
		virtax_straddle_break(straddle, "it could not answer", error);
	virtax_straddle_send_all(straddle);
	return error;
}

/* As the processors run again, without waiting for their vmm to come back for the next. */
static void virtax_straddle_copying(struct work_struct *work)
{
	struct virtax_straddle *straddle = container_of(work, struct virtax_straddle, copying);

	mutex_lock(&straddle->settle_lock);
	virtax_straddle_finish(straddle);
	mutex_unlock(&straddle->settle_lock);
}

/* Waits until a settlement is wanted, and the one before is mostly on its way. */
int virtax_straddle_wanted(void *of)
{
	struct virtax_straddle *straddle = of;
	ktime_t until;

	mutex_lock(&straddle->settle_lock);
	virtax_straddle_finish(straddle);
	mutex_unlock(&straddle->settle_lock);
	until = ktime_add_us(ktime_get(), READ_ONCE(straddle->spin_us));
	while (!virtax_straddle_is_wanted(straddle) && !need_resched() && !ktime_after(ktime_get(), until))
		cpu_relax();
	if (wait_event_interruptible(straddle->want_wait, virtax_straddle_is_wanted(straddle)))
		return -EINTR;
	virtax_straddle_drain(straddle);
	WRITE_ONCE(straddle->wanted, false);
	return READ_ONCE(straddle->broken) ? -EPIPE : 0;
}

/*
 * At most so many tell what was written side by side, one for so many pages; each takes a
 * few at a time.
 */
#define VIRTAX_COPIERS 16
#define VIRTAX_COPIES 192
#define VIRTAX_COPIES_AT_ONCE 128

/*
 * What was written, in pieces of VIRTAX_COPIES_AT_ONCE: for each node of the host those that
 * lie in its memory, by their first page, since most pages of a piece are one program's. Who
 * tells them runs there, and takes those of other nodes only once there are no more.
 */
struct virtax_copying {
	struct virtax_straddle *straddle;
	const u64 *pages;
	u64 count;
	u32 round;
	atomic_t error;
	u32 nodes;
	struct {
		atomic_t next;
		u32 first;
		u32 end;
	} of[VIRTAX_COPIERS];
	/* The pieces, those of one node after another. */
	u32 *pieces;
};

struct virtax_copier {
	struct work_struct work;
	struct virtax_copying *copying;
	u32 node;
};

static int virtax_straddle_copy_piece(struct virtax_copying *copying, u32 piece, struct virtax_teller *teller)
{
	struct virtax_straddle *straddle = copying->straddle;
	u64 at = (u64)piece * VIRTAX_COPIES_AT_ONCE;
	u64 last = min(at + VIRTAX_COPIES_AT_ONCE, copying->count);

	while (at < last) {
		u64 group = copying->pages[at] >> 6, which = 0;
		int error;

		/* Those of 64 that follow each other are told under one lock: the log comes in order. */
		for (; at < last && copying->pages[at] >> 6 == group; at++) {
			u64 offset = copying->pages[at];

			if (offset >= straddle->pages)
				return -EINVAL;
			/* Written by several processors, it is in the log of each. */
			if (xchg(&straddle->looked_in[offset], copying->round) != copying->round)
				which |= BIT_ULL(offset & 63);
		}
		if (!which)
			continue;
		error = virtax_straddle_tell_logged(straddle->memory, straddle, group << 6, which, teller);
		if (error)
			return error;
	}
	return 0;
}

static void virtax_straddle_copy_some(struct virtax_copying *copying, u32 node)
{
	struct virtax_teller teller = { .straddle = copying->straddle };
	u32 by, piece;
	int error = 0;

	for (by = 0; by < copying->nodes; by++) {
		u32 of = (node + by) % copying->nodes;

		while (!error && !atomic_read(&copying->error)) {
			piece = copying->of[of].first + atomic_fetch_inc(&copying->of[of].next);
			if (piece >= copying->of[of].end)
				break;
			error = virtax_straddle_copy_piece(copying, copying->pieces[piece], &teller);
		}
	}
	if (error)
		atomic_set(&copying->error, error);
	virtax_teller_done(&teller);
}

/* Where the first page of a piece lies, as far as is known without looking for it. */
static u32 virtax_straddle_piece_node(struct virtax_copying *copying, u32 piece)
{
	u64 offset = copying->pages[(u64)piece * VIRTAX_COPIES_AT_ONCE];
	struct page *kept;

	if (!copying->straddle->kept || offset >= copying->straddle->pages)
		return 0;
	kept = READ_ONCE(copying->straddle->kept[offset]);
	return kept ? page_to_nid(kept) % copying->nodes : 0;
}

static int virtax_straddle_share_out(struct virtax_copying *copying)
{
	u32 pieces = DIV_ROUND_UP(copying->count, VIRTAX_COPIES_AT_ONCE), at, node, next = 0;
	u8 *where;

	copying->nodes = clamp(nr_node_ids, 1U, (u32)VIRTAX_COPIERS);
	copying->pieces = kvmalloc_array(pieces, sizeof(u32) + sizeof(u8), GFP_KERNEL);
	if (!copying->pieces)
		return -ENOMEM;
	where = (u8 *)(copying->pieces + pieces);
	for (at = 0; at < pieces; at++)
		where[at] = copying->nodes > 1 ? virtax_straddle_piece_node(copying, at) : 0;
	for (node = 0; node < copying->nodes; node++) {
		copying->of[node].first = next;
		for (at = 0; at < pieces; at++)
			if (where[at] == node)
				copying->pieces[next++] = at;
		copying->of[node].end = next;
	}
	return 0;
}

static void virtax_straddle_copier(struct work_struct *work)
{
	struct virtax_copier *copier = container_of(work, struct virtax_copier, work);

	virtax_straddle_copy_some(copier->copying, copier->node);
}

/* Tells what was written, the machine's processors held still: by several at once, to be done with it soon. */
static int virtax_straddle_copy_log(struct virtax_straddle *straddle, const u64 *pages, u64 count)
{
	u32 copiers = min3((u32)min(count / VIRTAX_COPIES, U32_MAX), VIRTAX_COPIERS - 1, num_online_cpus() - 1);
	struct virtax_copying copying = {
		.straddle = straddle,
		.pages = pages,
		.count = count,
		.round = straddle->round + 1,
	};
	struct virtax_copier *others;
	int error;
	u32 at;

	if (!count)
		return 0;
	error = virtax_straddle_share_out(&copying);
	if (error)
		return error;
	/* Without room for them it is told by this one alone. */
	others = kmalloc_array(VIRTAX_COPIERS, sizeof(*others), GFP_KERNEL);
	copiers = others ? copiers : 0;
	for (at = 0; at < copiers; at++) {
		others[at].copying = &copying;
		others[at].node = at % copying.nodes;
		INIT_WORK(&others[at].work, virtax_straddle_copier);
		queue_work_node(others[at].node, virtax_side_by_side, &others[at].work);
	}
	virtax_straddle_copy_some(&copying, numa_node_id() % copying.nodes);
	/* One that has not begun by now has nothing left to do, and is not waited for. */
	for (at = 0; at < copiers; at++)
		cancel_work_sync(&others[at].work);
	kfree(others);
	kvfree(copying.pieces);
	return atomic_read(&copying.error);
}

/* The pages home waits for that stay open to writes are closed: they are to go. */
static int virtax_straddle_close_all_owed(struct virtax_straddle *straddle)
{
	struct virtax_owed *owed;
	LIST_HEAD(asked);
	int error = 0;

	spin_lock(&straddle->late_lock);
	list_splice_init(&straddle->owed, &asked);
	spin_unlock(&straddle->late_lock);
	list_for_each_entry(owed, &asked, list)
		if (!error)
			error = virtax_straddle_close_owed(straddle->memory, straddle, owed->offset);
	spin_lock(&straddle->late_lock);
	list_splice(&asked, &straddle->owed);
	spin_unlock(&straddle->late_lock);
	return error;
}

/*
 * Every page that changed is told from the rest, the machine's processors held still:
 * the `written` ones at `pages`, where they are logged. Under `settle_lock`.
 */
static int virtax_straddle_cut(void *memory, struct virtax_straddle *straddle, void *state, u32 size,
			       const u64 *pages, u64 written)
{
	u32 count, at;
	u32 *groups;
	int error = 0;

	WRITE_ONCE(straddle->settling, true);
	spin_lock(&straddle->changed_lock);
	groups = straddle->changed[straddle->noting];
	count = straddle->changes;
	straddle->noting ^= 1;
	straddle->changes = 0;
	for (at = 0; at < count; at++)
		__clear_bit(groups[at], straddle->noted);
	spin_unlock(&straddle->changed_lock);
	for (at = 0; at < count && !error; at++)
		error = straddle->logged ? virtax_straddle_open_group(memory, straddle, (u64)groups[at] << 6) :
					   virtax_straddle_cut_group(memory, straddle, (u64)groups[at] << 6);
	if (straddle->logged && !error)
		error = virtax_straddle_close_all_owed(straddle);
	if (straddle->logged && !error)
		error = virtax_straddle_copy_log(straddle, pages, written);
	if (error) {
		kvfree(state);
		return error;
	}
	straddle->cut_groups = count;
	straddle->cut_state = state;
	straddle->cut_size = size;
	straddle->cut = true;
	virtax_straddle_send_all(straddle);
	return 0;
}

int virtax_straddle_settle(void *memory, void *of, struct virtax_settle *settle)
{
	struct virtax_straddle *straddle = of;
	u64 *pages = NULL;
	void *state;
	int error;

	if (straddle->home || !straddle->settles || !settle->size || (settle->count && !straddle->logged))
		return -EINVAL;
	/* No answer to be taken for a memory that lies here alone again: what was logged is not kept by anyone else. */
	if (settle->size > VIRTAX_MOST_STATE || settle->count > VIRTAX_MOST_LOGGED)
		return -E2BIG;
	state = vmemdup_user(u64_to_user_ptr(settle->state), settle->size);
	if (IS_ERR(state))
		return PTR_ERR(state);
	if (settle->count) {
		pages = vmemdup_array_user(u64_to_user_ptr(settle->pages), settle->count, sizeof(*pages));
		if (IS_ERR(pages)) {
			kvfree(state);
			return PTR_ERR(pages);
		}
	}
	mutex_lock(&straddle->settle_lock);
	error = virtax_straddle_finish(straddle);
	if (error || READ_ONCE(straddle->broken)) {
		mutex_unlock(&straddle->settle_lock);
		kvfree(state);
		kvfree(pages);
		return -EPIPE;
	}
	error = virtax_straddle_cut(memory, straddle, state, settle->size, pages, settle->count);
	settle->round = straddle->round + 1;
	mutex_unlock(&straddle->settle_lock);
	kvfree(pages);
	/* Half a settlement is none: home goes on from the one before. */
	if (error)
		virtax_straddle_break(straddle, "it could not settle", error);
	else
		queue_work(virtax_rest, &straddle->copying);
	virtax_count(straddle, VIRTAX_COUNT_SETTLED, 1);
	return error;
}

/* Settling, at home. */

static void virtax_chunks_free(struct list_head *list)
{
	struct virtax_chunk *chunk, *next;

	list_for_each_entry_safe(chunk, next, list, list)
		virtax_room_put(chunk);
	INIT_LIST_HEAD(list);
}

/*
 * Whether home can have this page of a settlement: it is away's to write, and home's own copy, as
 * it settled last, comes out with the sum it was told with. Of one page in 64 that is
 * reckoned from all its bytes, others each time.
 */
static int virtax_told_check(struct virtax_link *link, const struct virtax_told_page *told)
{
	struct virtax_straddle *straddle = link->straddle;
	u32 at = link - straddle->links - straddle->tells;
	struct page *before;
	u64 *words, sum;
	int error;

	if (told->offset >= straddle->pages || (told->offset >> 6) % straddle->telling != at)
		return -EINVAL;
	if (told->how == VIRTAX_TOLD_ZEROS)
		return virtax_straddle_is_aways(straddle->memory, straddle, told->offset) ? 0 : -EINVAL;
	if (told->how != VIRTAX_TOLD_CHANGES) {
		if (!virtax_straddle_is_aways(straddle->memory, straddle, told->offset))
			return -EINVAL;
		sum = told->how == VIRTAX_TOLD_BYTES ? virtax_page_sum(told->words) :
						       virtax_told_sum(told, NULL, straddle->zeros);
		return sum == told->sum ? 0 : -EIO;
	}
	error = virtax_straddle_settled_before(straddle->memory, straddle, told->offset, &before);
	if (error)
		return error;
	words = kmap_local_page(before);
	sum = straddle->sums[told->offset];
	if (!sum || !((told->offset ^ straddle->round) & 63))
		sum = virtax_page_sum(words);
	sum = virtax_told_sum(told, words, sum);
	kunmap_local(words);
	put_page(before);
	return sum == told->sum ? 0 : -EIO;
}

static int virtax_told_take(struct virtax_link *link, const struct virtax_told_page *told)
{
	struct virtax_straddle *straddle = link->straddle;

	straddle->sums[told->offset] = told->sum;
	switch (told->how) {
	case VIRTAX_TOLD_CHANGES:
		return virtax_straddle_take_changes(straddle->memory, straddle, told->offset, told);
	case VIRTAX_TOLD_WORDS:
		return virtax_straddle_take_words(straddle->memory, straddle, told->offset, told);
	case VIRTAX_TOLD_BYTES:
		return virtax_straddle_take_bytes(straddle->memory, straddle, told->offset, told->words);
	default:
		return virtax_straddle_take_settled(straddle->memory, straddle, told->offset, NULL);
	}
}

static void virtax_chunk_done(struct virtax_link *link)
{
	if (atomic_dec_and_test(&link->working))
		wake_up_all(&link->rested);
}

static void virtax_chunk_check(struct work_struct *work)
{
	struct virtax_chunk *chunk = container_of(work, struct virtax_chunk, work);
	struct virtax_link *link = chunk->link;
	struct virtax_told_page told;
	u32 at = 0, size;
	int error = 0;

	while (at < chunk->size && !error) {
		size = virtax_record_read(chunk->bytes + at, chunk->size - at, &told);
		error = size ? virtax_told_check(link, &told) : -EINVAL;
		at += size;
	}
	if (error)
		WRITE_ONCE(link->wrong, error);
	virtax_chunk_done(link);
}

static void virtax_chunk_take(struct work_struct *work)
{
	struct virtax_chunk *chunk = container_of(work, struct virtax_chunk, work);
	struct virtax_link *link = chunk->link;
	struct virtax_told_page told;
	u32 at = 0;

	while (at < chunk->size) {
		at += virtax_record_read(chunk->bytes + at, chunk->size - at, &told);
		/* Half of it is worse than waiting for memory: that is all there is to fail now. */
		while (virtax_told_take(link, &told))
			msleep(1);
		virtax_count(link->straddle, VIRTAX_COUNT_SETTLED_PAGES, 1);
	}
	virtax_chunk_done(link);
}

static void virtax_chunk_work(struct virtax_link *link, struct virtax_chunk *chunk, work_func_t does)
{
	atomic_inc(&link->working);
	INIT_WORK(&chunk->work, does);
	queue_work(virtax_taking, &chunk->work);
}

static void virtax_early_free(struct virtax_early *early)
{
	if (early->page)
		put_page(early->page);
	kfree(early);
}

/* Looks for what other links do for a moment before it is slept for: they are at it. */
#define virtax_look_for(straddle, condition)                                                    \
	do {                                                                                    \
		ktime_t until = ktime_add_us(ktime_get(), READ_ONCE((straddle)->spin_us));      \
                                                                                                \
		while (!(condition) && !need_resched() && ktime_before(ktime_get(), until))     \
			cpu_relax();                                                            \
	} while (0)

/*
 * A link has said all of settlement `round`: returns once every one that tells it has, which makes it
 * whole, or false when the other host is gone before. All of them are told the same: one
 * that gives up takes its word back, and none after it finds them all.
 */
static bool virtax_link_agrees(struct virtax_link *link, u64 round)
{
	struct virtax_straddle *straddle = link->straddle;
	bool whole;

	spin_lock(&straddle->late_lock);
	if (++straddle->words == straddle->telling) {
		atomic_set(&straddle->takers, straddle->telling);
		WRITE_ONCE(straddle->whole, round);
	}
	spin_unlock(&straddle->late_lock);
	wake_up_all(&straddle->whole_wait);
	virtax_look_for(straddle, READ_ONCE(straddle->whole) >= round);
	wait_event_interruptible(straddle->whole_wait, READ_ONCE(straddle->whole) >= round ||
						       READ_ONCE(straddle->broken) || kthread_should_stop());
	spin_lock(&straddle->late_lock);
	whole = straddle->whole >= round;
	straddle->words--;
	spin_unlock(&straddle->late_lock);
	return whole;
}

static int virtax_link_answer(struct virtax_straddle *straddle, const struct virtax_said *said, struct page *page)
{
	u64 offset = le64_to_cpu(said->page);
	u64 also = said->kind == VIRTAX_LEFT || said->kind == VIRTAX_BACK ? 0 : le64_to_cpu(said->also);
	int error = virtax_straddle_arrived(straddle->memory, straddle, offset, said->kind, said->right,
					    said->content == VIRTAX_ZEROS ? VIRTAX_BYTES : said->content, also, page);

	/* The answer goes by the page's own link. */
	virtax_straddle_pump(straddle, offset);
	return error;
}

/* Keeps an answer about a page of a settlement that is not home's own yet: false when it is, or there was none. */
static bool virtax_straddle_is_early(struct virtax_straddle *straddle, const struct virtax_said *said, struct page *page)
{
	struct virtax_early *early;
	bool kept;

	if (!straddle->home || !straddle->settles || (said->kind != VIRTAX_LEFT && said->kind != VIRTAX_BACK) ||
	    le64_to_cpu(said->also) <= smp_load_acquire(&straddle->round))
		return false;
	early = kmalloc(sizeof(*early), GFP_KERNEL | __GFP_NOFAIL);
	*early = (struct virtax_early){ .said = *said, .page = page };
	spin_lock(&straddle->late_lock);
	kept = le64_to_cpu(said->also) > straddle->round;
	if (kept)
		list_add_tail(&early->list, &straddle->early);
	spin_unlock(&straddle->late_lock);
	if (kept && page)
		get_page(page);
	if (!kept)
		kfree(early);
	return kept;
}

/* A settlement is home's own: so are the answers that waited for it. */
static int virtax_straddle_early(struct virtax_straddle *straddle)
{
	struct virtax_early *early, *next;
	LIST_HEAD(now);
	int error = 0;

	spin_lock(&straddle->late_lock);
	list_for_each_entry_safe(early, next, &straddle->early, list)
		if (le64_to_cpu(early->said.also) <= straddle->round)
			list_move_tail(&early->list, &now);
	spin_unlock(&straddle->late_lock);
	list_for_each_entry_safe(early, next, &now, list) {
		if (!error)
			error = virtax_link_answer(straddle, &early->said, early->page);
		virtax_early_free(early);
	}
	return error;
}

/*
 * A link has said all of a settlement. Home takes it once every link has, each putting in
 * place what came by it: all of it, or nothing when a page is not away's to settle, and
 * home is then where the one before left it. The link says no more until all is in place:
 * what comes after is what home may only see once the settlement is its own.
 */
static int virtax_link_whole(struct virtax_link *link, const struct virtax_said *said, struct virtax_state **kept)
{
	struct virtax_straddle *straddle = link->straddle;
	u64 round = le64_to_cpu(said->page);
	struct virtax_chunk *chunk;
	int error = 0;

	if (!straddle->home || !straddle->settles || round != straddle->round + 1)
		return -EINVAL;
	virtax_look_for(straddle, !atomic_read(&link->working));
	wait_event(link->rested, !atomic_read(&link->working));
	if (READ_ONCE(link->wrong))
		return link->wrong;
	if (*kept) {
		(*kept)->round = round;
		spin_lock(&straddle->late_lock);
		list_add_tail(&(*kept)->list, &straddle->told);
		spin_unlock(&straddle->late_lock);
		*kept = NULL;
	}
	if (!virtax_link_agrees(link, round))
		return -EPIPE;
	list_for_each_entry(chunk, &link->apart, list)
		virtax_chunk_work(link, chunk, virtax_chunk_take);
	virtax_look_for(straddle, !atomic_read(&link->working));
	wait_event(link->rested, !atomic_read(&link->working));
	virtax_chunks_free(&link->apart);
	if (atomic_dec_and_test(&straddle->takers)) {
		virtax_count(straddle, VIRTAX_COUNT_SETTLED, 1);
		smp_store_release(&straddle->round, round);
		wake_up_all(&straddle->whole_wait);
		error = virtax_straddle_early(straddle);
	} else {
		virtax_look_for(straddle, smp_load_acquire(&straddle->round) >= round);
		/* None of them waits for the other host any more: they all get there. */
		wait_event(straddle->whole_wait, smp_load_acquire(&straddle->round) >= round);
	}
	return error;
}

/* The next settlement's state that is whole, and not one before it is. */
static struct virtax_state *virtax_straddle_next_told(struct virtax_straddle *straddle)
{
	struct virtax_state *state;

	spin_lock(&straddle->late_lock);
	state = list_first_entry_or_null(&straddle->told, struct virtax_state, list);
	if (state && state->round > smp_load_acquire(&straddle->round))
		state = NULL;
	spin_unlock(&straddle->late_lock);
	return state;
}

int virtax_straddle_told(void *of, struct virtax_told *told)
{
	struct virtax_straddle *straddle = of;
	struct virtax_state *state;
	u64 room = told->size;
	int error;

	if (!straddle->home || !straddle->settles)
		return -EINVAL;
	error = wait_event_interruptible(straddle->whole_wait,
					 virtax_straddle_next_told(straddle) ||
					 atomic_read(&straddle->ended) == straddle->count);
	if (error)
		return -EINTR;
	state = virtax_straddle_next_told(straddle);
	told->round = 0;
	told->size = 0;
	if (!state)
		return 0;
	told->round = state->round;
	told->size = state->size;
	if (room < state->size)
		return -ENOSPC;
	if (copy_to_user(u64_to_user_ptr(told->state), state->bytes, state->size))
		return -EFAULT;
	spin_lock(&straddle->late_lock);
	list_del(&state->list);
	spin_unlock(&straddle->late_lock);
	kvfree(state);
	return 0;
}

/* Receiving. */

static int virtax_link_read(struct virtax_link *link, void *into, size_t bytes)
{
	struct msghdr message = { .msg_flags = MSG_WAITALL | MSG_NOSIGNAL };
	struct kvec part = { .iov_base = into, .iov_len = bytes };
	int read = kernel_recvmsg(link->socket, &message, &part, 1, bytes, MSG_WAITALL);

	if (read < 0)
		return read;
	return read == bytes ? 0 : -EPIPE;
}

/* Looks for what comes next for a moment before it is slept for. */
static void virtax_link_expect(struct virtax_link *link)
{
	struct sock *socket = link->socket->sk;
	ktime_t until = ktime_add_us(ktime_get(), READ_ONCE(link->straddle->spin_us));

	while (skb_queue_empty_lockless(&socket->sk_receive_queue) && !kthread_should_stop()) {
		if (need_resched() || ktime_after(ktime_get(), until))
			return;
		cpu_relax();
	}
}

static int virtax_link_read_whole(struct virtax_link *link, const struct virtax_said *said)
{
	struct virtax_state *state = NULL;
	u32 size = le32_to_cpu(said->size);
	int error = 0;

	if (size > VIRTAX_MOST_STATE)
		return -EINVAL;
	if (size) {
		state = kvmalloc(struct_size(state, bytes, size), GFP_KERNEL);
		if (!state)
			return -ENOMEM;
		state->size = size;
		error = virtax_link_read(link, state->bytes, size);
	}
	if (!error)
		error = virtax_link_whole(link, said, &state);
	kvfree(state);
	return error;
}

/* Pages of a settlement: kept apart, and looked at meanwhile. */
static int virtax_link_read_chunk(struct virtax_link *link, const struct virtax_said *said)
{
	struct virtax_straddle *straddle = link->straddle;
	u32 size = le32_to_cpu(said->size);
	struct virtax_chunk *chunk;
	int error;

	if (!straddle->home || !straddle->settles || !size || size > VIRTAX_CHUNK_BYTES || size % sizeof(u64) ||
	    link < &straddle->links[straddle->tells] || link >= &straddle->links[straddle->tells + straddle->telling])
		return -EINVAL;
	chunk = virtax_room_get();
	chunk->link = link;
	chunk->size = size;
	error = virtax_link_read(link, chunk->bytes, size);
	if (error) {
		virtax_room_put(chunk);
		return error;
	}
	list_add_tail(&chunk->list, &link->apart);
	virtax_chunk_work(link, chunk, virtax_chunk_check);
	return READ_ONCE(link->wrong);
}

static int virtax_link_one(struct virtax_link *link)
{
	struct virtax_straddle *straddle = link->straddle;
	struct virtax_said said;
	struct page *page = NULL;
	u64 offset;
	int error;

	virtax_link_expect(link);
	error = virtax_link_read(link, &said, sizeof(said));
	if (error)
		return error;
	if (said.kind == VIRTAX_FLUSHED) {
		complete(&link->flushed);
		return 0;
	}
	if (said.kind == VIRTAX_FLUSH) {
		if (straddle->home)
			return -EINVAL;
		/* What was given before home asked has all come once every link says so. */
		if (atomic_inc_return(&straddle->flushes) == straddle->count)
			queue_work(virtax_rest, &straddle->flush);
		return 0;
	}
	if (said.kind == VIRTAX_WHOLE)
		return virtax_link_read_whole(link, &said);
	if (said.kind == VIRTAX_CHUNK)
		return virtax_link_read_chunk(link, &said);
	offset = le64_to_cpu(said.page);
	if (offset >= straddle->pages || said.content > VIRTAX_ZEROS)
		return -EINVAL;
	if (said.content == VIRTAX_BYTES || said.content == VIRTAX_MARKS) {
		void *bytes;

		page = alloc_page(GFP_HIGHUSER | __GFP_NOFAIL);
		bytes = kmap_local_page(page);
		error = virtax_link_read(link, bytes, PAGE_SIZE);
		kunmap_local(bytes);
		virtax_count(straddle, VIRTAX_COUNT_CAME_PAGES, 1);
	}
	if (!error && !virtax_straddle_is_early(straddle, &said, page))
		error = virtax_link_answer(straddle, &said, page);
	if (page)
		put_page(page);
	return error;
}

static int virtax_link_thread(void *of)
{
	struct virtax_link *link = of;
	int error = 0;

	while (!kthread_should_stop() && !error)
		error = virtax_link_one(link);
	virtax_straddle_break(link->straddle, "it says nothing more, or nothing that is meant", error);
	atomic_inc(&link->straddle->ended);
	wake_up_all(&link->straddle->whole_wait);
	/* Stopped by who ends the straddle, never before. */
	while (!kthread_should_stop())
		schedule_timeout_interruptible(HZ);
	return 0;
}

/* Away, everything is given back at home's asking, once no fault asks any more. */
static void virtax_straddle_flush_work(struct work_struct *work)
{
	struct virtax_straddle *straddle = container_of(work, struct virtax_straddle, flush);
	u32 at;

	while (virtax_straddle_give_back(straddle->memory, straddle) && !READ_ONCE(straddle->broken))
		usleep_range(100, 200);
	/* Home lets go once it hears so: that is no loss. */
	WRITE_ONCE(straddle->ending, true);
	for (at = 0; at < straddle->count; at++) {
		virtax_link_queue(&straddle->links[at], 0, VIRTAX_FLUSHED, 0, 0, 0, NULL);
		virtax_link_pump(&straddle->links[at]);
	}
}

/* Beginning and ending. */

/* Lets the other host go. From then on nothing more arrives, and nothing is half taken. */
static void virtax_straddle_quit(struct virtax_straddle *straddle)
{
	u32 at;

	WRITE_ONCE(straddle->ending, true);
	virtax_straddle_break(straddle, "it was let go", 0);
	for (at = 0; at < straddle->count; at++) {
		if (straddle->links[at].reader)
			kthread_stop(straddle->links[at].reader);
		straddle->links[at].reader = NULL;
	}
	if (straddle->later)
		kthread_stop(straddle->later);
	straddle->later = NULL;
}

static void virtax_straddle_stop(struct virtax_straddle *straddle)
{
	struct virtax_early *early, *earlier;
	struct virtax_state *state, *after;
	struct virtax_owed *owed, *owes;
	struct virtax_late *late, *next;
	u32 at;

	virtax_straddle_quit(straddle);
	cancel_work_sync(&straddle->flush);
	cancel_work_sync(&straddle->copying);
	for (at = 0; at < straddle->count; at++) {
		struct virtax_link *link = &straddle->links[at];
		struct virtax_going *going;
		bool more;

		cancel_work_sync(&link->rest);
		while ((going = virtax_link_next(link, &more)))
			virtax_link_sent(link, going);
		wait_event(link->rested, !atomic_read(&link->working));
		virtax_chunks_free(&link->apart);
		sockfd_put(link->socket);
	}
	list_splice_init(&straddle->parked, &straddle->late);
	list_for_each_entry_safe(late, next, &straddle->late, list)
		kfree(late);
	list_for_each_entry_safe(owed, owes, &straddle->owed, list)
		kfree(owed);
	INIT_LIST_HEAD(&straddle->owed);
	list_for_each_entry_safe(early, earlier, &straddle->early, list)
		virtax_early_free(early);
	INIT_LIST_HEAD(&straddle->early);
	list_for_each_entry_safe(state, after, &straddle->told, list)
		kvfree(state);
	INIT_LIST_HEAD(&straddle->told);
	virtax_straddle_put(straddle);
}

static struct virtax_straddle *virtax_straddle_new(void *memory, const struct virtax_across *across)
{
	struct virtax_straddle *straddle = kvzalloc(sizeof(*straddle), GFP_KERNEL);
	bool noted = true;
	u32 at;

	if (!straddle)
		return NULL;
	kref_init(&straddle->refs);
	straddle->memory = memory;
	straddle->home = across->home;
	straddle->hold_us = across->hold_us;
	straddle->spin_us = across->spin_us;
	straddle->ahead = across->ahead;
	straddle->settles = across->settles;
	straddle->logged = across->settles == VIRTAX_SETTLES_LOGGED;
	straddle->pages = virtax_memory_pages(memory);
	straddle->states = kvcalloc(straddle->pages, sizeof(*straddle->states), GFP_KERNEL);
	straddle->seen = kvcalloc(straddle->pages, sizeof(*straddle->seen), GFP_KERNEL);
	straddle->groups = kvcalloc(DIV_ROUND_UP(straddle->pages, 64), sizeof(*straddle->groups), GFP_KERNEL);
	for (at = 0; at < ARRAY_SIZE(straddle->waits); at++)
		init_waitqueue_head(&straddle->waits[at]);
	spin_lock_init(&straddle->late_lock);
	INIT_LIST_HEAD(&straddle->late);
	INIT_LIST_HEAD(&straddle->parked);
	init_waitqueue_head(&straddle->late_wait);
	INIT_WORK(&straddle->flush, virtax_straddle_flush_work);
	INIT_WORK(&straddle->copying, virtax_straddle_copying);
	spin_lock_init(&straddle->changed_lock);
	INIT_LIST_HEAD(&straddle->owed);
	INIT_LIST_HEAD(&straddle->told);
	INIT_LIST_HEAD(&straddle->early);
	init_waitqueue_head(&straddle->want_wait);
	init_waitqueue_head(&straddle->whole_wait);
	mutex_init(&straddle->settle_lock);
	xa_init(&straddle->sent);
	if (straddle->settles && !straddle->home) {
		u64 groups = DIV_ROUND_UP(straddle->pages, 64);

		straddle->noted = kvcalloc(BITS_TO_LONGS(groups), sizeof(long), GFP_KERNEL);
		straddle->changed[0] = kvcalloc(groups, sizeof(u32), GFP_KERNEL);
		straddle->changed[1] = kvcalloc(groups, sizeof(u32), GFP_KERNEL);
		straddle->changed_in = kvcalloc(straddle->pages, sizeof(u32), GFP_KERNEL);
		straddle->times = kvzalloc(straddle->pages, GFP_KERNEL);
		/* Without it, pages are always told whole. */
		if (straddle->logged) {
			straddle->kept = kvcalloc(straddle->pages, sizeof(*straddle->kept), GFP_KERNEL);
			straddle->looked_in = kvcalloc(straddle->pages, sizeof(u32), GFP_KERNEL);
		}
		noted = (!straddle->logged || straddle->looked_in) && straddle->noted && straddle->changed[0] && straddle->changed[1] && straddle->changed_in &&
			straddle->times;
	}
	if (straddle->settles) {
		straddle->sums = kvcalloc(straddle->pages, sizeof(*straddle->sums), GFP_KERNEL);
		noted = noted && straddle->sums;
		straddle->zeros = virtax_page_sum(page_address(ZERO_PAGE(0)));
	}
	if (!straddle->states || !straddle->seen || !straddle->groups || !noted) {
		virtax_straddle_put(straddle);
		return NULL;
	}
	return straddle;
}

static int virtax_link_open(struct virtax_straddle *straddle, int fd)
{
	struct virtax_link *link = &straddle->links[straddle->count];
	struct socket *socket;
	int error;

	socket = sockfd_lookup(fd, &error);
	if (!socket)
		return error;
	if (!sk_is_tcp(socket->sk) || socket->sk->sk_state != TCP_ESTABLISHED) {
		sockfd_put(socket);
		return -ENOTCONN;
	}
	tcp_sock_set_nodelay(socket->sk);
	link->straddle = straddle;
	link->socket = socket;
	spin_lock_init(&link->lock);
	INIT_LIST_HEAD(&link->going);
	INIT_LIST_HEAD(&link->apart);
	init_waitqueue_head(&link->rested);
	mutex_init(&link->sending);
	INIT_WORK(&link->rest, virtax_link_rest);
	init_completion(&link->flushed);
	straddle->count++;
	return 0;
}

static int virtax_straddle_start(struct virtax_straddle *straddle)
{
	struct task_struct *thread;
	u32 at;

	thread = kthread_run(virtax_late_thread, straddle, "virtax-later");
	if (IS_ERR(thread))
		return PTR_ERR(thread);
	straddle->later = thread;
	for (at = 0; at < straddle->count; at++) {
		thread = kthread_run(virtax_link_thread, &straddle->links[at], "virtax-link/%u", at);
		if (IS_ERR(thread))
			return PTR_ERR(thread);
		straddle->links[at].reader = thread;
	}
	return 0;
}

/* Has the memory lie on this host and the one its sockets lead to. */
int virtax_straddle_across(void *memory, const struct virtax_across *across, void **made)
{
	struct virtax_straddle *straddle;
	int error = 0;
	u32 at;

	if (across->count == 0 || across->count > VIRTAX_MOST_LINKS || across->home > 1 ||
	    across->settles > VIRTAX_SETTLES_LOGGED || (across->home && across->settles == VIRTAX_SETTLES_LOGGED))
		return -EINVAL;
	straddle = virtax_straddle_new(memory, across);
	if (!straddle)
		return -ENOMEM;
	for (at = 0; at < across->count && !error; at++)
		error = virtax_link_open(straddle, across->sockets[at]);
	/* The last is for what away asks. Of the others half are for settlements, if there is one for each. */
	straddle->paged = max(straddle->count, 2U) - 1;
	straddle->telling = straddle->settles ? straddle->paged / 2 : 0;
	straddle->paged -= straddle->telling;
	straddle->tells = straddle->telling ? straddle->paged : 0;
	straddle->telling = straddle->telling ?: straddle->paged;
	if (!error)
		error = virtax_straddle_begin(memory, straddle);
	if (error) {
		virtax_straddle_stop(straddle);
		return error;
	}
	error = virtax_straddle_start(straddle);
	if (error) {
		virtax_straddle_end(memory, straddle);
		virtax_straddle_stop(straddle);
		return error;
	}
	*made = straddle;
	return 0;
}

/*
 * Brings every page home and lets the other host go; away, just lets go. Says
 * how many pages went with the other host: they are home's to use again, as
 * they were when it gave them.
 */
int virtax_straddle_gather(void *memory, void *of, u64 *missing)
{
	struct virtax_straddle *straddle = of;
	u32 at;

	*missing = 0;
	if (straddle->home && straddle->settles) {
		/*
		 * Home has all it needs already: it goes on from the last settlement
		 * that is whole, whether away let the machine go or was lost.
		 */
		virtax_straddle_quit(straddle);
		virtax_straddle_close(memory, straddle);
		virtax_straddle_wake_all(straddle);
	} else if (straddle->home) {
		WRITE_ONCE(straddle->flushing, true);
		virtax_memory_settle(memory);
		for (at = 0; at < straddle->count; at++) {
			virtax_link_queue(&straddle->links[at], 0, VIRTAX_FLUSH, 0, 0, 0, NULL);
			virtax_link_pump(&straddle->links[at]);
		}
		for (at = 0; at < straddle->count; at++)
			if (wait_for_completion_killable(&straddle->links[at].flushed))
				return -EINTR;
		*missing = virtax_straddle_close(memory, straddle);
	}
	virtax_straddle_end(memory, straddle);
	virtax_straddle_stop(straddle);
	return 0;
}

/* The file that had the memory lie on two hosts is closed: its vmm is gone. */
void virtax_straddle_abandon(void *memory, void *of)
{
	virtax_straddle_end(memory, of);
	virtax_straddle_stop(of);
}

void virtax_straddle_tell(void *of, struct virtax_crossings *crossings)
{
	struct virtax_straddle *straddle = of;
	u32 at;

	crossings->broken = READ_ONCE(straddle->broken);
	for (at = 0; at < VIRTAX_COUNTS; at++)
		crossings->counts[at] = atomic64_read(&straddle->counts[at]);
}

int virtax_straddles_init(void)
{
	virtax_goings = KMEM_CACHE(virtax_going, 0);
	if (!virtax_goings)
		return -ENOMEM;
	virtax_rest = alloc_workqueue("virtax-rest", WQ_UNBOUND | WQ_HIGHPRI | WQ_MEM_RECLAIM, 0);
	virtax_side_by_side = alloc_workqueue("virtax-side-by-side", WQ_UNBOUND | WQ_HIGHPRI | WQ_MEM_RECLAIM, 0);
	/* No more at once than leave the machine's own processors most of the host. */
	virtax_taking = alloc_workqueue("virtax-taking", WQ_UNBOUND | WQ_HIGHPRI | WQ_MEM_RECLAIM,
					clamp(num_online_cpus() / 3, 2U, 12U));
	if (!virtax_rest || !virtax_side_by_side || !virtax_taking) {
		if (virtax_taking)
			destroy_workqueue(virtax_taking);
		if (virtax_rest)
			destroy_workqueue(virtax_rest);
		if (virtax_side_by_side)
			destroy_workqueue(virtax_side_by_side);
		kmem_cache_destroy(virtax_goings);
		return -ENOMEM;
	}
	return 0;
}

void virtax_straddles_exit(void)
{
	virtax_rooms_free();
	destroy_workqueue(virtax_taking);
	destroy_workqueue(virtax_side_by_side);
	destroy_workqueue(virtax_rest);
	kmem_cache_destroy(virtax_goings);
}
