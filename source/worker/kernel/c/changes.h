/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * How a page that settled is told: as the words that changed since home had it last, as
 * the words that are not zeros, as all its bytes, or as zeros. Nothing here knows of a link, a lock or a page's owner, so
 * that the same lines are tried outside the kernel too (tests/changes.c).
 *
 * Both hosts keep a sum of every page that was told. It is made so that a word that
 * changes changes the sum by what that word alone adds to it: who tells and who is told
 * both bring it forward from the changed words, and need not read the rest of the page.
 * The sum told with the changes is that of the whole page after them. One who had another
 * page before, or reads another word in the place of one that changed, finds another sum.
 */
#ifndef VIRTAX_CHANGES_H
#define VIRTAX_CHANGES_H

#define VIRTAX_WORDS (PAGE_SIZE / sizeof(u64))
/* So many words say which of a page's changed, a bit for each. */
#define VIRTAX_WHICH (VIRTAX_WORDS / 64)
/* With more than this many changed, the page is told whole. */
#define VIRTAX_CHANGES_MOST (VIRTAX_WORDS * 3 / 4)

#define VIRTAX_TOLD_CHANGES 0
#define VIRTAX_TOLD_BYTES 1
#define VIRTAX_TOLD_ZEROS 2
#define VIRTAX_TOLD_WORDS 3

/*
 * One page as it is told. `what` has its number in the lowest 40 bits, how many of its
 * words follow in the next 12, in the next 8 which of the VIRTAX_WHICH words that say
 * where they go are not 0 and follow them, and then how it is told.
 */
struct virtax_record {
	__le64 what;
	__le64 sum;
	u64 words[];
};

#define VIRTAX_RECORD_COUNT_AT 40
#define VIRTAX_RECORD_PRESENT_AT 52
#define VIRTAX_RECORD_HOW_AT 60
#define VIRTAX_RECORD_MOST (sizeof(struct virtax_record) + PAGE_SIZE)

/* A record, read. */
struct virtax_told_page {
	u64 offset;
	u64 sum;
	u32 how;
	u32 count;
	u64 which[VIRTAX_WHICH];
	const u64 *words;
};

/* What a word adds to the sum of its page, by where in it it is. */
static __always_inline u64 virtax_word_sum(u64 word, u32 at)
{
	word ^= (at + 1) * 0x9e3779b97f4a7c15ULL;
	word ^= word >> 32;
	word *= 0xd6e8feb86659fd93ULL;
	return word ^ word >> 32;
}

static inline u64 virtax_page_sum(const u64 *words)
{
	u64 sum = 0;
	u32 at;

	for (at = 0; at < VIRTAX_WORDS; at++)
		sum += virtax_word_sum(words[at], at);
	return sum;
}

static inline u64 virtax_record_what(u64 offset, u32 count, u32 present, u32 how)
{
	return offset | (u64)count << VIRTAX_RECORD_COUNT_AT | (u64)present << VIRTAX_RECORD_PRESENT_AT |
	       (u64)how << VIRTAX_RECORD_HOW_AT;
}

/*
 * Tells the page by what differs in `is` from `was`, which becomes the same, and brings
 * its sum forward; `how` says whether home has it as it was (VIRTAX_TOLD_CHANGES), or it
 * was all zeros (VIRTAX_TOLD_WORDS). Returns how many bytes that took, or 0 when too much
 * differs for it: then it is to be told whole.
 */
static inline u32 virtax_record_changes(struct virtax_record *record, u64 offset, const u64 *is, u64 *was, u64 *sum,
					u32 how)
{
	u64 which[VIRTAX_WHICH];
	u32 count = 0, present = 0, next, of;
	u64 by = 0;

	for (of = 0; of < VIRTAX_WHICH; of++) {
		u64 changed = 0;
		u32 line, in;

		for (line = 0; line < 64; line += 8) {
			const u64 *now = is + of * 64 + line;
			u64 *then = was + of * 64 + line;

			if (likely(!((now[0] ^ then[0]) | (now[1] ^ then[1]) | (now[2] ^ then[2]) | (now[3] ^ then[3]) |
				     (now[4] ^ then[4]) | (now[5] ^ then[5]) | (now[6] ^ then[6]) | (now[7] ^ then[7]))))
				continue;
			for (in = 0; in < 8; in++) {
				u64 word = READ_ONCE(now[in]);
				u32 at = of * 64 + line + in;

				if (word == then[in])
					continue;
				changed |= 1ULL << (line + in);
				by += virtax_word_sum(word, at) - virtax_word_sum(then[in], at);
				then[in] = word;
				if (count < VIRTAX_CHANGES_MOST)
					record->words[count] = word;
				count++;
			}
		}
		which[of] = changed;
	}
	*sum += by;
	if (count > VIRTAX_CHANGES_MOST)
		return 0;
	next = count;
	for (of = 0; of < VIRTAX_WHICH; of++) {
		if (!which[of])
			continue;
		present |= 1U << of;
		record->words[next++] = which[of];
	}
	record->what = cpu_to_le64(virtax_record_what(offset, count, present, how));
	record->sum = cpu_to_le64(*sum);
	return sizeof(*record) + next * sizeof(u64);
}

