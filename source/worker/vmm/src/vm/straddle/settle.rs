//! How a machine outlives the server that lends it processors.
//!
//! The lender may be lost at any moment, and with it the borrowed processors and
//! the pages that only it has. So the machine at home never sees anything they
//! did that home could not go on from without them. What a borrowed processor
//! would show home (a page it changed, an interrupt it sends, a device it reaches
//! for) goes there only in a *settlement*: the lender holds its processors
//! still, and sends what they are, what they ask for, and every page changed since
//! the last one, all together. Home has a settlement whole or not at all (the
//! host module sees to that), and acts on it only then.
//!
//! When the lender is lost, home takes the borrowed processors in as they were at
//! the last settlement and runs them itself. What they did after it, nobody saw:
//! they do it again.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use kvm_ioctls::VcpuFd;
use prost::Message as _;
use virtax_host_module::Memory;

use super::stolen::Untold;
use super::written::Written;
use super::{between, stand_in};
use crate::proto::saved::{self, settled};
use crate::vm::arch;
use crate::vm::bus::lock;
use crate::vm::places::{Access, Space};
use crate::vm::vcpu::{Buses, Gate, Reach, Vcpu, finish};

fn interrupt(id: u8, vector: u8) -> settled::Asked {
    settled::Asked {
        what: Some(settled::asked::What::Interrupt(settled::Interrupt {
            id: id.into(),
            vector: vector.into(),
        })),
    }
}

/// The access as a settlement says it.
fn said(id: u8, access: &Access) -> settled::Asked {
    settled::Asked {
        what: Some(settled::asked::What::Access(settled::Access {
            id: id.into(),
            port: access.space == Space::Port,
            write: access.write,
            address: access.address,
            data: access.data.clone(),
        })),
    }
}

/// The access a settlement says.
pub fn access(said: settled::Access) -> Access {
    Access {
        space: match said.port {
            true => Space::Port,
            false => Space::Memory,
        },
        address: said.address,
        data: said.data,
        write: said.write,
    }
}

/// Whether the memory lies on two hosts no more: the other is gone, or this one let
/// it go.
pub fn is_gone(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EPIPE | libc::EINVAL))
}

/// The lender's side of it.
pub struct Settler {
    pub memory: Arc<Memory>,
    pub reach: Reach,
    pub gate: Arc<Gate>,
    pub buses: Arc<Buses>,
    pub host: arch::Host,
    /// Where the stand-ins' program lies.
    pub stand_in: u64,
    /// What the processors here ask of home, for the next settlement.
    asked: Mutex<Vec<settled::Asked>>,
    /// What each processor is that waits in the middle of an access: its thread
    /// has it until the answer comes.
    inside: Vec<Mutex<Option<saved::Processor>>>,
    /// Each processor by another descriptor, to read what others change of it meanwhile.
    twins: Vec<VcpuFd>,
    /// What each asked for that KVM here is not told.
    untold: Arc<Untold>,
    /// What each processor here read of itself as it was held still.
    read: Vec<Mutex<Option<saved::Processor>>>,
    /// What each read then, once none ran: of a stand-in, what it was sent.
    looked: Vec<Mutex<Option<Looked>>>,
    /// Those home has asked back.
    leaving: Mutex<BTreeSet<u8>>,
    /// How many of home's interrupts have come.
    heard: AtomicU64,
    took: Mutex<Took>,
    /// What KVM logs of the processors' writes, where it does, and room for it.
    written: Option<Written>,
    pages: Mutex<Vec<u64>>,
    /// Sends a stand-in here what wakes it.
    pub wake: OnceLock<Wake>,
}

/// What a processor reads of itself once none runs, which others changed too.
enum Looked {
    /// All it is, but what was read of it before.
    Whole(Box<saved::Processor>),
    /// The vectors a stand-in was sent, and has not told of yet.
    Sent(Vec<u8>),
}

/// What a settler is made of.
pub struct Parts {
    pub memory: Arc<Memory>,
    pub reach: Reach,
    pub gate: Arc<Gate>,
    pub buses: Arc<Buses>,
    pub host: arch::Host,
    /// Where the stand-ins' program lies.
    pub stand_in: u64,
    pub written: Option<Written>,
    pub twins: Vec<VcpuFd>,
    pub untold: Arc<Untold>,
}

/// How soon the machine settles again for a processor that is to go home and could not
/// yet, at first and at most.
const AGAIN: Duration = Duration::from_micros(20);
const AGAIN_AT_MOST: Duration = Duration::from_millis(1);

