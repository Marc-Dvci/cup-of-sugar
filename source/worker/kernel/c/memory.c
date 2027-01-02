#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/uaccess.h>

#include "abi.h"
#include "virtax.h"

static DEFINE_MUTEX(virtax_taking);

/*
 * What a file of the memory device has taken: the memory, and whether the
 * take is still open, so that write() may lay into its regions.
 */
struct virtax_taken {
	void *memory;
	bool open;
	/* While the memory lies on other hosts too, its link to each. */
	void *across[VIRTAX_MOST_LENDERS];
};

void *virtax_taken_memory(struct file *file)
{
	struct virtax_taken *taken = smp_load_acquire(&file->private_data);

	return taken ? taken->memory : NULL;
}

static long virtax_memory_release_pages(struct file *file, unsigned long argument)
{
	struct virtax_release release;

	if (copy_from_user(&release, (void __user *)argument, sizeof(release)))
		return -EFAULT;
	if (!virtax_taken_memory(file))
		return -EINVAL;
	if (release.first + release.count < release.first)
		return -EINVAL;
	release.released = virtax_release(virtax_taken_memory(file), release.first, release.count);
	return copy_to_user((void __user *)argument, &release, sizeof(release)) ? -EFAULT : 0;
}

/*
 * Seals an open take: from then on write() refuses the memory's regions.
 * Returns once no write() into them is in flight, so that a vmm that runs
 * the machine after this never sees a page replaced under it: 0 when this
 * call sealed it, 1 when the take was sealed already (a plain take, or one
 * sealed before).
 */
static long virtax_memory_seal(struct file *file)
{
	struct virtax_taken *taken;
	bool already;

	mutex_lock(&virtax_taking);
	taken = file->private_data;
	if (!taken) {
		mutex_unlock(&virtax_taking);
		return -EINVAL;
	}
	already = !taken->open;
	if (taken->open) {
		virtax_memory_sealed(taken->memory);
		taken->open = false;
	}
	mutex_unlock(&virtax_taking);
	virtax_memory_laid(taken->memory);
	return already ? 1 : 0;
}

/*
 * A memory is made to lie on another host, and gathered from it, by one call at a time:
 * what a call takes out of `across` it has alone.
 */
static long virtax_memory_across(struct file *file, unsigned long argument)
{
	struct virtax_taken *taken = smp_load_acquire(&file->private_data);
	struct virtax_across across;
	void *made = NULL;
	long error;

	if (!taken)
		return -EINVAL;
	if (copy_from_user(&across, (void __user *)argument, sizeof(across)))
		return -EFAULT;
	if (across.lender >= VIRTAX_MOST_LENDERS || (!across.home && across.lender))
		return -EINVAL;
	mutex_lock(&virtax_taking);
	error = taken->across[across.lender] ? -EBUSY : 0;
	mutex_unlock(&virtax_taking);
	if (error)
		return error;
	error = virtax_straddle_across(taken->memory, &across, &made);
	if (error)
		return error;
	mutex_lock(&virtax_taking);
	if (!taken->across[across.lender]) {
		taken->across[across.lender] = made;
		made = NULL;
	}
	mutex_unlock(&virtax_taking);
	/* Another call was quicker: this host has had nothing of the memory yet. */
	if (made)
		virtax_straddle_abandon(taken->memory, made);
	return made ? -EBUSY : 0;
}

static long virtax_memory_gather(struct file *file, unsigned long argument)
{
	struct virtax_taken *taken = smp_load_acquire(&file->private_data);
	struct virtax_gather gather;
	void *across;
	long error;

	if (!taken)
		return -EINVAL;
	if (copy_from_user(&gather, (void __user *)argument, sizeof(gather)))
		return -EFAULT;
	if (gather.lender >= VIRTAX_MOST_LENDERS)
		return -EINVAL;
	mutex_lock(&virtax_taking);
	across = taken->across[gather.lender];
	taken->across[gather.lender] = NULL;
	mutex_unlock(&virtax_taking);
	if (!across)
		return -EINVAL;
	error = virtax_straddle_gather(taken->memory, across, &gather.missing);
	if (error) {
		mutex_lock(&virtax_taking);
		taken->across[gather.lender] = across;
		mutex_unlock(&virtax_taking);
		return error;
	}
	return copy_to_user((void __user *)argument, &gather, sizeof(gather)) ? -EFAULT : 0;
}

