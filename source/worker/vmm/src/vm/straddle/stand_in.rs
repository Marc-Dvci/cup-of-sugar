//! What takes a processor's place on the server it does not run on.
//!
//! The processors of a machine interrupt each other all the time, and KVM
//! delivers those interrupts itself, inside one server: a processor lent to
//! another server would never hear of them. So its KVM processor stays where it
//! was, its interrupt controller as the machine left it, and runs this program
//! instead of the machine. It halts; an interrupt sent to the processor wakes it
//! and enters its own interrupt table, whose entry for the vector writes the
//! vector to a port. That leaves KVM_RUN, and the vmm sends the vector to the
//! server where the processor really runs. Nothing is changed in KVM, and what
//! sent the interrupt (a processor, a device's irqfd) cannot tell.
//!
//! The program lives in memory of its own, at an address the machine is never
//! told of.

use kvm_bindings::{
    KVM_MP_STATE_RUNNABLE, Msrs, kvm_mp_state, kvm_msr_entry, kvm_regs, kvm_segment,
    kvm_vcpu_events,
};
use kvm_ioctls::VcpuFd;

const PAGE: usize = 4096;
/// The flags of a processor that takes interrupts.
const INTERRUPTS_ON: u64 = 0x202;

/// Where each part of the program lies in its memory, which is also where the
/// program itself sees it: its page tables map the memory from address 0 on.
const TABLES: usize = 0;
const SEGMENTS: usize = 4 * PAGE;
const INTERRUPTS: usize = 5 * PAGE;
const CODE: usize = 6 * PAGE;
const STACKS: usize = 8 * PAGE;

/// The port the program writes a vector to.
pub const PORT: u16 = 0xed;
/// The vector of an NMI, which has no place in the interrupt controller.
pub const NMI: u8 = 2;
/// The vector that only wakes the stand-in itself, which no machine sends: it is an
/// exception's by its number, and Intel's and AMD's have none by it.
///
/// A processor that is held still while it waits for a page of its memory leaves its
/// KVM processor halted until that page has come, whatever runs there next: and the
/// page is forgotten as the machine's registers are taken out. KVM lets go of such a
/// halt for an interrupt the processor may take. So a stand-in begins with interrupts
/// on and this one sent to it, and stands in for nobody until it has told of it.
pub const WAKE: u8 = 31;
/// The first vector that is an interrupt's, and ended as one.
pub const FIRST: u8 = WAKE;

// The entry of each vector says its number, and an interrupt is then ended at the
// interrupt controller (x2APIC's EOI), so that the next of the same vector is
// delivered: one that came meanwhile was kept by the controller, none is lost.
core::arch::global_asm!(
    ".pushsection .rodata.virtax_stand_in, \"a\"",
    ".balign 16",
    ".global virtax_stand_in_begin",
    "virtax_stand_in_begin:",
    ".set vector, 0",
    ".rept 256",
    ".balign 16",
    "mov al, vector",
    "out {port}, al",
    ".if vector < {first}",
    "jmp 3f",
    ".else",
    "jmp 2f",
    ".endif",
    ".set vector, vector + 1",
    ".endr",
    ".balign 16",
    "2:",
    "mov ecx, 0x80b",
    "xor eax, eax",
    "xor edx, edx",
    "wrmsr",
    "3:",
    "iretq",
    ".balign 16",
    ".global virtax_stand_in_idle",
    "virtax_stand_in_idle:",
    "sti",
    "hlt",
    "jmp virtax_stand_in_idle",
    ".global virtax_stand_in_end",
    "virtax_stand_in_end:",
    ".popsection",
    port = const PORT,
    first = const FIRST,
);

unsafe extern "C" {
    static virtax_stand_in_begin: u8;
    static virtax_stand_in_idle: u8;
    static virtax_stand_in_end: u8;
}

/// The program as it was assembled, and where in it a processor starts.
fn program() -> (&'static [u8], usize) {
    let begin = &raw const virtax_stand_in_begin;
    let idle = (&raw const virtax_stand_in_idle).addr() - begin.addr();
    let length = (&raw const virtax_stand_in_end).addr() - begin.addr();
    // SAFETY: the bytes between the two labels are this program's own, read-only data.
    (unsafe { std::slice::from_raw_parts(begin, length) }, idle)
}

/// How much memory the program takes for a machine of at most `cpus`
/// processors: a stack each, and what they share.
pub fn size(cpus: u8) -> usize {
    STACKS + usize::from(cpus) * PAGE
}

