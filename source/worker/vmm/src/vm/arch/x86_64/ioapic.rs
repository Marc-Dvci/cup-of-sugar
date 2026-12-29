//! The IOAPIC of a machine that straddles two servers. KVM answers for one on each,
//! but the machine has one: home's, which its devices' lines lead to. The lender's
//! is moved out of the machine's sight, so that a borrowed processor's accesses to
//! it leave KVM and go home as those to any device do, where they are done as KVM
//! does them.

use kvm_bindings::{KVM_IRQCHIP_IOAPIC, kvm_irqchip};
use kvm_ioctls::VmFd;

use super::layout;
use crate::vm::places::{Access, Space};

const SIZE: u64 = 0x100;
const SELECT: u64 = 0x00;
const WINDOW: u64 = 0x10;

const ID: u32 = 0;
const VERSION: u32 = 1;
const ARBITRATION: u32 = 2;
/// The first of the pins' entries: two registers each, the lower half first.
const PINS: u32 = 0x10;

const REMOTE_IRR: u64 = 1 << 14;
const DELIVERY_STATUS: u64 = 1 << 12;
const LEVEL: u64 = 1 << 15;

fn chip() -> kvm_irqchip {
    kvm_irqchip {
        chip_id: KVM_IRQCHIP_IOAPIC,
        ..Default::default()
    }
}

/// The lender's IOAPIC answers at no address the machine reaches for.
pub fn hide(vm: &VmFd) -> anyhow::Result<()> {
    let mut chip = chip();
    vm.get_irqchip(&mut chip)?;
    // SAFETY: KVM filled in the state of the IOAPIC, whose id it was asked for.
    unsafe { &mut chip.chip.ioapic }.base_address = u64::MAX - SIZE;
    vm.set_irqchip(&chip)?;
    Ok(())
}

/// Does a borrowed processor's access when it is to the IOAPIC, at home: false when
/// it is to anything else. The machine's kernel lets one processor at a time at
/// its registers, wherever it runs.
pub fn reach(vm: &VmFd, access: &mut Access) -> anyhow::Result<bool> {
    let Some(at) = access
        .address
        .checked_sub(layout::IOAPIC)
        .filter(|at| access.space == Space::Memory && *at < SIZE)
    else {
        return Ok(false);
    };
    let mut chip = chip();
    vm.get_irqchip(&mut chip)?;
    // SAFETY: KVM filled in the state of the IOAPIC, whose id it was asked for.
    let state = unsafe { &mut chip.chip.ioapic };
    if !access.write {
        let found = match at {
            SELECT => state.ioregsel,
            WINDOW => match state.ioregsel {
                VERSION => (super::PINS - 1) << 16 | 0x11,
                ID | ARBITRATION => (state.id & 0xf) << 24,
                register => match entry(register) {
                    // SAFETY: every value of the union is one of `bits`.
                    Some((pin, high)) => half(unsafe { state.redirtbl[pin].bits }, high),
                    None => u32::MAX,
                },
            },
            _ => 0,
        };
        for (byte, found) in access
            .data
            .iter_mut()
            .zip(found.to_le_bytes().into_iter().chain([0; 4]))
        {
            *byte = found;
        }
        return Ok(true);
    }
    let mut value = [0; 4];
    for (byte, said) in value.iter_mut().zip(&access.data) {
        *byte = *said;
    }
    let value = u32::from_le_bytes(value);
    match (at, state.ioregsel) {
        (SELECT, _) => state.ioregsel = value & 0xff,
        (WINDOW, ID) => state.id = value >> 24 & 0xf,
        (WINDOW, VERSION | ARBITRATION) => {}
        (WINDOW, register) => {
            if let Some((pin, high)) = entry(register) {
                // SAFETY: every value of the union is one of `bits`.
                let was = unsafe { state.redirtbl[pin].bits };
                state.redirtbl[pin].bits = written(was, high, value);
            }
        }
        _ => {}
    }
    vm.set_irqchip(&chip)?;
    Ok(true)
}

/// The pin whose entry a register is a half of, and whether the upper one.
fn entry(register: u32) -> Option<(usize, bool)> {
    let at = register.checked_sub(PINS)?;
    (at / 2 < super::PINS).then_some(((at / 2) as usize, at % 2 == 1))
}

fn half(bits: u64, high: bool) -> u32 {
    (if high { bits >> 32 } else { bits & 0xffff_ffff }) as u32
}

