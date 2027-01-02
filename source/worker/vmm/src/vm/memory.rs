use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;

use anyhow::Context;
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;
use vhost::VhostUserMemoryRegionInfo;
use virtax_host_module::{Memory, MemoryName};
use vm_memory::mmap::MmapRegion;
use vm_memory::{
    FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion,
    GuestRegionMmap,
};

use super::arch::{self, Stretch};
use super::virtio::mem::{BLOCK, Region};
use crate::assets::Mapping;

#[derive(Debug, Clone)]
pub enum Backing {
    Plain,
    Module(MemoryName),
    File(Arc<File>),
}

impl Backing {
    pub fn keeps_contents(&self) -> bool {
        match self {
            Self::Plain => false,
            Self::Module(_) | Self::File(_) => true,
        }
    }
}

pub fn plain(size: u64) -> anyhow::Result<File> {
    // SAFETY: the name is a valid C string and memfd_create takes no other pointer.
    let fd = unsafe { libc::memfd_create(c"virtax-memory".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("cannot make the machine's memory");
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(size)
        .context("cannot size the machine's memory")?;
    Ok(file)
}

const PAGE: u64 = 4096;

pub enum Giver {
    Punch(Arc<File>),
    Release(Arc<Memory>),
}

impl Giver {
    /// Seals the memory taken from the host module, so that nothing more is
    /// laid into it while the machine runs: returns once no write into it is
    /// in flight. Sealing again changes nothing; a memory not of the module
    /// has nothing to seal.
    pub fn seal(&self) -> anyhow::Result<()> {
        if let Self::Release(memory) = self {
            memory
                .seal()
                .context("the machine's memory cannot be sealed before it runs")?;
        }
        Ok(())
    }

    /// The host module's memory, when that is what the machine has.
    pub fn module(&self) -> Option<Arc<Memory>> {
        match self {
            Self::Punch(_) => None,
            Self::Release(memory) => Some(memory.clone()),
        }
    }

    /// Gives back the whole pages within `length` bytes at `offset`, rounded
    /// inward: a page the range covers only in part keeps its bytes. How
    /// many bytes were given back.
    pub fn give_back(&self, offset: u64, length: u64) -> u64 {
        match self {
            Self::Punch(file) => {
                let first = offset.div_ceil(PAGE) * PAGE;
                let end = offset.saturating_add(length) / PAGE * PAGE;
                if end <= first {
                    return 0;
                }
                let length = end - first;
                let (Ok(start), Ok(size)) = (i64::try_from(first), i64::try_from(length)) else {
                    return 0;
                };
                // SAFETY: fallocate takes an open descriptor and plain numbers.
                let done = unsafe {
                    libc::fallocate(
                        file.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        start,
                        size,
                    )
                };
                if done == 0 {
                    length
                } else {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "cannot give memory back to the host");
                    0
                }
            }
            Self::Release(memory) => {
                let first = offset.div_ceil(PAGE);
                let end = offset.saturating_add(length) / PAGE;
                if end <= first {
                    return 0;
                }
                match memory.release(first, end - first) {
                    Ok(pages) => pages * PAGE,
                    Err(error) => {
                        tracing::warn!(%error, "the host module cannot take memory back");
                        0
                    }
                }
            }
        }
    }
}

/// Takes the memory from the host module: open on a module of ABI 2 or
/// later, so that the worker may go on laying the machine's memory into it
/// with write() until the machine first runs ([`Giver::seal`]); plainly,
/// sealed at once, on a module of ABI 1.
fn module(name: &MemoryName, size: u64) -> anyhow::Result<(File, u64, Memory)> {
    let open = matches!(virtax_host_module::module_abi(), Ok(Some(abi)) if abi >= 2);
    let taken = match open {
        true => Memory::take_open(name),
        false => Memory::take(name),
    };
    let memory = taken
        .with_context(|| format!("cannot reach the host module for the memory {name}"))?
        .map_err(|missing| anyhow::anyhow!("the host module has no memory {}", missing.memory))?;
    anyhow::ensure!(
        memory.size().0 >= size,
        "the memory {name} holds {} bytes, less than the machine's {size}",
        memory.size().0
    );
    Ok((memory.file().try_clone()?, memory.size().0, memory))
}

/// The memory slots of the walkers' addresses begin here, past any others.
const WALKED_SLOTS: u32 = 400;
/// The bit that makes an address of the machine's memory its walkers': the same
/// as the host module's offset for them.
pub const WALKED_BIT: u32 = virtax_host_module::WALKED_AT.trailing_zeros();

/// The machine's memory mapped again, for its processors' page-table walkers.
///
/// A machine whose kernel takes `virtax.walk` (guest/linux/straddle) has its
/// processors come to its page tables by addresses with one more bit set. They
/// are given the same pages there by a mapping of their own, so that the host
/// module can tell a walker, which only marks a table's entries, from the
/// machine's programs. While the machine is all on one server the two are one.
pub struct Walked {
    mappings: Vec<(u64, *mut libc::c_void, usize)>,
}

// SAFETY: only KVM reaches the mappings, by their addresses.
unsafe impl Send for Walked {}
// SAFETY: as above.
unsafe impl Sync for Walked {}

impl Walked {
    /// Maps `memory` again; none when its file is not of a host module that gives
    /// the walkers' mapping, or this host's KVM has no such addresses.
    pub fn of(
        giver: &Giver,
        memory: &GuestMemoryMmap,
        address_bits: u32,
    ) -> anyhow::Result<Option<Self>> {
        let gives = matches!(virtax_host_module::module_abi(), Ok(Some(abi)) if abi >= 3);
        let Giver::Release(module) = giver else {
            return Ok(None);
        };
        if !gives || address_bits <= WALKED_BIT {
            return Ok(None);
        }
        let mut walked = Self {
            mappings: Vec::new(),
        };
        for region in memory.iter() {
            let offset = region.file_offset().map_or(0, FileOffset::start);
            let size = usize::try_from(region.len())?;
            // SAFETY: a new shared mapping of the memory's own file, unmapped when this is dropped.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_NORESERVE,
                    module.file().as_raw_fd(),
                    i64::try_from(virtax_host_module::WALKED_AT + offset)?,
                )
            };
            if address == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error())
                    .context("cannot map the machine's memory for its walkers");
            }
            walked.mappings.push((region.start_addr().0, address, size));
        }
        Ok(Some(walked))
    }

    pub fn register(&self, vm: &VmFd) -> anyhow::Result<()> {
        for (slot, (at, address, size)) in (WALKED_SLOTS..).zip(&self.mappings) {
            let entry = kvm_userspace_memory_region {
                slot,
                flags: 0,
                guest_phys_addr: at | 1 << WALKED_BIT,
                memory_size: *size as u64,
                userspace_addr: address.addr() as u64,
            };
            // SAFETY: the mapping lives as long as this, which the machine holds for as long as the VM exists.
            unsafe { vm.set_user_memory_region(entry) }?;
        }
        Ok(())
    }
}