type Wake = Box<dyn Fn(u8) -> anyhow::Result<()> + Send + Sync>;

/// How often the machine settled, and how long its processors were held still for
/// it in all: until they were, while they were read, and while the pages were.
#[derive(Default)]
struct Took {
    times: u32,
    stopping: Duration,
    reading: Duration,
    paging: Duration,
}

impl std::fmt::Display for Took {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let each = |all: Duration| all.as_micros() / u128::from(self.times.max(1));
        write!(
            f,
            "{} times, its processors held for {} us each: {} to stop them, {} to read them, {} for its pages",
            self.times,
            each(self.stopping + self.reading + self.paging),
            each(self.stopping),
            each(self.reading),
            each(self.paging)
        )
    }
}

impl Settler {
    pub fn new(parts: Parts) -> Self {
        let Parts {
            memory,
            reach,
            gate,
            buses,
            host,
            stand_in,
            written,
            twins,
            untold,
        } = parts;
        Self {
            twins,
            untold,
            written,
            pages: Mutex::default(),
            wake: OnceLock::new(),
            asked: Mutex::default(),
            inside: (0..reach.count()).map(|_| Mutex::default()).collect(),
            read: (0..reach.count()).map(|_| Mutex::default()).collect(),
            looked: (0..reach.count()).map(|_| Mutex::default()).collect(),
            leaving: Mutex::default(),
            heard: AtomicU64::new(0),
            took: Mutex::default(),
            memory,
            reach,
            gate,
            buses,
            host,
            stand_in,
        }
    }

    fn ask(&self, asked: settled::Asked) {
        lock(&self.asked).push(asked);
        // Once home is gone nothing is wanted any more.
        let _ = self.memory.want();
    }

    /// A processor here sent `vector` to processor `id`, which is at home.
    pub fn interrupt(&self, id: u8, vector: u8) {
        self.ask(interrupt(id, vector));
    }

    /// Processor `id` goes home with the next settlement that finds it between two
    /// interrupts.
    pub fn send_home(&self, id: u8) {
        lock(&self.leaving).insert(id);
        let _ = self.memory.want();
    }

    /// One more of home's interrupts was given to a processor here.
    pub fn heard(&self) {
        self.heard.fetch_add(1, Ordering::SeqCst);
    }

    /// Processor `id` reaches for a device, whose answer `answer` waits for: home
    /// hears of it with what the processor was when it did. A write is done by then
    /// as far as the processor knows; of a read it has not begun. Gives what was found,
    /// and the next part of the access, if it has one.
    pub fn reach(
        &self,
        id: u8,
        vcpu: &mut VcpuFd,
        access: &Access,
        answer: impl FnOnce() -> Option<Vec<u8>>,
    ) -> anyhow::Result<(Option<Vec<u8>>, Option<Access>)> {
        let next = access.write.then(|| finish(vcpu)).flatten();
        let inside = &self.inside[usize::from(id)];
        *lock(inside) = Some(arch::save_moment(vcpu, &self.host)?);
        // Asked for before the processor rests, so that no settlement has it past the
        // access without the access: a write is done as far as the processor knows.
        self.ask(said(id, access));
        self.gate.rest(usize::from(id));
        let answered = answer();
        self.gate.go_on(usize::from(id));
        *lock(inside) = None;
        Ok((answered, next))
    }

    /// Processor `id` has been held still: it reads itself on its own thread, so that
    /// many take no longer than one. A stand-in has nothing to read.
    pub fn read(&self, id: usize, vcpu: &VcpuFd) {
        if self.buses.places.is_elsewhere(id) {
            return;
        }
        // One that cannot be read now is read again, and says why, in the settlement.
        *lock(&self.read[id]) = arch::save_registers(vcpu, &self.host).ok();
    }

    /// None of the processors runs: `id` reads what others may have changed of it, and what
    /// it wrote, on its own thread as well.
    pub fn look(&self, id: usize, vcpu: &VcpuFd) {
        // One that cannot be taken is taken again, and says why, in the settlement.
        let _ = self.written.as_ref().map(|written| written.take_of(id));
        *lock(&self.looked[id]) = self.looks(id, vcpu).ok();
    }

