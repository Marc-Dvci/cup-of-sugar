// SPDX-License-Identifier: GPL-2.0-only
/*
 * changes.h outside the kernel: pages that change in every way, told and made again on the
 * other side, and records that are cut, turned or about another page than home has, none of
 * which may be taken. `cc -O2 -Wall -fsanitize=address,undefined -o changes changes.c && ./changes`
 * says what it tried; with a number, how long a page takes.
 */
#include <endian.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef uint64_t u64;
typedef uint32_t u32;
typedef uint8_t u8;
typedef uint64_t __le64;
#define PAGE_SIZE 4096UL
#ifndef __always_inline
#define __always_inline inline __attribute__((always_inline))
#endif
#define likely(x) __builtin_expect(!!(x), 1)
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define cpu_to_le64 htole64
#define le64_to_cpu le64toh
#define hweight8 __builtin_popcount
#define hweight64 __builtin_popcountll
#define __ffs64 __builtin_ctzll
#include "../c/changes.h"

static u64 state = 88172645463325252ULL;
static u64 chance(void)
{
	state ^= state << 13;
	state ^= state >> 7;
	return state ^= state << 17;
}

#define CHECK(what) do { if (!(what)) { printf("WRONG at line %d, try %lu: %s\n", __LINE__, tries, #what); exit(1); } } while (0)

static double now(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec + t.tv_nsec / 1e9;
}

static void speed(u64 pages)
{
	u64 *is = aligned_alloc(4096, pages * 4096), *was = aligned_alloc(4096, pages * 4096), at, in, sum = 0, bytes = 0;
	struct virtax_record *record = malloc(VIRTAX_RECORD_MOST);
	double began;

	for (at = 0; at < pages * 512; at++)
		is[at] = was[at] = at * 77;
	for (at = 0; at < pages; at++)
		for (in = 0; in < 20; in++)
			is[at * 512 + chance() % 512] = chance();
	began = now();
	for (at = 0; at < pages; at++)
		bytes += virtax_record_changes(record, at, is + at * 512, was + at * 512, &sum, VIRTAX_TOLD_CHANGES);
	printf("%lu pages, some 20 words changed in each: %.0f ns a page, %lu bytes a page\n", pages, (now() - began) * 1e9 / pages, bytes / pages);
	free(record);
	free(was);
	free(is);
}

int main(int c, char **v)
{
	static u64 is[512], was[512], home[512], before[512];
	struct virtax_record *record = malloc(VIRTAX_RECORD_MOST);
	struct virtax_told_page told;
	u64 tries, whole = 0, turned = 0, cut = 0, other = 0;

	if (c > 1) {
		speed(strtoull(v[1], 0, 0));
		return 0;
	}
	for (tries = 0; tries < 300000; tries++) {
		u64 offset = chance() & 0xffffffffffULL, sum, after, words = chance() % 4 ? chance() % 24 : chance() % 700, at;
		u32 size, in, bit;

		if (tries % 64 == 0)
			for (at = 0; at < 512; at++)
				is[at] = was[at] = home[at] = chance() % 3 ? chance() : 0;
		sum = virtax_page_sum(was);
		memcpy(before, home, sizeof(before));
		for (at = 0; at < words; at++)
			is[chance() % 512] = chance() % 5 ? chance() : 0;
		for (at = 0, in = 0; at < 512; at++)
			in += is[at] != was[at];
		after = sum;
		size = virtax_record_changes(record, offset, is, was, &after, VIRTAX_TOLD_CHANGES);
		CHECK(!memcmp(is, was, 4096));
		CHECK(after == virtax_page_sum(is));
		CHECK(!size == (in > VIRTAX_CHANGES_MOST));
		if (!size) {
			whole++;
			size = virtax_record_bytes(record, offset, is, after);
			CHECK(virtax_record_read(record, size, &told) == size && told.how == VIRTAX_TOLD_BYTES && told.offset == offset);
			CHECK(!memcmp(told.words, is, 4096) && told.sum == virtax_page_sum(told.words));
			memcpy(home, is, 4096);
			continue;
		}
		CHECK(virtax_record_read(record, size, &told) == size && told.how == VIRTAX_TOLD_CHANGES);
		CHECK(told.offset == offset && told.count == in);
		CHECK(virtax_told_sum(&told, home, sum) == told.sum);
		/* All but its end is no record, or one that says something else. */
		if (size > sizeof(*record)) {
			CHECK(!virtax_record_read(record, size - 8, &told));
			cut++;
			/* One bit turned anywhere but in the page's number. */
			bit = 40 + chance() % (size * 8 - 40);
			((u8 *)record)[bit / 8] ^= 1 << bit % 8;
			if (virtax_record_read(record, size, &told) == size && told.how == VIRTAX_TOLD_CHANGES)
				CHECK(virtax_told_sum(&told, home, sum) != told.sum);
			((u8 *)record)[bit / 8] ^= 1 << bit % 8;
			turned++;
			/* Home has another word in the place of one that changed. */
			CHECK(virtax_record_read(record, size, &told) == size);
			for (at = 0; at < 8 && !told.which[at]; at++);
			at = at * 64 + __ffs64(told.which[at]);
			home[at] ^= 1ULL << chance() % 64;
			CHECK(virtax_told_sum(&told, home, sum) != told.sum);
			memcpy(home, before, 4096);
			other++;
		}
		CHECK(virtax_record_read(record, size, &told) == size);
		virtax_told_make(&told, home);
		CHECK(!memcmp(home, is, 4096) && virtax_page_sum(home) == told.sum);
	}
	/* A page that was zeros, told by what is not. */
	for (tries = 0; tries < 20000; tries++) {
		u64 sum, zeros, words = chance() % 380, at;
		u32 size;

		memset(is, 0, sizeof(is));
		memset(was, 0, sizeof(was));
		sum = zeros = virtax_page_sum(was);
		for (at = 0; at < words; at++)
			is[chance() % 512] = chance();
		size = virtax_record_changes(record, 5, is, was, &sum, VIRTAX_TOLD_WORDS);
		CHECK(size && virtax_record_read(record, size, &told) == size && told.how == VIRTAX_TOLD_WORDS);
		CHECK(virtax_told_sum(&told, NULL, zeros) == told.sum && told.sum == virtax_page_sum(is));
		memset(home, 0, sizeof(home));
		virtax_told_make(&told, home);
		CHECK(!memcmp(home, is, 4096));
	}
	memset(record, 0xff, VIRTAX_RECORD_MOST);
	CHECK(virtax_record_zeros(record, 7) == sizeof(*record) && virtax_record_read(record, sizeof(*record), &told) == sizeof(*record));
	CHECK(told.how == VIRTAX_TOLD_ZEROS && told.offset == 7);
	for (tries = 0; tries < 2000000; tries++) {
		u64 left = chance() % (VIRTAX_RECORD_MOST + 1);
		u32 size;

		record->what = chance() & chance();
		size = virtax_record_read(record, left, &told);
		CHECK(size <= left);
	}
	printf("300,000 pages told and made again, %lu of them whole; %lu cut, %lu with a bit turned and %lu about another page, none taken\n", whole, cut, turned, other);
	free(record);
	return 0;
}
