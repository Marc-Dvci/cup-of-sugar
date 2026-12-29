//! The stand-in on real KVM: what is sent to a processor that is not there is
//! caught, all of it, and nothing twice.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kvm_bindings::{kvm_msi, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};

use super::*;

/// Where the program is put: above what a machine of the tests has.
const AT: u64 = 1 << 40;

/// Memory shared by the test and its machine.
struct Memory {
    address: *mut u8,
    size: usize,
}

// SAFETY: the mapping is only reached through atomics or while no processor runs.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    fn new(size: usize) -> Self {
        // SAFETY: a fresh anonymous mapping, unmapped when this is dropped.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        Self {
            address: address.cast(),
            size,
        }
    }

    #[expect(clippy::mut_from_ref, reason = "the machine does not run yet")]
    fn bytes(&self) -> &mut [u8] {
        // SAFETY: the mapping is this long and no processor runs while it is written.
        unsafe { std::slice::from_raw_parts_mut(self.address, self.size) }
    }

    fn word(&self, offset: usize) -> &AtomicU64 {
        assert!(offset + 8 <= self.size && offset.is_multiple_of(8));
        // SAFETY: the word lies in the mapping and is aligned.
        unsafe { AtomicU64::from_ptr(self.address.add(offset).cast()) }
    }

    fn give(&self, vm: &VmFd, slot: u32, at: u64) {
        let region = kvm_userspace_memory_region {
            slot,
            guest_phys_addr: at,
            memory_size: self.size as u64,
            userspace_addr: self.address.addr() as u64,
            flags: 0,
        };
        // SAFETY: the mapping outlives the VM in every test.
        unsafe { vm.set_user_memory_region(region) }.expect("KVM takes the memory");
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new.
        unsafe { libc::munmap(self.address.cast(), self.size) };
    }
}

fn machine(cpus: u8) -> (VmFd, Vec<VcpuFd>, Memory) {
    let kvm = Kvm::new().expect("KVM");
    let vm = kvm.create_vm().expect("a VM");
    vm.set_tss_address(0xfffb_d000).expect("a TSS");
    vm.create_irq_chip().expect("interrupt controllers");
    let memory = Memory::new(size(cpus));
    write(memory.bytes(), AT);
    memory.give(&vm, 0, AT);
    let cpuid = kvm
        .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
        .expect("a CPUID");
    let vcpus = (0..cpus)
        .map(|id| {
            let vcpu = vm.create_vcpu(u64::from(id)).expect("a processor");
            let mut own = cpuid.clone();
            for entry in own.as_mut_slice() {
                match entry.function {
                    1 => entry.ebx = entry.ebx & 0x00ff_ffff | u32::from(id) << 24,
                    0xb | 0x1f => entry.edx = u32::from(id),
                    _ => {}
                }
            }
            vcpu.set_cpuid2(&own).expect("KVM takes the CPUID");
            let mut sregs = vcpu.get_sregs().expect("special registers");
            sregs.apic_base |= 0b11 << 10;
            vcpu.set_sregs(&sregs).expect("an x2APIC");
            let on = Msrs::from_entries(&[kvm_msr_entry {
                index: 0x80f,
                data: 0x1ff,
                ..Default::default()
            }])
            .expect("one MSR");
            assert_eq!(vcpu.set_msrs(&on).expect("the controller is on"), 1);
            vcpu
        })
        .collect();
    (vm, vcpus, memory)
}

fn send(vm: &VmFd, id: u8, data: u32) {
    let sent = vm
        .signal_msi(kvm_msi {
            address_lo: 0xfee0_0000 | u32::from(id) << 12,
            data,
            ..Default::default()
        })
        .expect("KVM takes the interrupt");
    assert_eq!(sent, 1, "the interrupt {data:#x} reaches the controller");
}

fn caught(vcpu: &mut VcpuFd) -> u8 {
    match vcpu.run().expect("the processor runs") {
        VcpuExit::IoOut(PORT, &[vector]) => vector,
        other => panic!("the program leaves by its port alone: {other:?}"),
    }
}

#[test]
fn the_program_is_as_long_as_its_place() {
    let (code, idle) = program();
    assert!(code.len() <= STACKS - CODE);
    assert_eq!(&code[..4], [0xb0, 0, 0xe6, 0xed], "vector 0's entry");
    assert_eq!(&code[255 * 16..][..4], [0xb0, 255, 0xe6, 0xed]);
    assert_eq!(&code[idle..][..2], [0xfb, 0xf4], "sti, then hlt");
}

