#include <linux/highmem.h>

#include "virtax.h"

static struct page *virtax_zero;

struct page *virtax_page_new(void)
{
	return alloc_page(GFP_HIGHUSER | __GFP_ZERO);
}

void virtax_page_copy(struct page *to, struct page *from)
{
	copy_highpage(to, from);
}

void virtax_page_fill(struct page *page, const void *bytes)
{
	void *address = kmap_local_page(page);

	memcpy(address, bytes, PAGE_SIZE);
	kunmap_local(address);
}

/* A page of its own with these bytes. */
struct page *virtax_page_of(const void *bytes)
{
	struct page *page = alloc_page(GFP_HIGHUSER);

	if (page)
		virtax_page_fill(page, bytes);
	return page;
}

void virtax_page_put(struct page *page)
{
	put_page(page);
}

void virtax_page_get(struct page *page)
{
	get_page(page);
}

bool virtax_page_mapped(struct page *page)
{
	return folio_mapped(page_folio(page));
}

/*
 * Whether a device may be reading into the page, or out of it. Asked once the
 * page is mapped nowhere: a pin taken through a mapping is seen by then.
 */
bool virtax_page_pinned(struct page *page)
{
	return folio_maybe_dma_pinned(page_folio(page));
}

/* Whether whoever asks, and has the page from the memory's own, has it alone. */
bool virtax_page_only_held(struct page *page)
{
	return page_ref_count(page) == 1;
}

/*
 * Both pages are copies of one page table, but for the marks each host's walkers
 * made in their own: accessed and dirty. An entry of `to` that is the same
 * otherwise takes the marks of `from`'s, in one step, since a walker here may be
 * marking it too. A page that is no table any more has no entry that differs so.
 */
void virtax_page_mark(struct page *to, struct page *from)
{
	const u64 marks = BIT_ULL(5) | BIT_ULL(6);
	atomic64_t *ours = kmap_local_page(to);
	const u64 *theirs = kmap_local_page(from);
	u32 at;

	for (at = 0; at < PAGE_SIZE / sizeof(u64); at++) {
		u64 entry = atomic64_read(&ours[at]);

		if (entry != theirs[at] && !((entry ^ theirs[at]) & ~marks))
			atomic64_or(theirs[at] & marks, &ours[at]);
	}
	kunmap_local(theirs);
	kunmap_local(ours);
}

struct page *virtax_zero_page(void)
{
	return virtax_zero;
}

#if VIRTAX_CAN_INSERT
vm_fault_t virtax_insert(struct vm_fault *vmf, struct page *page, bool write)
{
	return vmf_insert_page_mkwrite(vmf, page, write);
}
#else
vm_fault_t virtax_insert(struct vm_fault *vmf, struct page *page, bool write)
{
	return VM_FAULT_SIGBUS;
}
#endif

int virtax_page_from_user(struct page *page, u64 from)
{
	void *address = kmap_local_page(page);
	unsigned long left = copy_from_user(address, (const void __user *)(uintptr_t)from, PAGE_SIZE);

	kunmap_local(address);
	return left ? -EFAULT : 0;
}

int virtax_page_to_user(u64 to, struct page *page)
{
	void *address = kmap_local_page(page);
	unsigned long left = copy_to_user((void __user *)(uintptr_t)to, address, PAGE_SIZE);

	kunmap_local(address);
	return left ? -EFAULT : 0;
}

bool virtax_page_is_zero(struct page *page)
{
	void *address = kmap_local_page(page);
	bool zero = *(const u64 *)address == 0 && !memchr_inv(address, 0, PAGE_SIZE);

	kunmap_local(address);
	return zero;
}

bool virtax_page_is_same(struct page *one, struct page *other)
{
	void *ours = kmap_local_page(one);
	void *theirs = kmap_local_page(other);
	bool same = !memcmp(ours, theirs, PAGE_SIZE);

	kunmap_local(theirs);
	kunmap_local(ours);
	return same;
}

void virtax_resched(void)
{
	cond_resched();
}

bool virtax_insert_near(struct vm_fault *vmf, long offset, struct page *page)
{
	unsigned long address = vmf->address + offset * (long)PAGE_SIZE;

	return vm_insert_page(vmf->vma, address, page) == 0;
}

int virtax_pages_init(void)
{
	virtax_zero = virtax_page_new();
	return virtax_zero ? 0 : -ENOMEM;
}

void virtax_pages_exit(void)
{
	__free_page(virtax_zero);
}
