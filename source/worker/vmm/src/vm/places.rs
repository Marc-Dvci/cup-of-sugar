//! Where each of a machine's processors runs: here, or, while the machine
//! straddles more servers than one, on one of the others.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use kvm_ioctls::VcpuFd;

use super::bus::lock;

/// What a stand-in tells of once, as it begins to run: no interrupt of the machine's.
const WAKE: u8 = 31;

type Caught = Arc<dyn Fn(u8, u8) + Send + Sync>;

/// How many other servers may lend a machine processors at once.
pub const MOST_LENDERS: usize = virtax_host_module::MOST_LENDERS;

/// Where an access to a device goes: to a port, or to an address in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    Port,
    Memory,
}

/// A processor's access to a device: a port's or a memory address's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub space: Space,
    pub address: u64,
    /// What is written, or as many zeros as are read.
    pub data: Vec<u8>,
    pub write: bool,
}

/// The devices of a machine whose devices are all on the other server.
pub trait AtHome: Send + Sync {
    /// Does the access that processor `id` left KVM_RUN for: `vcpu` has what it
    /// read once this returns.
    fn reach(&self, id: usize, vcpu: &mut VcpuFd, access: Access);

    /// Processor `id` runs no further until what it wrote is taken note of.
    fn wrote_much(&self, id: usize);

    /// Processor `id` says where the time stolen from it is to be noted, if it says
    /// anything, and is told where that is: nothing here notes it.
    fn stolen(&self, id: usize, said: Option<u64>) -> u64;
}

/// As a processor's thread asks it. Of a machine that is all here, as nearly
/// every one is, the asking is one load.
pub struct Places {
    elsewhere: [AtomicBool; 256],
    /// On which of the other servers, for one that is.
    with: [AtomicU8; 256],
    /// The stand-in of a processor that is elsewhere has told that it runs.
    awake: [AtomicBool; 256],
    caught: Mutex<[Option<Caught>; MOST_LENDERS]>,
    devices: OnceLock<Box<dyn AtHome>>,
    /// What a processor's next read finds, by processor, and whether any is there:
    /// one that read on a server that was lost, which had the answer, reads again.
    found: Mutex<BTreeMap<usize, Access>>,
    any_found: AtomicBool,
}

impl Default for Places {
    fn default() -> Self {
        Self {
            elsewhere: [const { AtomicBool::new(false) }; 256],
            with: [const { AtomicU8::new(0) }; 256],
            awake: [const { AtomicBool::new(false) }; 256],
            caught: Mutex::default(),
            devices: OnceLock::new(),
            found: Mutex::default(),
            any_found: AtomicBool::new(false),
        }
    }
}

impl Places {
    /// The places of a machine none of whose devices are here.
    pub fn with_devices_at(home: Box<dyn AtHome>) -> Self {
        let places = Self::default();
        let _ = places.devices.set(home);
        places
    }

    /// Where the devices are when they are not here.
    pub fn at_home(&self) -> Option<&dyn AtHome> {
        self.devices.get().map(AsRef::as_ref)
    }

    pub fn is_elsewhere(&self, id: usize) -> bool {
        self.elsewhere
            .get(id)
            .is_some_and(|elsewhere| elsewhere.load(Ordering::Acquire))
    }

    /// Whether the processor is on that one of the other servers.
    pub fn is_with(&self, id: usize, lender: u8) -> bool {
        self.is_elsewhere(id)
            && self
                .with
                .get(id)
                .is_some_and(|with| with.load(Ordering::Acquire) == lender)
    }

    /// The processor goes to that one of the other servers: said while it is held still.
    pub fn goes_to(&self, id: u8, lender: u8) {
        self.with[usize::from(id)].store(lender, Ordering::Release);
        self.set_elsewhere(id, true);
    }

    /// Said while the processor is held still.
    pub fn set_elsewhere(&self, id: u8, elsewhere: bool) {
        self.awake[usize::from(id)].store(false, Ordering::Release);
        self.elsewhere[usize::from(id)].store(elsewhere, Ordering::Release);
    }

    /// Whether the stand-in of processor `id`, which is elsewhere, has run: until then
    /// nothing says that KVM would run what is put in its place (stand_in.rs).
    pub fn is_awake(&self, id: u8) -> bool {
        self.awake[usize::from(id)].load(Ordering::Acquire)
    }

    /// Processor `id` found this before its server was lost, and does not know: it
    /// is what its next read finds, if that is the same one.
    pub fn has_found(&self, id: u8, access: Access) {
        lock(&self.found).insert(id.into(), access);
        self.any_found.store(true, Ordering::Release);
    }