/// Every vector, one at a time and then all at once: each is caught once, and
/// those that wait together come highest first, as the controller orders them.
#[test]
#[ignore = "needs /dev/kvm"]
fn on_kvm_every_vector_is_caught_once() {
    let (vm, mut vcpus, _memory) = machine(2);
    begin(&vcpus[1], 1, AT).expect("the program is set");
    for vector in FIRST..=u8::MAX {
        send(&vm, 1, u32::from(vector));
        assert_eq!(caught(&mut vcpus[1]), vector);
    }
    for vector in FIRST..=u8::MAX {
        send(&vm, 1, u32::from(vector));
    }
    let every: Vec<u8> = (FIRST..=u8::MAX).map(|_| caught(&mut vcpus[1])).collect();
    assert!(every.iter().rev().copied().eq(FIRST..=u8::MAX), "{every:?}");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn on_kvm_an_nmi_is_caught_and_the_next_one_too() {
    let (vm, mut vcpus, _memory) = machine(2);
    begin(&vcpus[1], 1, AT).expect("the program is set");
    for _ in 0..3 {
        send(&vm, 1, 0b100 << 8);
        assert_eq!(caught(&mut vcpus[1]), NMI);
    }
}

/// What was sent to the processor before the program took its place is not lost.
#[test]
#[ignore = "needs /dev/kvm"]
fn on_kvm_what_waited_before_the_program_began_is_caught() {
    let (vm, mut vcpus, _memory) = machine(2);
    for vector in [0x31, 0xef, 0xfb] {
        send(&vm, 1, vector);
    }
    begin(&vcpus[1], 1, AT).expect("the program is set");
    let first: Vec<u8> = (0..3).map(|_| caught(&mut vcpus[1])).collect();
    assert_eq!(first, [0xfb, 0xef, 0x31]);
}

core::arch::global_asm!(
    ".pushsection .rodata.virtax_sender, \"a\"",
    ".global virtax_sender_begin",
    "virtax_sender_begin:",
    // rbx: the count of those caught. r8: how many to send. r9: how many were.
    "2:",
    "mov rax, r9",
    "xor edx, edx",
    "mov r10d, 224",
    "div r10",
    "lea eax, [rdx + 32]",
    "mov edx, 1",
    "mov ecx, 0x830",
    "wrmsr",
    "inc r9",
    "3:",
    "pause",
    "cmp [rbx], r9",
    "jb 3b",
    "cmp r9, r8",
    "jb 2b",
    "out 0xee, al",
    ".global virtax_sender_end",
    "virtax_sender_end:",
    ".popsection",
);

unsafe extern "C" {
    static virtax_sender_begin: u8;
    static virtax_sender_end: u8;
}

/// A processor of the machine interrupts one that is not there, as Linux does,
/// each time waiting for it to have been seen: how long that takes, there and
/// back, on one server.
#[test]
#[ignore = "needs /dev/kvm"]
fn on_kvm_a_processor_interrupts_one_that_is_not_there() {
    const ROUNDS: u64 = 20_000;
    let (_vm, mut vcpus, memory) = machine(3);
    // Processor 0 runs the sender on the program's own tables, from processor
    // 2's stack, which no one uses.
    let place = STACKS + 2 * PAGE;
    let counter = place + PAGE - 8;
    let begin_at = &raw const virtax_sender_begin;
    let length = (&raw const virtax_sender_end).addr() - begin_at.addr();
    // SAFETY: the bytes between the labels are this test's own.
    let code = unsafe { std::slice::from_raw_parts(begin_at, length) };
    memory.bytes()[place..place + length].copy_from_slice(code);
    let mut one = vcpus.remove(1);
    let mut zero = vcpus.remove(0);
    begin(&zero, 0, AT).expect("its tables");
    begin(&one, 1, AT).expect("the program is set");
    let mut regs = zero.get_regs().expect("registers");
    regs.rip = place as u64;
    regs.rbx = counter as u64;
    regs.r8 = ROUNDS;
    zero.set_regs(&regs).expect("the sender is set");

    let done = AtomicBool::new(false);
    let started = Instant::now();
    std::thread::scope(|scope| {
        let catching = scope.spawn(|| {
            for round in 0..ROUNDS {
                let vector = caught(&mut one);
                assert_eq!(u64::from(vector), 32 + round % 224, "round {round}");
                memory.word(counter).store(round + 1, Ordering::SeqCst);
            }
        });
        match zero.run().expect("the sender runs") {
            VcpuExit::IoOut(0xee, _) => done.store(true, Ordering::SeqCst),
            other => panic!("{other:?}"),
        }
        catching.join().expect("every interrupt is caught");
    });
    assert!(done.load(Ordering::SeqCst));
    let each = started.elapsed() / u32::try_from(ROUNDS).expect("it fits");
    println!(
        "virtax-try: {ROUNDS} interrupts to a processor that is not there, {each:?} each, there and back"
    );
    assert!(each < Duration::from_millis(1));
}
