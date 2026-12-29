/*
 * The link of a memory that lies on two hosts (zig/Straddle.zig): what each may
 * do with every page, the messages about them, and the faults that wait.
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
 * rest, and once they run again it copies and sends them all. Home
 * keeps what comes apart, link by link, until every link has said that the
 * settlement is whole, and only then takes it: a link that ends before leaves home
 * with the settlement before, and nothing of this one.
 *
 * A page that settled before is sent as the words that changed in it since: away keeps
 * what it sent last, and home's own copy is as it was then. Before home keeps them apart
 * it looks whether the page has the sum with them that it had where they were told: a
 * page that would not be as it was sent ends the link, and home goes on from the
 * settlement before.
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

/* protocol.zig's kinds and rights, as they are sent. */
#define VIRTAX_ASK 1
#define VIRTAX_TAKE 3
#define VIRTAX_SWEEP 9
/* Those that are about no page. */
#define VIRTAX_FLUSH 0x40
#define VIRTAX_FLUSHED 0x41
/* All of a settlement has been said on this link: `page` says which it is. */
#define VIRTAX_WHOLE 0x42
#define VIRTAX_SETTLED 7

/* protocol.zig's Settling. */
#define VIRTAX_NEVER 0
#define VIRTAX_BETWEEN 1
#define VIRTAX_NOW 2

/* protocol.zig's contents; bytes that are all zeros are not sent. */
#define VIRTAX_BYTES 1
#define VIRTAX_MARKS 2
#define VIRTAX_ZEROS 3
/* Of a page that settles: the words that changed since it last did. */
#define VIRTAX_CHANGES 4

#define VIRTAX_WORDS (PAGE_SIZE / sizeof(u64))
/* So many words say which of a page's changed, a bit for each. */
#define VIRTAX_WHICH (VIRTAX_WORDS / 64)
/* With more than this many changed, the page is sent whole. */
#define VIRTAX_CHANGES_MOST (VIRTAX_WORDS * 3 / 4)
/* So many pages are kept as they were sent at most: a GiB. */
#define VIRTAX_KEPT_MOST (1ULL << (30 - PAGE_SHIFT))

/* protocol.Page's `leaves`. */
#define VIRTAX_LEAVES BIT(14)

struct virtax_said {
	__le64 page;
	/*
	 * Of VIRTAX_TAKE and VIRTAX_SWEEP: which others of the 64 pages around `page` it is about too, a bit
	 * for each. With VIRTAX_CHANGES: the sum of the whole page.
	 */
	__le64 also;
	u8 kind;
	u8 right;
	/*
	 * What comes with it: nothing (0), zeros, or the page's bytes or marks after it. Or its changes: a bit
	 * for each of its words, and those that changed.
	 */
	u8 content;
	u8 reserved;
	/* Of VIRTAX_WHOLE: the bytes of the settlement's state after it. With VIRTAX_CHANGES: of the words. */
	__le32 size;
} __packed;

struct virtax_going {
	struct list_head list;
	struct virtax_said said;
	struct page *page;
	/* What was sent of the page last, if it is to go as its changes: from then on, the words that did. */
	struct page *before;
	u64 changed[VIRTAX_WHICH];
	/* Of VIRTAX_WHOLE: the settlement's state. */
	void *state;
	/* How much of it the connection has taken. */
	u32 taken;
#ifdef VIRTAX_TEST_HOOKS
	bool refused;
#endif
};

/*
 * A page that settled, kept apart by home until the settlement is whole: all of it, or its
 * changes, a bit for each of its words and then those that changed. Or a page away owes home.
 */
