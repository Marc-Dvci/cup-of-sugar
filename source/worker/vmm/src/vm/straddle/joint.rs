//! What both of a straddling machine's servers have: each a KVM machine with a
//! processor for every one of the machine's, of which some are there and the
//! others stood in for.

use std::sync::{Arc, Mutex};

use anyhow::Context;
use kvm_bindings::{kvm_msi, kvm_userspace_memory_region};
use kvm_ioctls::{VcpuFd, VmFd};
use vm_memory::GuestMemoryMmap;

use super::clock::{self, Moment};
use super::settle::Kept;
use super::stolen::{self, Untold};
use super::wire::{Message, Said};
use super::{between, stand_in};
use crate::proto::saved;
use crate::vm::arch;
use crate::vm::bus::lock;
use crate::vm::vcpu::{Buses, Reach};

/// The memory slot of the stand-ins' program, past any the machine's memory has.
const SLOT: u32 = 500;

/// The stand-ins' program in a machine, taken out again when this is dropped.
pub struct Program {
    vm: Arc<VmFd>,
    at: u64,
    address: *mut libc::c_void,
    size: usize,
}

// SAFETY: the mapping is written once, before it is shared, and only KVM reaches it afterwards.
unsafe impl Send for Program {}
// SAFETY: as above.
unsafe impl Sync for Program {}

impl Program {
    pub fn put(vm: &Arc<VmFd>, cpus: u8, at: u64) -> anyhow::Result<Self> {
        let size = stand_in::size(cpus);
        // SAFETY: a fresh anonymous mapping, unmapped when this is dropped.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("no memory for the stand-ins");
        }
        // SAFETY: the mapping made just above, all zeros and this long, which no one else has.
        let bytes = unsafe { std::slice::from_raw_parts_mut(address.cast::<u8>(), size) };
        stand_in::write(bytes, at);
        let program = Self {
            vm: vm.clone(),
            at,
            address,
            size,
        };
        program
            .show(size as u64)
            .context("KVM does not take the stand-ins' memory")?;
        Ok(program)
    }

    fn show(&self, size: u64) -> Result<(), kvm_ioctls::Error> {
        let region = kvm_userspace_memory_region {
            slot: SLOT,
            flags: 0,
            guest_phys_addr: self.at,
            memory_size: size,
            userspace_addr: self.address.addr() as u64,
        };
        // SAFETY: the mapping lives until this is dropped, which takes the slot away first.
        unsafe { self.vm.set_user_memory_region(region) }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.show(0);
        // SAFETY: the mapping put made, which KVM no longer has.
        unsafe { libc::munmap(self.address, self.size) };
    }
}

/// Which of the two servers this is, for what each does about the time stolen from a
/// processor that goes across (stolen.rs).
pub enum Side {
    /// The machine's home, with its memory.
    Home(GuestMemoryMmap),
    Lender(Arc<Untold>),
}

pub struct Joint {
    pub side: Side,
    /// Which of the machine's lenders this is about; 0 on a lender, which knows of itself alone.
    pub lender: u8,
    pub vm: Arc<VmFd>,
    pub reach: Reach,
    pub buses: Arc<Buses>,
    pub said: Said,
    /// One for all of a machine's lenders.
    pub program: Arc<Program>,
    pub host: arch::Host,
}

impl Joint {
    /// Hands processor `id`, which runs here, to the other server, unless `given`, told of
    /// it just before, says that it stays. What is sent to it from now on is caught by its
    /// stand-in and follows it.
    pub fn give(
        &self,
        id: u8,
        given: impl FnOnce(&saved::Processor) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.reach
            .take(
                usize::from(id),
                |vcpu| {
                    anyhow::ensure!(
                        between::is_started(vcpu)?,
                        "the machine has not started this processor"
                    );
                    between::between_interrupts(vcpu)
                },
                |vcpu| {
                    let mut state = arch::save_processor(vcpu, &self.host)?;
                    between::can_be_handed(&state)?;
                    match &self.side {
                        Side::Home(memory) => {
                            between::leave_unrecorded(vcpu)?;
                            stolen::unmark(&state, memory)?;
                        }
                        Side::Lender(untold) => untold.tell(id, &mut state),
                    }
                    let state = Box::new(state);
                    given(&state)?;
                    // Said before the stand-in begins, so that the other server
                    // has the processor before anything that is sent to it.
                    self.said.say(&Message::Processor { id, state })?;
                    self.buses.places.goes_to(id, self.lender);
                    stand_in::begin(vcpu, id, self.program.at)?;
                    self.interrupt(id, stand_in::WAKE)
                },
            )
            .with_context(|| format!("cannot hand processor {id} over"))
    }

    /// Takes in processor `id`, which the other server handed over: it runs here
    /// from now on, in its stand-in's place.
    pub fn take_in(&self, id: u8, state: &saved::Processor) -> anyhow::Result<()> {
        self.reach
            .take(
                usize::from(id),
                |vcpu| Ok(self.buses.places.is_awake(id) && between::between_interrupts(vcpu)?),
                |vcpu: &mut VcpuFd| {
                    between::set(vcpu, state)?;
                    if let Side::Lender(untold) = &self.side {
                        untold.keep(id, state);
                        between::leave_unrecorded(vcpu)?;
                    }
                    self.buses.places.set_elsewhere(id, false);
                    Ok(())
                },
            )
            .with_context(|| format!("cannot take processor {id} in"))
    }

    /// Sends processor `id`, which is here, an interrupt that was sent to it on
    /// the other server.
    pub fn interrupt(&self, id: u8, vector: u8) -> anyhow::Result<()> {
        const NMI: u32 = 0b100 << 8;
        self.vm
            .signal_msi(kvm_msi {
                address_lo: 0xfee0_0000 | u32::from(id) << 12,
                data: match vector {
                    stand_in::NMI => NMI,
                    vector => u32::from(vector),
                },
                ..Default::default()
            })
            .map(drop)
            .context("KVM does not take an interrupt")
    }

    /// Tells the other server of each interrupt a stand-in here catches.
    pub fn follow(&self) {
        let said = self.said.clone();
        self.buses.places.tell(
            self.lender,
            Some(Arc::new(move |id, vector| {
                // One that cannot be said is lost with the other server.
                let _ = said.say(&Message::Interrupt { id, vector });
            })),
        );
    }

    /// As [`Joint::follow`], and keeps each interrupt until the other server is known
    /// to have heard it.
    pub fn follow_and_keep(&self, kept: Arc<Mutex<Kept>>) {
        let said = self.said.clone();
        self.buses.places.tell(
            self.lender,
            Some(Arc::new(move |id, vector| {
                // Kept in the order they are said.
                let mut kept = lock(&kept);
                kept.send(id, vector);
                let _ = said.say(&Message::Interrupt { id, vector });
            })),
        );
    }

    /// The machine's counter on processor `id`, and the server's then.
    pub fn moment(&self, id: usize) -> anyhow::Result<Moment> {
        self.reach
            .take(id, |_| Ok(true), |vcpu| clock::moment(vcpu))
    }
}

/// How fast this server's processors count, in kHz: a new machine's processor
/// counts at the same rate.
pub fn rate() -> anyhow::Result<u32> {
    static RATE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if let Some(rate) = RATE.get() {
        return Ok(*rate);
    }
    let vm = kvm_ioctls::Kvm::new()?.create_vm()?;
    let rate = vm
        .create_vcpu(0)?
        .get_tsc_khz()
        .context("this server's KVM does not say how fast its processors count")?;
    Ok(*RATE.get_or_init(|| rate))
}