static inline u32 virtax_record_bytes(struct virtax_record *record, u64 offset, const u64 *is, u64 sum)
{
	record->what = cpu_to_le64(virtax_record_what(offset, VIRTAX_WORDS, 0, VIRTAX_TOLD_BYTES));
	record->sum = cpu_to_le64(sum);
	memcpy(record->words, is, PAGE_SIZE);
	return sizeof(*record) + PAGE_SIZE;
}

static inline u32 virtax_record_zeros(struct virtax_record *record, u64 offset)
{
	record->what = cpu_to_le64(virtax_record_what(offset, 0, 0, VIRTAX_TOLD_ZEROS));
	record->sum = 0;
	return sizeof(*record);
}

/* Reads the record at `bytes`, of which `left` are there: how many it has, or 0 when it is none of ours. */
static inline u32 virtax_record_read(const void *bytes, u32 left, struct virtax_told_page *told)
{
	const struct virtax_record *record = bytes;
	u32 next, size, of, present, found = 0;
	u64 what;

	if (left < sizeof(*record))
		return 0;
	what = le64_to_cpu(record->what);
	told->offset = what & ((1ULL << VIRTAX_RECORD_COUNT_AT) - 1);
	told->count = what >> VIRTAX_RECORD_COUNT_AT & 0xfff;
	told->how = what >> VIRTAX_RECORD_HOW_AT;
	told->sum = le64_to_cpu(record->sum);
	told->words = record->words;
	present = what >> VIRTAX_RECORD_PRESENT_AT & 0xff;
	switch (told->how) {
	case VIRTAX_TOLD_CHANGES:
	case VIRTAX_TOLD_WORDS:
		if (told->count > VIRTAX_CHANGES_MOST)
			return 0;
		break;
	case VIRTAX_TOLD_BYTES:
		if (told->count != VIRTAX_WORDS || present)
			return 0;
		break;
	case VIRTAX_TOLD_ZEROS:
		if (told->count || present)
			return 0;
		break;
	default:
		return 0;
	}
	size = sizeof(*record) + (told->count + hweight8(present)) * sizeof(u64);
	if (size > left)
		return 0;
	next = told->count;
	for (of = 0; of < VIRTAX_WHICH; of++) {
		told->which[of] = present >> of & 1 ? record->words[next++] : 0;
		found += hweight64(told->which[of]);
	}
	return told->how == VIRTAX_TOLD_BYTES || found == told->count ? size : 0;
}

/* The sum of the page after its changes: `is` is the page before them, NULL for zeros, and `sum` its sum. */
static inline u64 virtax_told_sum(const struct virtax_told_page *told, const u64 *is, u64 sum)
{
	const u64 *word = told->words;
	u32 of;

	for (of = 0; of < VIRTAX_WHICH; of++) {
		u64 which = told->which[of];

		for (; which; which &= which - 1) {
			u32 at = of * 64 + __ffs64(which);

			sum += virtax_word_sum(*word++, at) - virtax_word_sum(is ? is[at] : 0, at);
		}
	}
	return sum;
}

/* Makes the changes in the page. */
static inline void virtax_told_make(const struct virtax_told_page *told, u64 *words)
{
	const u64 *word = told->words;
	u32 of;

	for (of = 0; of < VIRTAX_WHICH; of++) {
		u64 which = told->which[of];

		for (; which; which &= which - 1)
			words[of * 64 + __ffs64(which)] = *word++;
	}
}

#endif
