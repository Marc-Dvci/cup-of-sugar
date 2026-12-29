//! The time stolen from a processor, as KVM tells the machine of it.
//!
//! A machine has KVM note in its memory how long each of its processors waited for one
//! of the server's (`MSR_KVM_STEAL_TIME`), and mark there one whose thread has just had to
//! make room for another. Linux goes by the mark: when it has processors forget what they
//! know of addresses, it interrupts none that is marked, and has KVM see to it instead.
//!
//! KVM may write the mark in the middle of its noting a page in the log of what a
//! processor writes ([`super::written`]). It then notes the mark's own page over that one:
//! a write is lost, and the log has a hole that KVM never gets past. (Linux after 7.0 has
//! its `kvm_dirty_ring_push` make room for no one until it is done.) So a processor is
//! lent without its record. Home takes the mark off as it hands the processor over, and
//! nobody writes there until it is back: it is interrupted like any other meanwhile. A
//! processor may ask for its record on the lending server too, where Linux was just
//! bringing it up: KVM there leaves that register to us. What the machine asked for goes
//! home with the processor's state.

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use kvm_bindings::{KVM_CAP_X86_USER_SPACE_MSR, KVM_MSR_EXIT_REASON_FILTER, kvm_enable_cap};
use kvm_ioctls::{MsrFilterDefaultAction, MsrFilterRange, MsrFilterRangeFlags, VmFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::proto::saved;

/// Where the machine has KVM keep a processor's record, and whether it does.
pub const RECORD: u32 = 0x4b56_4d03;
const ON: u64 = 1;
/// The bits of it that are the record's address, and how far in the mark is
/// (`struct kvm_steal_time`, `preempted`).
const ADDRESS: u64 = !0x3f;
const MARK: u64 = 16;

fn asked(saved: &saved::Processor) -> u64 {
    let record = saved.msrs.iter().find(|msr| msr.index == RECORD);
    record.map_or(0, |msr| msr.data)
}

/// Takes the mark off a processor's record, which KVM here writes no more.
pub fn unmark(saved: &saved::Processor, memory: &GuestMemoryMmap) -> anyhow::Result<()> {
    let record = asked(saved);
    if record & ON != 0 {
        memory
            .write_obj(0u8, GuestAddress((record & ADDRESS) + MARK))
            .map_err(|error| anyhow::anyhow!("a processor's stolen time is nowhere: {error}"))?;
    }
    Ok(())
}

/// Has KVM leave the register to us, whatever the machine's processors do with it.
pub fn hide(vm: &VmFd) -> anyhow::Result<()> {
    let mut ours = kvm_enable_cap {
        cap: KVM_CAP_X86_USER_SPACE_MSR,
        ..Default::default()
    };
    ours.args[0] = KVM_MSR_EXIT_REASON_FILTER.into();
    vm.enable_cap(&ours)
        .context("KVM leaves no register to us")?;
    let register = MsrFilterRange {
        flags: MsrFilterRangeFlags::READ | MsrFilterRangeFlags::WRITE,
        base: RECORD,
        msr_count: 1,
        bitmap: &[0],
    };
    vm.set_msr_filter(MsrFilterDefaultAction::ALLOW, &[register])
        .context("KVM does not leave a processor's stolen time to us")
}

/// What each processor that is lent here asked for, which KVM here is not told.
pub struct Untold(Vec<AtomicU64>);

impl Untold {
    pub fn new(count: u8) -> Self {
        Self((0..count).map(|_| AtomicU64::new(0)).collect())
    }

    /// Processor `id` comes here as `saved`.
    pub fn keep(&self, id: u8, saved: &saved::Processor) {
        self.0[usize::from(id)].store(asked(saved), Ordering::Relaxed);
    }

    /// Processor `id` asks for another here, if it `said` one: what it has asked for.
    pub fn said(&self, id: usize, said: Option<u64>) -> u64 {
        if let Some(said) = said {
            self.0[id].store(said, Ordering::Relaxed);
        }
        self.0[id].load(Ordering::Relaxed)
    }

    /// `saved` is what processor `id` is here: it says what the machine asked for.
    pub fn tell(&self, id: u8, saved: &mut saved::Processor) {
        for msr in saved.msrs.iter_mut().filter(|msr| msr.index == RECORD) {
            msr.data = self.said(id.into(), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn processor(record: u64) -> saved::Processor {
        saved::Processor {
            msrs: [(0x10, 7), (RECORD, record)]
                .map(|(index, data)| saved::Msr { index, data })
                .to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn a_processor_goes_home_with_the_record_it_came_with_or_asked_for_since() {
        let untold = Untold::new(3);
        untold.keep(2, &processor(0x4001));
        let told = |id| {
            let mut state = processor(0);
            untold.tell(id, &mut state);
            assert_eq!(state.msrs[0].data, 7, "nothing else changes");
            state.msrs[1].data
        };
        assert_eq!(told(2), 0x4001);
        assert_eq!(told(1), 0, "another's");
        assert_eq!(untold.said(2, Some(0x8001)), 0x8001);
        assert_eq!(untold.said(2, None), 0x8001);
        assert_eq!(told(2), 0x8001);
        untold.said(2, Some(0));
        assert_eq!(told(2), 0, "it wants none any more");
    }

    #[test]
    #[ignore = "needs /dev/kvm"]
    fn kvm_never_hears_where_a_processor_wants_its_record() {
        use kvm_ioctls::{Kvm, VcpuExit};
        // mov ecx, RECORD; mov eax, 0x4001; xor edx, edx; wrmsr; rdmsr; out 0x80, eax
        const CODE: [u8; 21] = [
            0x66, 0xb9, 0x03, 0x4d, 0x56, 0x4b, 0x66, 0xb8, 0x01, 0x40, 0, 0, 0x66, 0x31, 0xd2,
            0x0f, 0x30, 0x0f, 0x32, 0x66, 0xe7,
        ];
        let kvm = Kvm::new().unwrap();
        let vm = kvm.create_vm().unwrap();
        hide(&vm).unwrap();
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        memory.write_slice(&CODE, GuestAddress(0x1000)).unwrap();
        memory.write_obj(0x80u8, GuestAddress(0x1015)).unwrap();
        crate::vm::memory::register(&vm, &memory).unwrap();
        let mut vcpu = vm.create_vcpu(0).unwrap();
        let mut sregs = vcpu.get_sregs().unwrap();
        (sregs.cs.base, sregs.cs.selector) = (0, 0);
        vcpu.set_sregs(&sregs).unwrap();
        let mut regs = vcpu.get_regs().unwrap();
        (regs.rip, regs.rflags) = (0x1000, 2);
        vcpu.set_regs(&regs).unwrap();
        let untold = Untold::new(1);
        match vcpu.run().unwrap() {
            VcpuExit::X86Wrmsr(said) => {
                assert_eq!((said.index, said.data), (RECORD, 0x4001));
                untold.said(0, Some(said.data));
            }
            other => panic!("{other:?}"),
        }
        match vcpu.run().unwrap() {
            VcpuExit::X86Rdmsr(asked) => {
                assert_eq!(asked.index, RECORD);
                *asked.data = untold.said(0, None);
            }
            other => panic!("{other:?}"),
        }
        match vcpu.run().unwrap() {
            VcpuExit::IoOut(0x80, data) => assert_eq!(data, [0x01, 0x40, 0, 0]),
            other => panic!("{other:?}"),
        }
        let mut kept = kvm_bindings::Msrs::from_entries(&[kvm_bindings::kvm_msr_entry {
            index: RECORD,
            ..Default::default()
        }])
        .unwrap();
        assert_eq!(vcpu.get_msrs(&mut kept).unwrap(), 1);
        assert_eq!(kept.as_slice()[0].data, 0);
    }

    #[test]
    fn the_mark_alone_is_taken_off_and_only_of_a_record_that_is_kept() {
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let fill = || {
            memory
                .write_slice(&[0xff; 64], GuestAddress(0x4000))
                .unwrap()
        };
        let found = || {
            let mut bytes = [0; 64];
            memory.read_slice(&mut bytes, GuestAddress(0x4000)).unwrap();
            (0..64).filter(|at| bytes[*at] == 0).collect::<Vec<_>>()
        };
        fill();
        unmark(&processor(0x4000), &memory).unwrap();
        assert!(found().is_empty());
        unmark(&processor(0x4001), &memory).unwrap();
        assert_eq!(found(), [16]);
        assert!(unmark(&processor(0x20001), &memory).is_err());
    }
}
