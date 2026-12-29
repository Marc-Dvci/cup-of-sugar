//! Handing a processor from one server's KVM to another's.
//!
//! A processor moves alone, while the others run and keep interrupting it. Its
//! interrupt controller can't be read here and set there as a live move does,
//! with every sender held still: an interrupt that comes between the read and
//! the set would be lost. So the controllers never move. Each server keeps one
//! for the processor, for as long as the machine straddles, and a processor is
//! taken only *between interrupts*: while it handles none and none is half
//! delivered. What its controller has pending then stays there, and the
//! stand-in that takes the processor's place sends it on. The few settings a
//! machine gives its controller are set in the other one by its own registers,
//! which touches nothing pending.

use std::time::{Duration, Instant};

use anyhow::Context;
use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE, Msrs, kvm_lapic_state, kvm_msr_entry,
    kvm_vcpu_events, kvm_xsave,
};
use kvm_ioctls::VcpuFd;

use super::{stand_in, stolen};
use crate::proto::saved;
use crate::vm::vcpu::Reach;

/// The registers of an interrupt controller, by where each lies in its page
/// (Intel SDM 12.4.1, AMD APM 16.3.2): an x2APIC's MSR is 0x800 and a sixteenth
/// of it.
const IN_SERVICE: usize = 0x100;
const REQUESTED: usize = 0x200;
const TASK_PRIORITY: usize = 0x80;
const SPURIOUS: usize = 0xf0;
const TIMER: usize = 0x320;
/// Those a machine sets, the spurious vector's first: it turns the controller
/// on, without which the others are kept masked.
const SETTINGS: [usize; 8] = [
    SPURIOUS,
    TASK_PRIORITY,
    TIMER,
    0x330,
    0x340,
    0x350,
    0x360,
    0x370,
];
/// Of the timer's register: its mode, the deadline's among them, and its mask.
const TIMER_MODE: u32 = 0b11 << 17;
const TIMER_BY_DEADLINE: u32 = 0b10 << 17;
const MASKED: u32 = 1 << 16;

const APIC_BASE_X2APIC: u64 = 0b11 << 10;

fn register(lapic: &kvm_lapic_state, offset: usize) -> u32 {
    let bytes = std::array::from_fn(|index| lapic.regs[offset + index].cast_unsigned());
    u32::from_le_bytes(bytes)
}

/// The vectors whose bits are set in one of the controller's three tables.
fn vectors(lapic: &kvm_lapic_state, table: usize) -> impl Iterator<Item = u8> + '_ {
    (0..=u8::MAX).filter(move |vector| {
        let word = register(lapic, table + usize::from(vector / 32) * 0x10);
        word >> (vector % 32) & 1 == 1
    })
}

/// Marks a vector as sent to the processor, as its controller does.
fn request(lapic: &mut kvm_lapic_state, vector: u8) {
    let byte = REQUESTED + usize::from(vector / 32) * 0x10 + usize::from(vector % 32 / 8);
    lapic.regs[byte] |= (1u8 << (vector % 8)).cast_signed();
}

/// Whether a processor whose interrupt controller is `lapic` and whose events
/// are `events` is between interrupts.
fn is_between(lapic: &kvm_lapic_state, events: &kvm_vcpu_events) -> bool {
    vectors(lapic, IN_SERVICE).next().is_none()
        && events.interrupt.injected == 0
        && events.exception.injected == 0
        && events.exception.pending == 0
        && events.nmi.injected == 0
        && events.nmi.pending == 0
        && events.nmi.masked == 0
}

/// Whether the processor, which does not run now, can be taken: it is between
/// interrupts, for what KVM knows of it.
pub fn between_interrupts(vcpu: &VcpuFd) -> anyhow::Result<bool> {
    let lapic = vcpu
        .get_lapic()
        .context("cannot read a processor's interrupt controller")?;
    let events = vcpu
        .get_vcpu_events()
        .context("cannot read a processor's events")?;
    Ok(is_between(&lapic, &events))
}