    fn looks(&self, id: usize, vcpu: &VcpuFd) -> anyhow::Result<Looked> {
        if self.buses.places.is_elsewhere(id) {
            return Ok(Looked::Sent(between::sent(vcpu)?));
        }
        let read = lock(&self.read[id]).take();
        let mut state = match read {
            Some(read) => read,
            None => arch::save_registers(vcpu, &self.host)?,
        };
        arch::save_controller(vcpu, &mut state)?;
        Ok(Looked::Whole(Box::new(state)))
    }

    /// Settles whenever that is wanted, until home is gone.
    pub fn run(&self) -> anyhow::Result<()> {
        let mut again_in = AGAIN;
        loop {
            match self.memory.wanted() {
                Ok(()) => {}
                Err(error) if is_gone(&error) => {
                    tracing::info!(settled = %lock(&self.took), "the machine settled");
                    return Ok(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("the memory cannot settle"),
            }
            let began = Instant::now();
            // Counted before any processor is read: what has come by now is in them.
            let heard = self.heard.load(Ordering::SeqCst);
            let kept = self.reach.take_all(|vcpus| {
                lock(&self.took).stopping += began.elapsed();
                self.settle(vcpus, heard)
            })??;
            if kept {
                // A processor home wants back handles an interrupt: soon it will not. One
                // that waits for pages of home's meanwhile is given longer each time.
                std::thread::sleep(again_in);
                again_in = (again_in * 2).min(AGAIN_AT_MOST);
                let _ = self.memory.want();
            } else {
                again_in = AGAIN;
            }
        }
    }

    /// Settles, every processor here held still, home having sent `heard` interrupts
    /// before that. Says whether one that is to go home could not yet.
    fn settle(&self, vcpus: &[Vcpu], heard: u64) -> anyhow::Result<bool> {
        let began = Instant::now();
        self.gate.all_turn();
        let mut settled = saved::Settled {
            heard,
            asked: std::mem::take(&mut *lock(&self.asked)),
            ..Default::default()
        };
        let mut kept = false;
        for (id, vcpu) in (0u8..).zip(vcpus) {
            let looked = lock(&self.looked[usize::from(id)]).take();
            if self.buses.places.is_elsewhere(usize::from(id)) {
                // What was sent to it here and its stand-in has not told of yet.
                let sent = match looked {
                    Some(Looked::Sent(sent)) => sent,
                    _ => between::sent(&lock(vcpu))?,
                };
                settled
                    .asked
                    .extend(sent.into_iter().map(|vector| interrupt(id, vector)));
                continue;
            }
            let inside = lock(&self.inside[usize::from(id)]).clone();
            if let Some(mut state) = inside {
                // Its thread has it until the answer comes; others may have interrupted it
                // since it reached for the device, and take that for done.
                arch::save_controller(&self.twins[usize::from(id)], &mut state)?;
                self.untold.tell(id, &mut state);
                settled.processors.push(settled::Borrowed {
                    id: id.into(),
                    state: Some(state),
                    inside: true,
                    returned: false,
                });
                kept |= lock(&self.leaving).contains(&id);
                continue;
            }
            let vcpu = lock(vcpu);
            let looked = match looked {
                Some(looked) => looked,
                // It could not: read here, that says why.
                None => self.looks(usize::from(id), &vcpu)?,
            };
            let Looked::Whole(mut state) = looked else {
                anyhow::bail!("processor {id} is here, and read itself as its stand-in");
            };
            self.untold.tell(id, &mut state);
            let mut leaving = lock(&self.leaving);
            let returned = leaving.contains(&id) && between::between_interrupts(&vcpu)?;
            kept |= leaving.contains(&id) && !returned;
            if returned {
                let sent = between::sent(&vcpu)?;
                settled
                    .asked
                    .extend(sent.into_iter().map(|vector| interrupt(id, vector)));
                self.buses.places.set_elsewhere(id, true);
                stand_in::begin(&vcpu, id, self.stand_in)?;
                self.wake.get().map_or(Ok(()), |wake| wake(id))?;
                leaving.remove(&id);
            }
            settled.processors.push(settled::Borrowed {
                id: id.into(),
                state: Some(*state),
                inside: false,
                returned,
            });
        }
        let bytes = settled.encode_to_vec();
        let read = began.elapsed();
        let mut pages = lock(&self.pages);
        pages.clear();
        if let Some(written) = &self.written {
            written.take(&mut pages)?;
        }
        let done = self.memory.settle_logged(&bytes, &pages);
        drop(pages);
        {
            let mut took = lock(&self.took);
            took.times += 1;
            took.reading += read;
            took.paging += began.elapsed().saturating_sub(read);
        }
        match done {
            Ok(_) => Ok(kept),
            // Home is gone: there is no one to settle with.
            Err(error) if is_gone(&error) => Ok(false),
            Err(error) => Err(error).context("the memory did not settle"),
        }
    }
}

/// What home goes on with if the lender is lost.
#[derive(Default)]
pub struct Kept {
    /// The borrowed processors as they last settled, or as they were lent: and
    /// whether each was in the middle of an access then.
    pub processors: std::collections::BTreeMap<u8, (saved::Processor, bool)>,
    /// The interrupts sent to them that the lender has not said it heard, after
    /// `forgotten` that it has.
    sent: std::collections::VecDeque<(u8, u8)>,
    forgotten: u64,
    /// What the last access of each found, until it is known to have it.
    pub found: std::collections::BTreeMap<u8, Access>,
}

impl Kept {
    /// An interrupt is sent to a processor that is with the lender.
    pub fn send(&mut self, id: u8, vector: u8) {
        self.sent.push_back((id, vector));
    }

    /// The lender had heard the first `heard` interrupts when it settled.
    pub fn heard(&mut self, heard: u64) {
        let more = usize::try_from(heard.saturating_sub(self.forgotten)).unwrap_or(usize::MAX);
        self.sent.drain(..more.min(self.sent.len()));
        self.forgotten = self.forgotten.max(heard);
    }

    /// The interrupts the lender has not said it heard, once every processor is home:
    /// those that were on their way when the last came back, and home let go.
    pub fn unheard(&mut self) -> Vec<(u8, u8)> {
        self.sent.drain(..).collect()
    }

    /// The vectors processor `id` may not have had.
    pub fn owed(&self, id: u8) -> Vec<u8> {
        self.sent
            .iter()
            .filter_map(|(to, vector)| (*to == id).then_some(*vector))
            .collect()
    }

    /// A processor is as it settled.
    pub fn settle(&mut self, id: u8, state: saved::Processor, inside: bool) {
        if !inside {
            self.found.remove(&id);
        }
        self.processors.insert(id, (state, inside));
    }

    /// A processor is here again.
    pub fn returned(&mut self, id: u8) {
        self.processors.remove(&id);
        self.found.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_is_owed_until_the_lender_says_it_heard_it() {
        let mut kept = Kept::default();
        for (id, vector) in [(2, 40), (3, 41), (2, 42)] {
            kept.send(id, vector);
        }
        assert_eq!(kept.owed(2), [40, 42]);
        kept.heard(2);
        assert_eq!(kept.owed(2), [42]);
        assert!(kept.owed(3).is_empty());
        // A settlement says how many in all, and may say no more than the last did.
        kept.heard(2);
        assert_eq!(kept.owed(2), [42]);
        kept.send(3, 50);
        kept.heard(4);
        assert!(kept.owed(2).is_empty() && kept.owed(3).is_empty());
    }

    #[test]
    fn an_interrupt_on_its_way_as_the_last_processor_comes_home_is_not_lost() {
        let mut kept = Kept::default();
        kept.settle(2, saved::Processor::default(), false);
        kept.send(2, 40);
        kept.send(2, 41);
        kept.heard(1);
        kept.returned(2);
        assert_eq!(kept.unheard(), [(2, 41)]);
        assert!(kept.unheard().is_empty(), "once");
    }

    #[test]
    fn what_an_access_found_is_kept_while_the_processor_is_inside_it() {
        let read = Access {
            space: Space::Port,
            address: 0x3f8,
            data: vec![65],
            write: false,
        };
        let mut kept = Kept::default();
        kept.settle(1, saved::Processor::default(), true);
        kept.found.insert(1, read.clone());
        kept.settle(1, saved::Processor::default(), true);
        assert_eq!(kept.found.get(&1), Some(&read));
        kept.settle(1, saved::Processor::default(), false);
        assert_eq!(kept.found.get(&1), None);
    }

    #[test]
    fn an_access_is_settled_as_it_was_asked() {
        for space in [Space::Port, Space::Memory] {
            for write in [true, false] {
                let asked = Access {
                    space,
                    address: 0xc000_1000,
                    data: vec![1, 2, 3, 4],
                    write,
                };
                let Some(settled::asked::What::Access(found)) = said(3, &asked).what else {
                    panic!("an access is said as one");
                };
                assert_eq!(found.id, 3);
                assert_eq!(access(found), asked);
            }
        }
    }
}