    /// Gives a processor's read what it has found already: false when there is
    /// nothing such, and the device is to be read.
    pub fn found(&self, id: usize, space: Space, address: u64, data: &mut [u8]) -> bool {
        if !self.any_found.load(Ordering::Acquire) {
            return false;
        }
        let mut all = lock(&self.found);
        let Some(found) = all.remove(&id) else {
            return false;
        };
        self.any_found.store(!all.is_empty(), Ordering::Release);
        let same =
            found.space == space && found.address == address && found.data.len() == data.len();
        if same {
            data.copy_from_slice(&found.data);
        }
        same
    }

    /// Who is told of the interrupts sent to a processor that is on that one of the other
    /// servers.
    pub fn tell(&self, lender: u8, caught: Option<Caught>) {
        if let Some(slot) = lock(&self.caught).get_mut(usize::from(lender)) {
            *slot = caught;
        }
    }

    /// What processor `id` wrote to a port, when it was its stand-in that wrote:
    /// the vector of an interrupt sent to it. False when it was the machine.
    pub fn caught(&self, id: usize, data: &[u8]) -> bool {
        if !self.is_elsewhere(id) {
            return false;
        }
        if data.first() == Some(&WAKE) {
            self.awake[id].store(true, Ordering::Release);
            return true;
        }
        let lender = usize::from(self.with[id].load(Ordering::Acquire));
        let caught = lock(&self.caught).get(lender).cloned().flatten();
        if let (Some(caught), Ok(id), Some(vector)) = (caught, u8::try_from(id), data.first()) {
            caught(id, *vector);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_processor_found_is_found_once_by_the_same_read() {
        let places = Places::default();
        let mut byte = [0];
        let read = Access {
            space: Space::Port,
            address: 0x3f8,
            data: vec![65],
            write: false,
        };
        assert!(!places.found(2, Space::Port, 0x3f8, &mut byte));
        places.has_found(2, read.clone());
        assert!(!places.found(1, Space::Port, 0x3f8, &mut byte), "another's");
        assert!(places.found(2, Space::Port, 0x3f8, &mut byte));
        assert_eq!(byte, [65]);
        assert!(!places.found(2, Space::Port, 0x3f8, &mut byte), "once");
        places.has_found(2, read);
        assert!(
            !places.found(2, Space::Port, 0x3fd, &mut byte),
            "another read"
        );
        assert!(
            !places.found(2, Space::Port, 0x3f8, &mut byte),
            "it went on"
        );
    }

    #[test]
    fn what_a_stand_in_writes_is_told_and_what_the_machine_writes_is_not() {
        let places = Places::default();
        let told = Arc::new(Mutex::new(Vec::new()));
        places.tell(
            0,
            Some(Arc::new({
                let told = told.clone();
                move |id, vector| lock(&told).push((id, vector))
            })),
        );
        assert!(!places.caught(1, &[251]));
        places.set_elsewhere(1, true);
        assert!(!places.is_awake(1));
        assert!(places.caught(1, &[WAKE]), "it is no write of the machine's");
        assert!(places.is_awake(1) && lock(&told).is_empty());
        assert!(places.caught(1, &[251]));
        assert!(!places.caught(0, &[252]));
        places.set_elsewhere(1, false);
        assert!(!places.caught(1, &[253]));
        assert_eq!(*lock(&told), [(1, 251)]);
    }

    #[test]
    fn who_hears_of_an_interrupt_is_the_server_its_processor_is_on() {
        let places = Places::default();
        let told = Arc::new(Mutex::new(Vec::new()));
        for lender in [0, 2] {
            let told = told.clone();
            places.tell(
                lender,
                Some(Arc::new(move |id, vector| {
                    lock(&told).push((lender, id, vector));
                })),
            );
        }
        places.goes_to(4, 0);
        places.goes_to(5, 2);
        assert!(places.is_with(4, 0) && places.is_with(5, 2) && !places.is_with(5, 0));
        assert!(!places.is_with(3, 0), "it is here");
        assert!(places.caught(4, &[40]) && places.caught(5, &[41]));
        assert_eq!(*lock(&told), [(0, 4, 40), (2, 5, 41)]);
        places.tell(2, None);
        assert!(places.caught(5, &[42]) && places.caught(4, &[43]));
        assert_eq!(lock(&told).last(), Some(&(0, 4, 43)));
        places.set_elsewhere(5, false);
        assert!(!places.is_with(5, 2));
    }
}