/// Writes the program into `memory`, all zeros and [`size`] long, which the
/// machine will have at the address `at`.
pub fn write(memory: &mut [u8], at: u64) {
    let mut word = |offset: usize, value: u64| {
        memory[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    };
    const PRESENT_WRITABLE: u64 = 0b11;
    for level in 0..3 {
        let table = TABLES + level * PAGE;
        word(table, (at + (table + PAGE) as u64) | PRESENT_WRITABLE);
    }
    for page in 0..512 {
        word(
            TABLES + 3 * PAGE + page * 8,
            (at + (page * PAGE) as u64) | PRESENT_WRITABLE,
        );
    }
    for (index, segment) in [0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff]
        .into_iter()
        .enumerate()
    {
        word(SEGMENTS + index * 8, segment);
    }
    for vector in 0..256 {
        let entry = (CODE + vector * 16) as u64;
        const CODE_SELECTOR: u64 = 8;
        const PRESENT_INTERRUPT_GATE: u64 = 0x8e;
        word(
            INTERRUPTS + vector * 16,
            entry & 0xffff
                | CODE_SELECTOR << 16
                | PRESENT_INTERRUPT_GATE << 40
                | (entry >> 16 & 0xffff) << 48,
        );
        word(INTERRUPTS + vector * 16 + 8, entry >> 32);
    }
    let (code, _) = program();
    memory[CODE..CODE + code.len()].copy_from_slice(code);
}

/// The MSRs by which the machine had KVM write into its memory for this
/// processor (its clock, its stolen time, its asynchronous faults, its
/// interrupts' ends), and its timer: while the processor runs elsewhere, KVM
/// there does all of it, and KVM here must leave the memory alone.
const QUIET: [u32; 7] = [
    0x12,
    0x4b56_4d01,
    0x4b56_4d02,
    0x4b56_4d03,
    0x4b56_4d04,
    0x6e0,
    X2APIC_TASK_PRIORITY,
];
const X2APIC_TASK_PRIORITY: u32 = 0x808;

/// Has processor `id` run the program from now on, which [`write`] put at the
/// address `at`. Its interrupt controller is left as it is: what was sent to
/// the processor and not yet delivered is delivered to the program.
pub fn begin(vcpu: &VcpuFd, id: u8, at: u64) -> Result<(), kvm_ioctls::Error> {
    let quiet: Vec<_> = QUIET
        .into_iter()
        .map(|index| kvm_msr_entry {
            index,
            ..Default::default()
        })
        .collect();
    for entry in &quiet {
        let one = Msrs::from_entries(std::slice::from_ref(entry))
            .map_err(|_| kvm_ioctls::Error::new(libc::ENOMEM))?;
        vcpu.set_msrs(&one)?;
    }
    let mut sregs = vcpu.get_sregs()?;
    let code = kvm_segment {
        limit: u32::MAX,
        selector: 8,
        type_: 0b1011,
        present: 1,
        s: 1,
        l: 1,
        g: 1,
        ..Default::default()
    };
    let data = kvm_segment {
        selector: 16,
        type_: 0b0011,
        l: 0,
        db: 1,
        ..code
    };
    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = kvm_segment {
        limit: 0x67,
        type_: 0b1011,
        present: 1,
        ..Default::default()
    };
    sregs.ldt = kvm_segment {
        type_: 0b0010,
        present: 1,
        ..Default::default()
    };
    sregs.gdt.base = SEGMENTS as u64;
    sregs.gdt.limit = 3 * 8 - 1;
    sregs.idt.base = INTERRUPTS as u64;
    sregs.idt.limit = PAGE as u16 - 1;
    sregs.cr0 = 0x8005_0033;
    sregs.cr3 = at + TABLES as u64;
    sregs.cr4 = 0x20;
    sregs.cr8 = 0;
    sregs.efer = 0x500;
    sregs.interrupt_bitmap = [0; 4];
    vcpu.set_sregs(&sregs)?;
    let (_, idle) = program();
    let stack = (STACKS + (usize::from(id) + 1) * PAGE) as u64;
    vcpu.set_regs(&kvm_regs {
        rip: (CODE + idle) as u64,
        rsp: stack,
        rflags: INTERRUPTS_ON,
        ..Default::default()
    })?;
    vcpu.set_vcpu_events(&kvm_vcpu_events::default())?;
    vcpu.set_mp_state(kvm_mp_state {
        mp_state: KVM_MP_STATE_RUNNABLE,
    })
}

#[cfg(test)]
#[path = "stand_in_tests.rs"]
mod tests;
