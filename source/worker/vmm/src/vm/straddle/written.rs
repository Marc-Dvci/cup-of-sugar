//! Which pages of the machine's memory the processors here write, as KVM logs them
//! (its dirty rings).
//!
//! A settlement has every page a borrowed processor changed since the last. To
//! protect them all each time, and take a fault at the first write to each, costs a
//! program that goes through much memory more than its work does. KVM keeps a log for
//! each processor instead, which the processor itself writes where it can (Intel's
//! page-modification logging): nothing stops for it. The logs are taken while the
//! processors are held still, and begin anew then: each by the processor's own thread, so
//! that many take no longer than one, and in the order of the pages. KVM begins an entry
//! anew for 64 pages that follow each other at once, and looks up each that stands alone.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use kvm_bindings::{
    KVM_CAP_DIRTY_LOG_RING, KVM_CAP_DIRTY_LOG_RING_ACQ_REL, kvm_dirty_gfn, kvm_enable_cap,
};
use kvm_ioctls::{VcpuFd, VmFd};
use vm_memory::{FileOffset, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

use crate::vm::bus::lock;

/// The most pages one log holds: a processor that wrote so many waits for a settlement.
const MOST: u32 = 1 << 16;
/// KVM_DIRTY_LOG_PAGE_OFFSET: where a processor's log is in what its descriptor maps.
const LOG_AT: libc::off_t = 64 * 4096;
/// KVM_DIRTY_GFN_F_DIRTY, and KVM_DIRTY_GFN_F_RESET.
const LOGGED: u32 = 1;
const TAKEN: u32 = 2;
/// KVM_RESET_DIRTY_RINGS: _IO(KVMIO, 0xc7).
const RESET: libc::c_ulong = 0xaec7;
const PAGE: u64 = 4096;
/// Where an entry that was taken has its slot: above any page's number in one.
const SLOT_AT: u32 = 40;

/// Has KVM log what the machine's processors write, of which there are none yet: true
/// if it can. The memory's slots say themselves that they are logged.
pub fn turn_on(vm: &VmFd) -> bool {
    [KVM_CAP_DIRTY_LOG_RING_ACQ_REL, KVM_CAP_DIRTY_LOG_RING]
        .into_iter()
        .any(|cap| {
            let bytes = MOST as usize * size_of::<kvm_dirty_gfn>();
            let mut wanted = kvm_enable_cap {
                cap,
                ..Default::default()
            };
            wanted.args[0] = bytes as u64;
            vm.enable_cap(&wanted).is_ok()
        })
}

struct Log {
    entries: *mut kvm_dirty_gfn,
    /// Which entry comes next, counted on without end.
    next: Mutex<u32>,
    /// What was taken of it and is not told yet.
    taken: Mutex<Vec<u64>>,
}

// SAFETY: the mapping is KVM's log of one processor, read under `next`'s lock.
unsafe impl Send for Log {}
// SAFETY: as above.
unsafe impl Sync for Log {}

impl Log {
    const BYTES: usize = MOST as usize * size_of::<kvm_dirty_gfn>();

    fn of(vcpu: &VcpuFd) -> anyhow::Result<Self> {
        // SAFETY: a new shared mapping of the processor's own log, unmapped when this is dropped.
        let entries = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Self::BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                vcpu.as_raw_fd(),
                LOG_AT,
            )
        };
        if entries == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error())
                .context("cannot map the log of what a processor writes");
        }
        Ok(Self {
            entries: entries.cast(),
            next: Mutex::new(0),
            taken: Mutex::default(),
        })
    }

    fn flags(&self, at: u32) -> &AtomicU32 {
        // SAFETY: the entry is within the mapping, which lives as long as this, and both
        // sides reach its flags, a u32, as an atomic.
        unsafe { AtomicU32::from_ptr(&raw mut (*self.entries.add((at % MOST) as usize)).flags) }
    }

    /// Takes all there is, of a processor that does not run: adds each entry to `taken`, its
    /// slot above its page, and leaves them to KVM in that order. KVM fills the log in
    /// order: an entry it left out was another's that is lost.
    fn take(&self) -> anyhow::Result<()> {
        let mut next = lock(&self.next);
        let mut taken = lock(&self.taken);
        let (first, had) = (*next, taken.len());
        let mut at = first;
        while self.flags(at).load(Ordering::Acquire) & LOGGED != 0 {
            // SAFETY: the entry is within the mapping, KVM filled it before it set its flags,
            // and leaves it alone from then until it is said to be taken.
            let (slot, offset) = unsafe {
                let entry = self.entries.add((at % MOST) as usize);
                ((*entry).slot, (*entry).offset)
            };
            taken.push(u64::from(slot) << SLOT_AT | offset);
            at = at.wrapping_add(1);
        }
        let after = self.flags(at.wrapping_add(1)).load(Ordering::Acquire);
        anyhow::ensure!(
            after & LOGGED == 0,
            "KVM's log of what a processor writes has a hole"
        );
        taken[had..].sort_unstable();
        for (at, page) in (0..).map(|by| first.wrapping_add(by)).zip(&taken[had..]) {
            // SAFETY: as above: until its flags say that it is taken, the entry is this side's.
            unsafe {
                let entry = self.entries.add((at % MOST) as usize);
                (*entry).slot = u32::try_from(page >> SLOT_AT).unwrap_or(u32::MAX);
                (*entry).offset = page & ((1 << SLOT_AT) - 1);
            }
            self.flags(at).store(TAKEN, Ordering::Release);
        }
        *next = at;
        Ok(())
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        // SAFETY: the mapping made in of.
        unsafe { libc::munmap(self.entries.cast(), Self::BYTES) };
    }
}