/// Whether the machine has this processor started: one it has not is nobody's to
/// lend.
pub fn is_started(vcpu: &VcpuFd) -> anyhow::Result<bool> {
    let state = vcpu
        .get_mp_state()
        .context("cannot read whether a processor runs")?;
    Ok([KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_HALTED].contains(&state.mp_state))
}

/// Waits until the machine has started processor `id` and turned its interrupt
/// controller on: from then on it can be handed over.
pub fn started(reach: &Reach, id: u8, patience: Duration) -> anyhow::Result<()> {
    let until = Instant::now() + patience;
    loop {
        let on = reach.take(
            usize::from(id),
            |_| Ok(true),
            |vcpu| {
                let sregs = vcpu
                    .get_sregs()
                    .context("cannot read a processor's special registers")?;
                let lapic = vcpu
                    .get_lapic()
                    .context("cannot read a processor's interrupt controller")?;
                const ON: u32 = 1 << 8;
                Ok(is_started(vcpu)?
                    && sregs.apic_base & APIC_BASE_X2APIC == APIC_BASE_X2APIC
                    && register(&lapic, SPURIOUS) & ON != 0)
            },
        )?;
        if on {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < until,
            "the machine did not start processor {id} in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The vectors sent to a processor and not delivered to it yet.
pub fn waiting(vcpu: &VcpuFd) -> anyhow::Result<Vec<u8>> {
    let lapic = vcpu
        .get_lapic()
        .context("cannot read a processor's interrupt controller")?;
    Ok(vectors(&lapic, REQUESTED).collect())
}

/// The vectors sent to a processor whose handling has not ended: of a stand-in's,
/// all it may not have told of yet.
pub fn sent(vcpu: &VcpuFd) -> anyhow::Result<Vec<u8>> {
    let lapic = vcpu
        .get_lapic()
        .context("cannot read a processor's interrupt controller")?;
    let events = vcpu
        .get_vcpu_events()
        .context("cannot read a processor's events")?;
    // What wakes the stand-in was sent to nobody else.
    let mut sent: Vec<u8> = vectors(&lapic, REQUESTED)
        .chain(vectors(&lapic, IN_SERVICE))
        .filter(|vector| *vector != stand_in::WAKE)
        .collect();
    if events.nmi.pending != 0 || events.nmi.injected != 0 {
        sent.push(stand_in::NMI);
    }
    Ok(sent)
}

/// Whether a processor in this state can be handed over at all: its interrupt
/// controller is an x2APIC and its timer, if it runs, counts to a deadline, as
/// every Linux has them on KVM.
pub fn can_be_handed(saved: &saved::Processor) -> anyhow::Result<()> {
    let sregs: kvm_bindings::kvm_sregs = super::read(&saved.sregs, "special registers")?;
    anyhow::ensure!(
        sregs.apic_base & APIC_BASE_X2APIC == APIC_BASE_X2APIC,
        "the machine does not use its processors' x2APIC, and only a machine that does can straddle"
    );
    let lapic: kvm_lapic_state = super::read(&saved.lapic, "local APIC")?;
    let timer = register(&lapic, TIMER);
    anyhow::ensure!(
        timer & MASKED != 0 || timer & TIMER_MODE == TIMER_BY_DEADLINE,
        "a processor's timer counts down rather than to a deadline, and only a machine whose timers have deadlines can straddle"
    );
    Ok(())
}

/// Of a processor's MSRs, those that stay each server's own: the counter, set
/// with the clock (clock.rs), and where the machine once asked for the time of
/// day, which KVM would write there again.
const EACH_ITS_OWN: [u32; 3] = [0x10, 0x11, 0x4b56_4d00];
const TIMER_DEADLINE: u32 = 0x6e0;

/// Sets a processor that came from the other server into `vcpu`, which is between
/// interrupts here too.
pub fn set(vcpu: &VcpuFd, saved: &saved::Processor) -> anyhow::Result<()> {
    set_with(vcpu, saved, None)
}

/// Has KVM keep no record of the time stolen from the processor any more, nor of who
/// takes its place (stolen.rs).
pub fn leave_unrecorded(vcpu: &VcpuFd) -> anyhow::Result<()> {
    set_msrs(
        vcpu,
        &[kvm_msr_entry {
            index: stolen::RECORD,
            ..Default::default()
        }],
    )
}

/// Sets a processor whose server is lost into `vcpu`, where its stand-in was, with
/// its interrupt controller: it may be in the middle of an interrupt. `owed` are
/// the vectors sent to it that it may not have had; what the stand-in was sent and
/// did not tell of is added. Nothing may interrupt it meanwhile.
pub fn regain(vcpu: &VcpuFd, saved: &saved::Processor, mut owed: Vec<u8>) -> anyhow::Result<()> {
    owed.extend(sent(vcpu)?);
    set_with(vcpu, saved, Some(&owed))
}

fn set_with(
    vcpu: &VcpuFd,
    saved: &saved::Processor,
    regained: Option<&[u8]>,
) -> anyhow::Result<()> {
    let mut sregs: kvm_bindings::kvm_sregs = super::read(&saved.sregs, "special registers")?;
    let mut events: kvm_vcpu_events = super::read(&saved.events, "pending events")?;
    if regained.is_none() {
        sregs.interrupt_bitmap = [0; 4];
    }
    vcpu.set_regs(&super::read(&saved.regs, "registers")?)
        .context("cannot set a processor's registers")?;
    vcpu.set_sregs(&sregs)
        .context("cannot set a processor's special registers")?;
    let xsave: kvm_xsave = super::read(&saved.xsave, "XSAVE area")?;
    // SAFETY: the area is a whole kvm_xsave, the size KVM_SET_XSAVE reads.
    unsafe { vcpu.set_xsave(&xsave) }.context("cannot set a processor's XSAVE area")?;
    vcpu.set_xcrs(&super::read(&saved.xcrs, "extended control registers")?)
        .context("cannot set a processor's extended control registers")?;
    vcpu.set_debug_regs(&super::read(&saved.debug_regs, "debug registers")?)
        .context("cannot set a processor's debug registers")?;
    match regained {
        None => settle_controller(vcpu, saved)?,
        Some(owed) => {
            let mut lapic: kvm_lapic_state = super::read(&saved.lapic, "local APIC")?;
            for vector in owed {
                match *vector {
                    stand_in::NMI => events.nmi.pending = 1,
                    vector => request(&mut lapic, vector),
                }
            }
            vcpu.set_lapic(&lapic)
                .context("cannot set a processor's interrupt controller")?;
        }
    }
    let entry = |msr: &saved::Msr| kvm_msr_entry {
        index: msr.index,
        data: msr.data,
        ..Default::default()
    };
    let (deadline, others): (Vec<_>, Vec<_>) = saved
        .msrs
        .iter()
        .filter(|msr| !EACH_ITS_OWN.contains(&msr.index))
        .map(entry)
        .partition(|entry| entry.index == TIMER_DEADLINE);
    for entries in others.chunks(128) {
        set_msrs(vcpu, entries)?;
    }
    vcpu.set_vcpu_events(&events)
        .context("cannot set a processor's events")?;
    vcpu.set_mp_state(super::read(&saved.mp_state, "state")?)
        .context("cannot set whether a processor runs")?;
    // The timer's deadline last: one that has passed fires at once.
    set_msrs(vcpu, &deadline)
}

fn set_msrs(vcpu: &VcpuFd, entries: &[kvm_msr_entry]) -> anyhow::Result<()> {
    let msrs = Msrs::from_entries(entries).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let set = vcpu
        .set_msrs(&msrs)
        .context("cannot set a processor's MSRs")?;
    if let Some(refused) = entries.get(set) {
        anyhow::bail!(
            "this server does not take a processor's MSR {:#x}",
            refused.index
        );
    }
    Ok(())
}

/// Turns a new processor's interrupt controller on, as the machine's `first` has
/// its own: an x2APIC, which knows the processor by its number.
pub fn turn_on(vcpu: &VcpuFd, id: u8, first: &saved::Processor) -> anyhow::Result<()> {
    const BOOT_PROCESSOR: u64 = 1 << 8;
    let theirs: kvm_bindings::kvm_sregs = super::read(&first.sregs, "special registers")?;
    let mut sregs = vcpu
        .get_sregs()
        .context("cannot read a processor's special registers")?;
    sregs.apic_base = theirs.apic_base & !BOOT_PROCESSOR;
    if id == 0 {
        sregs.apic_base |= BOOT_PROCESSOR;
    }
    vcpu.set_sregs(&sregs)
        .context("cannot turn a processor's x2APIC on")?;
    let lapic: kvm_lapic_state = super::read(&first.lapic, "local APIC")?;
    set_msrs(
        vcpu,
        &[kvm_msr_entry {
            index: 0x80f,
            data: u64::from(register(&lapic, SPURIOUS)),
            ..Default::default()
        }],
    )
}

/// Gives a controller that already serves the processor on this server the
/// settings the machine made in `saved`'s, and leaves what it has pending.
fn settle_controller(vcpu: &VcpuFd, saved: &saved::Processor) -> anyhow::Result<()> {
    let lapic: kvm_lapic_state = super::read(&saved.lapic, "local APIC")?;
    for offset in SETTINGS {
        let entry = kvm_msr_entry {
            index: 0x800 + (offset >> 4) as u32,
            data: u64::from(register(&lapic, offset)),
            ..Default::default()
        };
        set_msrs(vcpu, &[entry])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lapic(bits: &[(usize, u8)]) -> kvm_lapic_state {
        let mut lapic = kvm_lapic_state::default();
        for (table, vector) in bits {
            let byte = table + usize::from(vector / 32) * 0x10 + usize::from(vector % 32 / 8);
            lapic.regs[byte] |= (1u8 << (vector % 8)).cast_signed();
        }
        lapic
    }

    #[test]
    fn a_vector_is_found_wherever_it_lies_in_its_table() {
        for vector in [0, 31, 32, 63, 64, 200, 236, 255] {
            let lapic = lapic(&[(REQUESTED, vector)]);
            assert_eq!(vectors(&lapic, REQUESTED).collect::<Vec<_>>(), [vector]);
            assert_eq!(vectors(&lapic, IN_SERVICE).count(), 0);
        }
    }

    #[test]
    fn a_vector_owed_is_found_waiting() {
        let mut lapic = lapic(&[(IN_SERVICE, 236), (REQUESTED, 40)]);
        for vector in [33, 40, 251] {
            request(&mut lapic, vector);
        }
        assert_eq!(
            vectors(&lapic, REQUESTED).collect::<Vec<_>>(),
            [33, 40, 251]
        );
        assert_eq!(vectors(&lapic, IN_SERVICE).collect::<Vec<_>>(), [236]);
    }

    #[test]
    fn a_processor_that_handles_an_interrupt_is_not_taken() {
        let events = kvm_vcpu_events::default();
        assert!(!is_between(&lapic(&[(IN_SERVICE, 236)]), &events));
        assert!(is_between(&lapic(&[]), &events));
    }

    /// What is only sent, and not delivered, waits where it is: it is no reason
    /// to leave the processor.
    #[test]
    fn a_processor_with_an_interrupt_waiting_can_be_taken() {
        assert!(is_between(
            &lapic(&[(REQUESTED, 251)]),
            &kvm_vcpu_events::default()
        ));
    }

    #[test]
    fn a_processor_with_a_half_delivered_event_is_not_taken() {
        let controller = lapic(&[]);
        type Set = fn(&mut kvm_vcpu_events);
        let sets: [Set; 6] = [
            |events| events.interrupt.injected = 1,
            |events| events.exception.injected = 1,
            |events| events.exception.pending = 1,
            |events| events.nmi.injected = 1,
            |events| events.nmi.pending = 1,
            |events| events.nmi.masked = 1,
        ];
        for (index, set) in sets.into_iter().enumerate() {
            let mut events = kvm_vcpu_events::default();
            set(&mut events);
            assert!(!is_between(&controller, &events), "event {index}");
        }
    }
}