static long virtax_memory_crossings(struct file *file, unsigned long argument)
{
	struct virtax_taken *taken = smp_load_acquire(&file->private_data);
	struct virtax_crossings crossings;

	if (!taken)
		return -EINVAL;
	if (copy_from_user(&crossings, (void __user *)argument, sizeof(crossings)))
		return -EFAULT;
	if (crossings.lender >= VIRTAX_MOST_LENDERS)
		return -EINVAL;
	mutex_lock(&virtax_taking);
	if (!taken->across[crossings.lender]) {
		mutex_unlock(&virtax_taking);
		return -EINVAL;
	}
	virtax_straddle_tell(taken->across[crossings.lender], &crossings);
	mutex_unlock(&virtax_taking);
	return copy_to_user((void __user *)argument, &crossings, sizeof(crossings)) ? -EFAULT : 0;
}

/*
 * The link of a memory to another host it lies on, held for a call that may wait: a
 * gather meanwhile lets the link go, and the call hears that it is broken.
 */
static void *virtax_memory_link(struct file *file, u64 lender)
{
	struct virtax_taken *taken = smp_load_acquire(&file->private_data);
	void *across = NULL;

	if (!taken || lender >= VIRTAX_MOST_LENDERS)
		return NULL;
	mutex_lock(&virtax_taking);
	if (taken->across[lender]) {
		across = taken->across[lender];
		virtax_straddle_hold(across);
	}
	mutex_unlock(&virtax_taking);
	return across;
}

static long virtax_memory_settling(struct file *file, unsigned int command, unsigned long argument)
{
	void __user *user = (void __user *)argument;
	struct virtax_settle settle;
	struct virtax_told told = {};
	void *across;
	long error = 0;

	/* Only home has more than one. */
	if (command == VIRTAX_MEMORY_TOLD && copy_from_user(&told, user, sizeof(told)))
		return -EFAULT;
	across = virtax_memory_link(file, told.lender);
	if (!across)
		return -EINVAL;
	switch (command) {
	case VIRTAX_MEMORY_SETTLE:
		error = copy_from_user(&settle, user, sizeof(settle)) ? -EFAULT : 0;
		if (!error)
			error = virtax_straddle_settle(virtax_taken_memory(file), across, &settle);
		if (!error && copy_to_user(user, &settle, sizeof(settle)))
			error = -EFAULT;
		break;
	case VIRTAX_MEMORY_TOLD:
		error = virtax_straddle_told(across, &told);
		if ((!error || error == -ENOSPC) && copy_to_user(user, &told, sizeof(told)))
			error = -EFAULT;
		break;
	case VIRTAX_MEMORY_WANTED:
		error = virtax_straddle_wanted(across);
		break;
	default:
		virtax_straddle_want(across);
	}
	virtax_straddle_put(across);
	return error;
}