/// An entry once half of it is written: what the IOAPIC alone says of it stays, but
/// one made edge-triggered waits for the end of no interrupt, which is how a kernel
/// ends one of an IOAPIC of this version.
fn written(was: u64, high: bool, value: u32) -> u64 {
    if high {
        return was & 0xffff_ffff | u64::from(value) << 32;
    }
    let own = REMOTE_IRR | DELIVERY_STATUS;
    let now = was & !0xffff_ffff | u64::from(value) & !own | was & own;
    if now & LEVEL == 0 {
        now & !REMOTE_IRR
    } else {
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(vm: &VmFd, at: u64, value: u32) {
        let mut access = Access {
            space: Space::Memory,
            address: layout::IOAPIC + at,
            data: value.to_le_bytes().to_vec(),
            write: true,
        };
        assert!(reach(vm, &mut access).unwrap());
    }

    fn read(vm: &VmFd, at: u64) -> u32 {
        let mut access = Access {
            space: Space::Memory,
            address: layout::IOAPIC + at,
            data: vec![0; 4],
            write: false,
        };
        assert!(reach(vm, &mut access).unwrap());
        u32::from_le_bytes(access.data.try_into().unwrap())
    }

    #[test]
    fn a_borrowed_processor_programs_the_pins_of_the_machine() {
        let vm = super::super::machine_for_tests();
        // Pin 9 leads to processor 3, vector 0x31, by level, masked.
        write(&vm, SELECT, PINS + 2 * 9);
        write(&vm, WINDOW, 0x1_8031);
        write(&vm, SELECT, PINS + 2 * 9 + 1);
        write(&vm, WINDOW, 3 << 24);
        assert_eq!(read(&vm, SELECT), PINS + 2 * 9 + 1);
        assert_eq!(read(&vm, WINDOW), 3 << 24);
        write(&vm, SELECT, PINS + 2 * 9);
        assert_eq!(read(&vm, WINDOW), 0x1_8031);
        let mut chip = chip();
        vm.get_irqchip(&mut chip).unwrap();
        // SAFETY: KVM filled in the state of the IOAPIC, whose id it was asked for.
        let bits = unsafe { chip.chip.ioapic.redirtbl[9].bits };
        assert_eq!(bits, 3 << 56 | 0x1_8031, "KVM's own has it");
    }

    #[test]
    fn it_reads_what_the_ioapic_is() {
        let vm = super::super::machine_for_tests();
        write(&vm, SELECT, VERSION);
        assert_eq!(read(&vm, WINDOW), 23 << 16 | 0x11);
        write(&vm, SELECT, PINS + 2 * super::super::PINS);
        assert_eq!(read(&vm, WINDOW), u32::MAX, "there is no pin 24");
    }

    #[test]
    fn a_level_interrupt_ends_when_its_pin_is_made_an_edge() {
        let waits = LEVEL | REMOTE_IRR | 0x31;
        assert_eq!(
            written(waits, false, LEVEL as u32 | 0x32),
            LEVEL | REMOTE_IRR | 0x32
        );
        assert_eq!(written(waits, false, 0x31), 0x31);
        assert_eq!(written(waits, true, 7), waits | 7 << 32);
    }

    #[test]
    fn other_addresses_are_no_business_of_its() {
        let vm = super::super::machine_for_tests();
        for (space, address) in [
            (Space::Memory, layout::IOAPIC - 1),
            (Space::Memory, layout::IOAPIC + SIZE),
            (Space::Port, layout::IOAPIC),
        ] {
            let mut access = Access {
                space,
                address,
                data: vec![0; 4],
                write: false,
            };
            assert!(!reach(&vm, &mut access).unwrap());
        }
    }

    #[test]
    fn one_that_is_hidden_leaves_its_address_to_who_runs_the_machine() {
        use kvm_ioctls::VcpuExit;
        let vm = super::super::machine_for_tests();
        // SAFETY: a fresh anonymous mapping, which outlives the machine.
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED);
        // mov eax, [IOAPIC]; hlt: in protected mode, flat.
        let mut code = vec![0xa1];
        code.extend((layout::IOAPIC as u32).to_le_bytes());
        code.push(0xf4);
        // SAFETY: the mapping made just above, longer than the program.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page.cast(), code.len()) };
        let region = kvm_bindings::kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0x1000,
            memory_size: 4096,
            userspace_addr: page.addr() as u64,
        };
        // SAFETY: as above.
        unsafe { vm.set_user_memory_region(region) }.unwrap();
        let mut vcpu = vm.create_vcpu(0).unwrap();
        let mut system = vcpu.get_sregs().unwrap();
        for segment in [&mut system.cs, &mut system.ds] {
            segment.base = 0;
            segment.limit = u32::MAX;
            segment.g = 1;
            segment.db = 1;
        }
        system.cs.type_ = 11;
        system.cs.selector = 8;
        system.ds.selector = 16;
        system.cr0 |= 1;
        vcpu.set_sregs(&system).unwrap();
        let mut registers = vcpu.get_regs().unwrap();
        registers.rip = 0x1000;
        registers.rflags = 2;
        vcpu.set_regs(&registers).unwrap();
        hide(&vm).unwrap();
        match vcpu.run().unwrap() {
            VcpuExit::MmioRead(address, data) => {
                assert_eq!((address, data.len()), (layout::IOAPIC, 4));
            }
            other => panic!("it is not hidden: {other:?}"),
        }
    }
}