pub struct Written {
    vm: Arc<VmFd>,
    logs: Vec<Log>,
    /// For each slot of the machine's memory, which of the memory's pages is its first.
    firsts: Vec<u64>,
}

impl Written {
    /// The logs of a machine they were turned on for before it had processors.
    pub fn of(vm: &Arc<VmFd>, vcpus: &[VcpuFd], memory: &GuestMemoryMmap) -> anyhow::Result<Self> {
        Ok(Self {
            vm: vm.clone(),
            logs: vcpus.iter().map(Log::of).collect::<anyhow::Result<_>>()?,
            firsts: memory
                .iter()
                .map(|region| region.file_offset().map_or(0, FileOffset::start) / PAGE)
                .collect(),
        })
    }

    /// Takes the log of processor `id`, which does not run.
    pub fn take_of(&self, id: usize) -> anyhow::Result<()> {
        self.logs.get(id).map_or(Ok(()), Log::take)
    }

    /// Adds to `pages` the number of each page written since this was last asked, none
    /// of the machine's processors running: one that several wrote is there for each,
    /// and those of one processor are in order.
    pub fn take(&self, pages: &mut Vec<u64>) -> anyhow::Result<()> {
        let mut taken: u64 = 0;
        for log in &self.logs {
            // What its own thread did not take.
            log.take()?;
            let mut had = lock(&log.taken);
            taken += had.len() as u64;
            pages.extend(had.drain(..).filter_map(|entry| {
                let first = self.firsts.get((entry >> SLOT_AT) as usize & 0xffff)?;
                Some(first + (entry & ((1 << SLOT_AT) - 1)))
            }));
        }
        // A page whose entry KVM has not begun anew is not logged when it is written next.
        // It says how many it has, and a signal has it stop before the last.
        while taken != 0 {
            // SAFETY: the ioctl takes no argument, on the machine's own descriptor.
            let anew = unsafe { libc::ioctl(self.vm.as_raw_fd(), RESET, 0) };
            match u64::try_from(anew) {
                Ok(anew) if anew != 0 => taken = taken.saturating_sub(anew),
                Ok(_) => anyhow::bail!("KVM leaves {taken} entries of its logs as they are"),
                Err(_) => {
                    return Err(std::io::Error::last_os_error())
                        .context("KVM does not begin its logs of what is written anew");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log that this fills as KVM would.
    fn log(first: u32) -> Log {
        // SAFETY: a fresh anonymous mapping as large as a log, unmapped when that is dropped.
        let entries = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Log::BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(entries, libc::MAP_FAILED);
        Log {
            entries: entries.cast(),
            next: Mutex::new(first),
            taken: Mutex::default(),
        }
    }

    fn write(log: &Log, at: u32, offset: u64) {
        // SAFETY: the entry is within the mapping, which only this test has.
        unsafe {
            let entry = log.entries.add((at % MOST) as usize);
            (*entry).slot = 1;
            (*entry).offset = offset;
        }
        log.flags(at).store(LOGGED, Ordering::Release);
    }

    fn taken(log: &Log) -> anyhow::Result<Vec<u64>> {
        log.take()?;
        Ok(lock(&log.taken)
            .drain(..)
            .map(|entry| {
                assert_eq!(entry >> SLOT_AT, 1);
                entry & ((1 << SLOT_AT) - 1)
            })
            .collect())
    }

    #[test]
    fn a_log_is_taken_past_its_end_and_each_entry_once() {
        let first = u32::MAX - 2;
        let log = log(first);
        for more in 0..5 {
            write(&log, first.wrapping_add(more), more.into());
        }
        assert_eq!(taken(&log).unwrap(), [0, 1, 2, 3, 4]);
        assert!(taken(&log).unwrap().is_empty());
        write(&log, first.wrapping_add(5), 9);
        assert_eq!(taken(&log).unwrap(), [9]);
    }

    /// KVM begins them anew in the order they are left in: 64 that follow each other at once.
    #[test]
    fn what_is_taken_is_left_to_kvm_in_the_order_of_the_pages() {
        let first = u32::MAX - 1;
        let log = log(first);
        for (more, offset) in [(0, 70), (1, 3), (2, 1 << 30), (3, 3), (4, 0)] {
            write(&log, first.wrapping_add(more), offset);
        }
        assert_eq!(taken(&log).unwrap(), [0, 3, 3, 70, 1 << 30]);
        for (more, offset) in [(0, 0), (1, 3), (2, 3), (3, 70), (4, 1 << 30)] {
            let at = first.wrapping_add(more);
            // SAFETY: the entry is within the mapping, which only this test has.
            let (slot, left) = unsafe {
                let entry = log.entries.add((at % MOST) as usize);
                ((*entry).slot, (*entry).offset)
            };
            assert_eq!((slot, left), (1, offset));
            assert_eq!(log.flags(at).load(Ordering::Acquire), TAKEN);
        }
    }

    /// As KVM leaves it when it notes a page in the middle of noting another.
    #[test]
    fn a_log_with_a_hole_is_not_taken_for_whole() {
        let log = log(0);
        write(&log, 0, 7);
        write(&log, 2, 8);
        assert!(taken(&log).is_err());
    }
}