static long virtax_memory_unlocked_ioctl(struct file *file, unsigned int command, unsigned long argument)
{
	struct virtax_taken *taken;
	struct virtax_take take;
	void *inode;
	void *memory;

	if (command == VIRTAX_MEMORY_RELEASE)
		return virtax_memory_release_pages(file, argument);
	if (command == VIRTAX_MEMORY_SEAL)
		return virtax_memory_seal(file);
	if (command == VIRTAX_MEMORY_ACROSS)
		return virtax_memory_across(file, argument);
	if (command == VIRTAX_MEMORY_GATHER)
		return virtax_memory_gather(file, argument);
	if (command == VIRTAX_MEMORY_CROSSINGS)
		return virtax_memory_crossings(file, argument);
	if (command == VIRTAX_MEMORY_SETTLE || command == VIRTAX_MEMORY_TOLD || command == VIRTAX_MEMORY_WANTED ||
	    command == VIRTAX_MEMORY_WANT)
		return virtax_memory_settling(file, command, argument);
	if (command != VIRTAX_MEMORY_TAKE)
		return -ENOTTY;
	if (copy_from_user(&take, (void __user *)argument, sizeof(take)))
		return -EFAULT;
	if (take.mode & ~VIRTAX_TAKE_OPEN)
		return -EINVAL;
	if (READ_ONCE(file->private_data))
		return -EBUSY;
	taken = kmalloc(sizeof(*taken), GFP_KERNEL);
	if (!taken)
		return -ENOMEM;
	taken->open = take.mode & VIRTAX_TAKE_OPEN;
	memset(taken->across, 0, sizeof(taken->across));
	memory = virtax_memory_take(take.memory, &take.size, &inode, taken->open);
	taken->memory = memory;
	if (memory) {
		/*
		 * The file's mapping is the memory's before the file says it is
		 * taken: mmap reads private_data with acquire and then links the
		 * VMA to f_mapping, so a mapping made at once is always the
		 * memory's, which written, freeze, release and eviction reach.
		 */
		mutex_lock(&virtax_taking);
		if (file->private_data) {
			mutex_unlock(&virtax_taking);
			virtax_memory_give(memory, taken->open);
			kfree(taken);
			return -EBUSY;
		}
		file->f_mapping = ((struct inode *)inode)->i_mapping;
		smp_store_release(&file->private_data, taken);
		mutex_unlock(&virtax_taking);
		take.failure = 0;
	} else {
		kfree(taken);
		take.failure = VIRTAX_NO_SUCH_MEMORY;
	}
	return copy_to_user((void __user *)argument, &take, sizeof(take)) ? -EFAULT : 0;
}

static int virtax_memory_mmap(struct file *file, struct vm_area_struct *vma)
{
	if (!virtax_taken_memory(file) || !(vma->vm_flags & VM_SHARED))
		return -EINVAL;
	/*
	 * VM_MIXEDMAP lets a fault map a run's neighbours with vm_insert_page;
	 * it also has fork() copy every PTE of the mapping into the child,
	 * under the parent's mmap lock held for writing (12 ms a GiB mapped).
	 * A child (a vmm or a helper the worker starts) never uses its parent's
	 * mapping of a machine's memory: VM_DONTCOPY leaves it out of the child.
	 */
	vm_flags_set(vma, VM_DONTEXPAND | VM_MIXEDMAP | VM_DONTCOPY);
	if (vma->vm_pgoff >= VIRTAX_WALKED_AT >> PAGE_SHIFT)
		virtax_memory_walked(virtax_taken_memory(file));
	vma->vm_ops = &virtax_memory_vm_operations;
	return 0;
}

static int virtax_memory_open(struct inode *inode, struct file *file)
{
	file->private_data = NULL;
	return 0;
}

static int virtax_memory_release(struct inode *inode, struct file *file)
{
	struct virtax_taken *taken = file->private_data;
	u32 at;

	if (taken) {
		for (at = 0; at < VIRTAX_MOST_LENDERS; at++)
			if (taken->across[at])
				virtax_straddle_abandon(taken->memory, taken->across[at]);
		virtax_memory_give(taken->memory, taken->open);
		kfree(taken);
	}
	return 0;
}

static const struct file_operations virtax_memory_operations = {
	.owner = THIS_MODULE,
	.open = virtax_memory_open,
	.release = virtax_memory_release,
	.unlocked_ioctl = virtax_memory_unlocked_ioctl,
	.mmap = virtax_memory_mmap,
};

struct miscdevice virtax_memory_device = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "virtax-memory",
	.fops = &virtax_memory_operations,
	.mode = 0600,
};