struct virtax_apart {
	struct list_head list;
	u64 offset;
	struct page *page;
	bool changes;
	u64 changed[];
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
	/* Home: what this link brought of the settlement that is not whole yet. */
	struct list_head apart;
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
	/* How many of the links have pages, and the word that a settlement is whole. */
	u32 paged;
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
	u8 *times;
	struct xarray sent;
	/* Where pages are logged: what was sent of each last, while it is away's to write; and of how many. */
	struct page **kept;
	atomic64_t keeps;
	/*
	 * Home: how many links have said all of the next settlement, the last that is whole,
	 * how many links still put it in place, and the states of settlements untaken.
	 */
	u32 words;
	u64 whole;
	atomic_t takers;
	wait_queue_head_t whole_wait;
	struct list_head told;
	atomic_t ended;
	atomic64_t counts[VIRTAX_COUNTS];
};

static struct workqueue_struct *virtax_rest;
/* Copying and sending: the machine waits for both. */
static struct workqueue_struct *virtax_side_by_side;
static struct kmem_cache *virtax_goings;

static void virtax_count(struct virtax_straddle *straddle, u32 which, u64 by)
{
	atomic64_add(by, &straddle->counts[which]);
}

bool virtax_straddle_is_home(void *of)
{
	return ((struct virtax_straddle *)of)->home;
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
	kvfree(straddle->states);
	kvfree(straddle->seen);
	kvfree(straddle->groups);
	kvfree(straddle->noted);
	kvfree(straddle->changed[0]);
	kvfree(straddle->changed[1]);
	kvfree(straddle->changed_in);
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

static void virtax_link_add(struct virtax_link *link, struct virtax_going *going)
{
#ifdef VIRTAX_TEST_HOOKS
	going->refused = false;
#endif
	atomic_inc(&link->queued);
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
	going->before = NULL;
	going->state = NULL;
	going->taken = 0;
	virtax_link_add(link, going);
}

/* A page of a settlement: `before` is what home has of it, NULL when that is not known, and is taken over. */
static void virtax_link_queue_settled(struct virtax_link *link, u64 page, u8 right, u8 content, struct page *bytes,
				      struct page *before)
{
	struct virtax_going *going = kmem_cache_alloc(virtax_goings, GFP_KERNEL | __GFP_NOFAIL);

	going->said = (struct virtax_said){
		.page = cpu_to_le64(page),
		.kind = VIRTAX_SETTLED,
		.right = right,
		.content = content,
	};
	going->page = bytes;
	going->before = before;
	going->state = NULL;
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

static void virtax_link_sent(struct virtax_link *link, struct virtax_going *going)
{
	spin_lock(&link->lock);
	list_del(&going->list);
	spin_unlock(&link->lock);
	if (going->page)
		put_page(going->page);
	if (going->before)
		put_page(going->before);
	kvfree(going->state);
	kmem_cache_free(virtax_goings, going);
	atomic_dec(&link->queued);
}

/* A sum in which every word of the page counts, and where it stands: with these changes, if there are any. */
static __always_inline u64 virtax_sum(const u64 *words, const u64 *changed)
{
	const u64 *next = changed + VIRTAX_WHICH;
	u64 sums[4] = { 1, 2, 3, 4 };
	u32 at, of;

	for (at = 0; at < VIRTAX_WORDS; at += ARRAY_SIZE(sums)) {
		u32 which = changed ? changed[at / 64] >> (at % 64) : 0;

		for (of = 0; of < ARRAY_SIZE(sums); of++) {
			u64 word = which >> of & 1 ? *next++ : words[at + of];

			sums[of] = (rol64(sums[of], 29) ^ word) * 0x9e3779b97f4a7c15ULL;
		}
	}
	return sums[0] ^ rol64(sums[1], 17) ^ rol64(sums[2], 31) ^ rol64(sums[3], 47);
}

/* Makes the changes in the page: nobody else reads or writes it. */
void virtax_straddle_change(struct page *page, const u64 *changed)
{
	const u64 *next = changed + VIRTAX_WHICH;
	u64 *words = kmap_local_page(page);
	u32 of;

	for (of = 0; of < VIRTAX_WHICH; of++) {
		u64 which = changed[of];

		for (; which; which &= which - 1)
			words[of * 64 + __ffs64(which)] = *next++;
	}
	kunmap_local(words);
}

/*
 * Has the page go as the words that changed since it went last, unless they are too many.
 * They take the place of what was sent then, which nobody else has: that went before, by
 * the same link.
 */
static void virtax_going_changes(struct virtax_straddle *straddle, struct virtax_going *going)
{
	const u64 *words = kmap_local_page(going->page);
	u64 *before = kmap_local_page(going->before);
	u32 at, count = 0;
	u64 sum = 0;

	memset(going->changed, 0, sizeof(going->changed));
	for (at = 0; at < VIRTAX_WORDS; at++) {
		u64 differs = words[at] != before[at];

		going->changed[at / 64] |= differs << (at % 64);
		before[count] = words[at];
		count += differs;
	}
	if (count <= VIRTAX_CHANGES_MOST)
		sum = virtax_sum(words, NULL);
	kunmap_local(before);
	kunmap_local(words);
	if (count > VIRTAX_CHANGES_MOST) {
		put_page(going->before);
		going->before = NULL;
		return;
	}
	going->said.content = VIRTAX_CHANGES;
	going->said.also = cpu_to_le64(sum);
	going->said.size = cpu_to_le32(count * sizeof(u64));
	virtax_count(straddle, VIRTAX_COUNT_SENT_CHANGES, 1);
}

/* Sends what is left of one message: 0 once all of it is taken. */
static int virtax_link_send_one(struct virtax_link *link, struct virtax_going *going, int flags)
{
	struct msghdr message = { .msg_flags = flags | MSG_NOSIGNAL };
	struct kvec parts[3];
	struct page *page;
	void *bytes = NULL;
	u32 whole, size;
	int count = 0;
	int sent;

	/* Once: what was sent before is gone then. */
	if (going->before && going->said.content != VIRTAX_CHANGES)
		virtax_going_changes(link->straddle, going);
	page = going->before ?: going->page;
	size = page && !going->before ? PAGE_SIZE : le32_to_cpu(going->said.size);
	parts[count++] = (struct kvec){ &going->said, sizeof(going->said) };
	if (going->before)
		parts[count++] = (struct kvec){ going->changed, sizeof(going->changed) };
	whole = sizeof(going->said) + size + (going->before ? sizeof(going->changed) : 0);
	if (size) {
		if (page)
			bytes = kmap_local_page(page);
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

/*
 * Keeps what is sent of a page now, none of it for zeros, and returns what was kept: what home
 * has, once all that was said before has come to it. NULL when that is not known, or when it
 * is of this very settlement, which home does not have yet. Under the page's bucket.
 */
static struct page *virtax_straddle_keep(struct virtax_straddle *straddle, u64 offset, struct page *sent)
{
	unsigned long round = READ_ONCE(straddle->round) + 1;
	struct page *before;

	if (!straddle->kept)
		return NULL;
	before = straddle->kept[offset];
	if (sent && !before && atomic64_inc_return(&straddle->keeps) > VIRTAX_KEPT_MOST) {
		atomic64_dec(&straddle->keeps);
		return NULL;
	}
	if (!sent && before)
		atomic64_dec(&straddle->keeps);
	if (sent) {
		get_page(sent);
		set_page_private(sent, round);
	}
	straddle->kept[offset] = sent;
	if (before && page_private(before) == round) {
		put_page(before);
		return NULL;
	}
	return before;
}

/* The page is away's to write no more: home may change it. Under its bucket. */
void virtax_straddle_forget(void *of, u64 offset)
{
	struct page *before = virtax_straddle_keep(of, offset, NULL);

	if (before)
		put_page(before);
}

/* A page of the settlement under way, `copy` of it, NULL for zeros. Under its bucket. */
void virtax_straddle_send_settled(void *of, u64 offset, u32 right, u32 content, struct page *copy)
{
	struct virtax_straddle *straddle = of;
	struct page *before = virtax_straddle_keep(straddle, offset, copy);

	if (before && !copy) {
		put_page(before);
		before = NULL;
	}
	virtax_link_queue_settled(virtax_link_of(straddle, offset), offset, right,
				  copy || content != VIRTAX_BYTES ? content : VIRTAX_ZEROS, copy, before);
	virtax_count(straddle, VIRTAX_COUNT_SENT, 1);
	if (copy)
		virtax_count(straddle, VIRTAX_COUNT_SENT_PAGES, 1);
}

void virtax_straddle_pump(void *of, u64 offset)
{
	struct virtax_straddle *straddle = of;

	virtax_link_pump(virtax_link_of(straddle, offset));
	if (!straddle->home)
		virtax_link_pump(&straddle->links[straddle->count - 1]);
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
	struct virtax_apart *owed = kmalloc(sizeof(*owed), GFP_KERNEL | __GFP_NOFAIL);

	*owed = (struct virtax_apart){ .offset = offset };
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
	struct virtax_apart *owed, *next;
	LIST_HEAD(answered);
	int error = 0;
	u32 at;

	if (!straddle->cut)
		return 0;
	straddle->cut = false;
	for (at = 0; at < straddle->cut_groups && !error && !READ_ONCE(straddle->broken); at++) {
		u64 first = (u64)groups[at] << 6;

		error = virtax_straddle_copy_group(straddle->memory, straddle, first);
		virtax_straddle_pump(straddle, first);
		cond_resched();
	}
	if (error || READ_ONCE(straddle->broken)) {
		/* Half a settlement is none: home goes on from the one before. */
		kvfree(straddle->cut_state);
		straddle->cut_state = NULL;
		virtax_straddle_break(straddle, "it could not settle", error);
		return error ?: -EPIPE;
	}
	straddle->round++;
	for (at = 0; at < straddle->paged; at++)
		virtax_link_queue_whole(&straddle->links[at], straddle->round, at ? NULL : straddle->cut_state,
					at ? 0 : straddle->cut_size);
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

/* At most so many copy what was written side by side, one for so many pages; each takes a few at a time. */
#define VIRTAX_COPIERS 12
#define VIRTAX_COPIES 96
#define VIRTAX_COPIES_AT_ONCE 16

struct virtax_copying {
	struct virtax_straddle *straddle;
	const u64 *pages;
	u64 count;
	u32 round;
	atomic64_t next;
	atomic_t error;
};

struct virtax_copier {
	struct work_struct work;
	struct virtax_copying *copying;
};

static void virtax_straddle_copy_some(struct virtax_copying *copying)
{
	struct virtax_straddle *straddle = copying->straddle;
	u64 at, last;

	while ((at = atomic64_fetch_add(VIRTAX_COPIES_AT_ONCE, &copying->next)) < copying->count) {
		for (last = min(at + VIRTAX_COPIES_AT_ONCE, copying->count); at < last; at++) {
			u64 offset = copying->pages[at];
			int error = 0;

			if (offset >= straddle->pages)
				error = -EINVAL;
			/* Written by several processors, it is in the log of each. */
			else if (xchg(&straddle->changed_in[offset], copying->round) != copying->round)
				error = virtax_straddle_copy_logged(straddle->memory, straddle, offset);
			if (error) {
				atomic_set(&copying->error, error);
				return;
			}
		}
	}
}

static void virtax_straddle_copier(struct work_struct *work)
{
	virtax_straddle_copy_some(container_of(work, struct virtax_copier, work)->copying);
}

/* Copies what was written, the machine's processors held still: by several at once, to be done with it soon. */
static int virtax_straddle_copy_log(struct virtax_straddle *straddle, const u64 *pages, u64 count)
{
	u32 copiers = min3((u32)min(count / VIRTAX_COPIES, U32_MAX), VIRTAX_COPIERS - 1, num_online_cpus() - 1);
	struct virtax_copying copying = {
		.straddle = straddle,
		.pages = pages,
		.count = count,
		.round = straddle->round + 1,
	};
	struct virtax_copier others[VIRTAX_COPIERS - 1];
	u32 at;

	for (at = 0; at < copiers; at++) {
		others[at].copying = &copying;
		INIT_WORK_ONSTACK(&others[at].work, virtax_straddle_copier);
		queue_work(virtax_side_by_side, &others[at].work);
	}
	virtax_straddle_copy_some(&copying);
	/* One that has not begun by now has nothing left to do, and is not waited for. */
	for (at = 0; at < copiers; at++) {
		cancel_work_sync(&others[at].work);
		destroy_work_on_stack(&others[at].work);
	}
	return atomic_read(&copying.error);
}

/* The pages home waits for that stay open to writes are closed: they are to go. */
static int virtax_straddle_close_all_owed(struct virtax_straddle *straddle)
{
	struct virtax_apart *owed;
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

static void virtax_apart_free(struct list_head *list)
{
	struct virtax_apart *apart, *next;

	list_for_each_entry_safe(apart, next, list, list) {
		if (apart->page)
			put_page(apart->page);
		kfree(apart);
	}
	INIT_LIST_HEAD(list);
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
 * A link has said all of settlement `round`: returns once every one with pages has, which makes it
 * whole, or false when the other host is gone before. All of them are told the same: one
 * that gives up takes its word back, and none after it finds them all.
 */
static bool virtax_link_agrees(struct virtax_link *link, u64 round)
{
	struct virtax_straddle *straddle = link->straddle;
	bool whole;

	spin_lock(&straddle->late_lock);
	if (++straddle->words == straddle->paged) {
		atomic_set(&straddle->takers, straddle->paged);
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
	struct virtax_apart *apart;
	u64 pages = 0;

	if (!straddle->home || !straddle->settles || round != straddle->round + 1)
		return -EINVAL;
	list_for_each_entry(apart, &link->apart, list)
		if (!virtax_straddle_is_aways(straddle->memory, straddle, apart->offset))
			return -EINVAL;
	if (*kept) {
		(*kept)->round = round;
		spin_lock(&straddle->late_lock);
		list_add_tail(&(*kept)->list, &straddle->told);
		spin_unlock(&straddle->late_lock);
		*kept = NULL;
	}
	if (!virtax_link_agrees(link, round))
		return -EPIPE;
	list_for_each_entry(apart, &link->apart, list) {
		/* Half of it is worse than waiting for memory: that is all there is to fail now. */
		while (apart->changes ?
		       virtax_straddle_take_changes(straddle->memory, straddle, apart->offset, apart->changed) :
		       virtax_straddle_take_settled(straddle->memory, straddle, apart->offset, apart->page))
			msleep(1);
		pages++;
	}
	virtax_apart_free(&link->apart);
	virtax_count(straddle, VIRTAX_COUNT_SETTLED_PAGES, pages);
	if (atomic_dec_and_test(&straddle->takers)) {
		virtax_count(straddle, VIRTAX_COUNT_SETTLED, 1);
		smp_store_release(&straddle->round, round);
		wake_up_all(&straddle->whole_wait);
	} else {
		virtax_look_for(straddle, smp_load_acquire(&straddle->round) >= round);
		/* None of them waits for the other host any more: they all get there. */
		wait_event(straddle->whole_wait, smp_load_acquire(&straddle->round) >= round);
	}
	return 0;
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

/*
 * A page that settled, by what changed in it since it last did: home's own copy is as it was
 * then, and stays so until the settlement is whole.
 */
static int virtax_link_read_changes(struct virtax_link *link, const struct virtax_said *said)
{
	struct virtax_straddle *straddle = link->straddle;
	u64 offset = le64_to_cpu(said->page);
	u32 size = le32_to_cpu(said->size);
	struct virtax_apart *apart;
	struct page *before;
	u32 count = 0, at;
	u64 *words;
	u64 sum;
	int error;

	if (said->kind != VIRTAX_SETTLED || !straddle->home || !straddle->settles || size % sizeof(u64) ||
	    size > VIRTAX_CHANGES_MOST * sizeof(u64))
		return -EINVAL;
	apart = kmalloc(struct_size(apart, changed, VIRTAX_WHICH + size / sizeof(u64)), GFP_KERNEL | __GFP_NOFAIL);
	*apart = (struct virtax_apart){ .offset = offset, .changes = true };
	error = virtax_link_read(link, apart->changed, VIRTAX_WHICH * sizeof(u64) + size);
	for (at = 0; at < VIRTAX_WHICH && !error; at++)
		count += hweight64(apart->changed[at]);
	if (!error && count * sizeof(u64) != size)
		error = -EINVAL;
	if (!error)
		error = virtax_straddle_settled_before(straddle->memory, straddle, offset, &before);
	if (error) {
		kfree(apart);
		return error;
	}
	words = kmap_local_page(before);
	sum = virtax_sum(words, apart->changed);
	kunmap_local(words);
	put_page(before);
	if (sum != le64_to_cpu(said->also)) {
		kfree(apart);
		return -EIO;
	}
	list_add_tail(&apart->list, &link->apart);
	return 0;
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
	offset = le64_to_cpu(said.page);
	if (offset >= straddle->pages || said.content > VIRTAX_CHANGES)
		return -EINVAL;
	if (said.content == VIRTAX_CHANGES)
		return virtax_link_read_changes(link, &said);
	if (said.content == VIRTAX_BYTES || said.content == VIRTAX_MARKS) {
		void *bytes;

		page = alloc_page(GFP_HIGHUSER | __GFP_NOFAIL);
		bytes = kmap_local_page(page);
		error = virtax_link_read(link, bytes, PAGE_SIZE);
		kunmap_local(bytes);
		virtax_count(straddle, VIRTAX_COUNT_CAME_PAGES, 1);
	}
	if (!error && said.kind == VIRTAX_SETTLED && straddle->home && straddle->settles) {
		struct virtax_apart *apart = kmalloc(sizeof(*apart), GFP_KERNEL | __GFP_NOFAIL);

		*apart = (struct virtax_apart){ .offset = offset, .page = page };
		list_add_tail(&apart->list, &link->apart);
		return 0;
	}
	if (!error)
		error = virtax_straddle_arrived(straddle->memory, straddle, offset, said.kind, said.right,
						said.content == VIRTAX_ZEROS ? VIRTAX_BYTES : said.content,
						le64_to_cpu(said.also), page);
	if (page)
		put_page(page);
	/* The answer goes by the page's own link. */
	virtax_straddle_pump(straddle, offset);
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
	struct virtax_state *state, *after;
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
		virtax_apart_free(&link->apart);
		sockfd_put(link->socket);
	}
	list_splice_init(&straddle->parked, &straddle->late);
	list_for_each_entry_safe(late, next, &straddle->late, list)
		kfree(late);
	virtax_apart_free(&straddle->owed);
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
		/* Without it, pages are always sent whole. */
		if (straddle->logged)
			straddle->kept = kvcalloc(straddle->pages, sizeof(*straddle->kept), GFP_KERNEL);
		noted = straddle->noted && straddle->changed[0] && straddle->changed[1] && straddle->changed_in &&
			straddle->times;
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
	straddle->paged = max(straddle->count, 2U) - 1;
	if (!error)
		error = virtax_straddle_begin(memory, straddle);
	if (error) {
		virtax_straddle_stop(straddle);
		return error;
	}
	error = virtax_straddle_start(straddle);
	if (error) {
		virtax_straddle_end(memory);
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
	virtax_straddle_end(memory);
	virtax_straddle_stop(straddle);
	return 0;
}

/* The file that had the memory lie on two hosts is closed: its vmm is gone. */
void virtax_straddle_abandon(void *memory, void *of)
{
	virtax_straddle_end(memory);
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
	if (!virtax_rest || !virtax_side_by_side) {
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
	destroy_workqueue(virtax_side_by_side);
	destroy_workqueue(virtax_rest);
	kmem_cache_destroy(virtax_goings);
}