impl Drop for Walked {
    fn drop(&mut self) {
        for (_, address, size) in &self.mappings {
            // SAFETY: the mappings made in of.
            unsafe { libc::munmap(*address, *size) };
        }
    }
}

pub struct Made {
    pub guest: GuestMemoryMmap,
    pub growth: Option<Region>,
    pub giver: Arc<Giver>,
}

pub fn make(backing: &Backing, size: u64, more: u64) -> anyhow::Result<Made> {
    let mut more = more;
    let whole = size + more;
    let (file, giver) = match backing {
        Backing::Plain => {
            let file = Arc::new(plain(whole)?);
            (file.clone(), Giver::Punch(file))
        }
        Backing::Module(name) => {
            let (file, held, memory) = module(name, size)?;
            more = more.min((held - size) / BLOCK * BLOCK);
            (Arc::new(file), Giver::Release(Arc::new(memory)))
        }
        Backing::File(file) => {
            let length = file.metadata()?.len();
            anyhow::ensure!(
                length >= whole,
                "the memory's file holds {length} bytes, less than the machine's {whole}"
            );
            (file.clone(), Giver::Punch(file.clone()))
        }
    };
    let giver = Arc::new(giver);
    let growth = (more > 0).then(|| Region {
        at: arch::growth(size),
        size: more,
        file: file.clone(),
        offset: size,
        giver: giver.clone(),
    });
    let stretches = arch::ram(size)
        .into_iter()
        .chain(growth.as_ref().map(|growth| Stretch {
            at: growth.at,
            size: growth.size,
            offset: growth.offset,
        }));
    let regions = stretches
        .map(|Stretch { at, size, offset }| {
            let mapping = MmapRegion::from_file(
                FileOffset::from_arc(file.clone(), offset),
                usize::try_from(size)?,
            )?;
            GuestRegionMmap::new(mapping, GuestAddress(at))
                .context("a stretch of memory does not fit its place")
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Made {
        guest: GuestMemoryMmap::from_regions(regions)?,
        growth,
        giver,
    })
}

pub fn register(vm: &VmFd, memory: &GuestMemoryMmap) -> anyhow::Result<()> {
    register_with(vm, memory, 0)
}

/// As [`register`], KVM logging each page of it that is written.
#[cfg(target_arch = "x86_64")]
pub fn register_logged(vm: &VmFd, memory: &GuestMemoryMmap) -> anyhow::Result<()> {
    register_with(vm, memory, kvm_bindings::KVM_MEM_LOG_DIRTY_PAGES)
}

fn register_with(vm: &VmFd, memory: &GuestMemoryMmap, flags: u32) -> anyhow::Result<()> {
    for (slot, region) in memory.iter().enumerate() {
        let entry = kvm_userspace_memory_region {
            slot: u32::try_from(slot)?,
            flags,
            guest_phys_addr: region.start_addr().0,
            memory_size: region.len(),
            userspace_addr: region.as_ptr().addr() as u64,
        };
        // SAFETY: the region is a live mapping of memory held by the machine for as long as the VM exists.
        unsafe { vm.set_user_memory_region(entry) }?;
    }
    Ok(())
}

pub struct Shown {
    _mapping: Arc<Mapping>,
}

pub fn show_readonly(
    vm: &VmFd,
    slot: u32,
    mapping: Arc<Mapping>,
    at: u64,
) -> anyhow::Result<Shown> {
    let entry = kvm_userspace_memory_region {
        slot,
        flags: kvm_bindings::KVM_MEM_READONLY,
        guest_phys_addr: at,
        memory_size: mapping.bytes(),
        userspace_addr: mapping.address().addr() as u64,
    };
    // SAFETY: the mapping is kept in Shown, which the machine holds for as long as the VM exists.
    unsafe { vm.set_user_memory_region(entry) }?;
    Ok(Shown { _mapping: mapping })
}

pub fn shared(memory: &GuestMemoryMmap) -> Vec<VhostUserMemoryRegionInfo> {
    memory
        .iter()
        .filter_map(|region| {
            let file = region.file_offset()?;
            Some(VhostUserMemoryRegionInfo {
                guest_phys_addr: region.start_addr().0,
                memory_size: region.len(),
                userspace_addr: region.as_ptr().addr() as u64,
                mmap_offset: file.start(),
                mmap_handle: file.file().as_raw_fd(),
            })
        })
        .collect()
}
