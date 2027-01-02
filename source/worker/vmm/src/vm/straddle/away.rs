//! The half of a straddling machine on the server that lends it processors: its
//! processors and its memory, and no device. Whatever a processor here asks of a
//! device is asked at home.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use virtax_host_module::{Memory, MemoryName};

use super::clock::{self, Moment};
use super::joint::{Joint, Program, Side, rate};
use super::settle::{self, Settler};
use super::stolen::{self, Untold};
use super::wire::{Heard, Message, Said, ends};
use super::written::{self, Written};
use super::{How, Secret, between, stand_in, welcome};
use crate::assets::Mapping;
use crate::proto::saved;
use crate::vm::bus::{Bus, lock};
use crate::vm::places::{Access, AtHome, Places};
use crate::vm::vcpu::{Buses, Gate, Hypervisor, Processors, Wanted, answer};
use crate::vm::{Backing, Ending, arch, memory};

/// How long home has to come once the lending is agreed.
const COMES_WITHIN: Duration = Duration::from_secs(30);

/// What the processors here wait for from home.
#[derive(Default)]
struct Answers {
    waited: Mutex<Waited>,
    changed: Condvar,
}

#[derive(Default)]
struct Waited {
    /// Each processor's answer, once it is here.
    given: Vec<Option<Vec<u8>>>,
    /// Home is gone, and answers nothing more.
    gone: bool,
}

impl Answers {
    fn give(&self, id: u8, data: Vec<u8>) {
        if let Some(slot) = lock(&self.waited).given.get_mut(usize::from(id)) {
            *slot = Some(data);
        }
        self.changed.notify_all();
    }

    /// What was answered to processor `id`, waited for: none once home is gone.
    fn wait(&self, id: usize) -> Option<Vec<u8>> {
        let mut waited = lock(&self.waited);
        loop {
            if let Some(answer) = waited.given.get_mut(id)?.take() {
                return Some(answer);
            }
            if waited.gone {
                return None;
            }
            waited = self
                .changed
                .wait(waited)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn gone(&self) {
        lock(&self.waited).gone = true;
        self.changed.notify_all();
    }
}

/// The devices as a processor here reaches them.
struct Far {
    said: Said,
    answers: Arc<Answers>,
    /// Where the machine settles: home hears of an access with a settlement.
    settler: Arc<OnceLock<Weak<Settler>>>,
    untold: Arc<Untold>,
}

impl Far {
    fn ask(
        &self,
        id: usize,
        vcpu: &mut VcpuFd,
        access: &Access,
    ) -> anyhow::Result<(Option<Vec<u8>>, Option<Access>)> {
        let wait = || self.answers.wait(id);
        let id = u8::try_from(id)?;
        if let Some(settler) = self.settler.get() {
            let settler = settler
                .upgrade()
                .context("the machine's half here is ending")?;
            return settler.reach(id, vcpu, access, wait);
        }
        self.said.say(&Message::Access {
            id,
            access: access.clone(),
        })?;
        // The next part of it, if it has one, is found as the processor runs on.
        Ok((wait(), None))
    }
}

impl AtHome for Far {
    fn reach(&self, id: usize, vcpu: &mut VcpuFd, access: Access) {
        let mut left = Some(access);
        while let Some(access) = left {
            // One that cannot be asked for is lost with home, and this half with it.
            let (found, next) = self.ask(id, vcpu, &access).unwrap_or_default();
            if !access.write {
                let found = found.filter(|found| found.len() == access.data.len());
                answer(
                    vcpu,
                    &access,
                    &found.unwrap_or_else(|| vec![0xff; access.data.len()]),
                );
            }
            left = next;
        }
    }

    fn wrote_much(&self, _: usize) {
        if let Some(settler) = self.settler.get().and_then(Weak::upgrade) {
            let _ = settler.memory.want();
        }
        // It is held still for the settlement in a moment.
        std::thread::sleep(Duration::from_micros(50));
    }

    fn stolen(&self, id: usize, said: Option<u64>) -> u64 {
        self.untold.said(id, said)
    }
}

/// What a server lends a machine: until this is dropped, or home is gone.
pub struct Lent {
    address: SocketAddr,
    ended: tokio::sync::watch::Receiver<bool>,
    stop: Arc<Mutex<Option<Said>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Lent {
    /// Waits at `at` for the machine whose home knows `secret`, and lends it
    /// processors over the memory named `memory`, which is as large as the
    /// machine's and empty.
    pub fn begin(
        at: SocketAddr,
        secret: Secret,
        memory: MemoryName,
        assets: Option<Arc<Mapping>>,
    ) -> anyhow::Result<Self> {
        let listener =
            TcpListener::bind(at).with_context(|| format!("cannot wait for a machine at {at}"))?;
        let address = listener.local_addr()?;
        let (telling, ended) = tokio::sync::watch::channel(false);
        let stop = Arc::new(Mutex::new(None));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("virtax-lent".into())
            .spawn(move || {
                match lend(&listener, &secret, &memory, assets, &stopping) {
                    Ok(()) => tracing::info!("the machine is no longer lent processors"),
                    Err(error) => {
                        tracing::error!(
                            error = format!("{error:#}"),
                            "the machine is lent processors no longer"
                        );
                    }
                }
                let _ = telling.send(true);
            })?;
        Ok(Self {
            address,
            ended,
            stop,
            thread: Some(thread),
        })
    }

    /// Where the machine's home is to come.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Whether it is over, and when that changes.
    pub fn ended(&self) -> tokio::sync::watch::Receiver<bool> {
        self.ended.clone()
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        let said = lock(&self.stop).take();
        if let Some(said) = said {
            said.end();
        }
        // One that no home came to ends by itself when its wait is over.
        if let Some(thread) = self.thread.take()
            && (thread.is_finished() || *self.ended.borrow())
        {
            let _ = thread.join();
        }
    }
}

fn lend(
    listener: &TcpListener,
    secret: &Secret,
    name: &MemoryName,
    assets: Option<Arc<Mapping>>,
    stop: &Mutex<Option<Said>>,
) -> anyhow::Result<()> {
    let (talk, links) = welcome(listener, secret, Instant::now() + COMES_WITHIN)?;
    let (said, mut heard) = ends(talk)?;
    *lock(stop) = Some(said.clone());
    let Some(Message::Shape(shape)) = heard.hear()? else {
        anyhow::bail!("home did not say what its machine is");
    };
    let half = Half::make(&shape, name, assets, said.clone(), links)?;
    said.say(&Message::Ready)?;
    let done = half.serve(&mut heard);
    if let Err(error) = &done {
        let _ = said.say(&Message::Ended {
            why: format!("{error:#}"),
        });
    }
    half.end();
    done
}

/// The same processor by a descriptor of its own.
fn twin(vm: &VmFd, vcpu: &VcpuFd) -> anyhow::Result<VcpuFd> {
    let same = vcpu_descriptor(vcpu).try_clone_to_owned()?;
    // SAFETY: the descriptor is a processor's of this very machine, and handed over.
    unsafe { vm.create_vcpu_from_rawfd(same.into_raw_fd()) }
        .context("a processor cannot be had by another descriptor")
}

fn vcpu_descriptor(vcpu: &VcpuFd) -> BorrowedFd<'_> {
    // SAFETY: the processor has its descriptor open for as long as it is borrowed.
    unsafe { BorrowedFd::borrow_raw(vcpu.as_raw_fd()) }
}

/// The machine's half here.
struct Half {
    // Dropped in this order: the processors' threads before what they run on.
    processors: Processors,
    joint: Arc<Joint>,
    answers: Arc<Answers>,
    gate: Arc<Gate>,
    settler: Option<(Arc<Settler>, std::thread::JoinHandle<()>)>,
    khz: u32,
    /// What the machine's counters were set to here last.
    time: Mutex<Option<Moment>>,
    memory: Arc<Memory>,
    _guest: vm_memory::GuestMemoryMmap,
    _walked: Option<memory::Walked>,
    _assets: Option<memory::Shown>,
}

impl Half {
    fn make(
        shape: &saved::Straddled,
        name: &MemoryName,
        assets: Option<Arc<Mapping>>,
        said: Said,
        links: Vec<TcpStream>,
    ) -> anyhow::Result<Self> {
        let first = shape
            .first
            .as_ref()
            .context("home did not say what its processors are")?;
        let cpus = u8::try_from(shape.possible)
            .ok()
            .filter(|cpus| *cpus > 0)
            .context("a machine has 1 to 255 processors")?;
        between::can_be_handed(first)?;
        let kvm = Kvm::new().context("cannot open KVM")?;
        let host = arch::Host::new(&kvm)?;
        let vm = Arc::new(kvm.create_vm().context("cannot create a virtual machine")?);
        let made = memory::make(&Backing::Module(name.clone()), shape.memory, shape.growth)?;
        let held = made.growth.as_ref().map_or(0, |growth| growth.size);
        anyhow::ensure!(
            held == shape.growth,
            "the memory {name} is not as large as the machine's"
        );
        let memory = made
            .giver
            .module()
            .context("a straddling machine's memory is the host module's")?;
        // Said before the machine has processors, or KVM takes it no more.
        let logged = shape.settles && written::turn_on(&vm);
        match logged {
            true => memory::register_logged(&vm, &made.guest)?,
            false => memory::register(&vm, &made.guest)?,
        }
        let walked = memory::Walked::of(&made.giver, &made.guest, arch::processor_address_bits())?;
        if let Some(walked) = &walked {
            walked.register(&vm)?;
        }
        let room = crate::vm::Room {
            cpus,
            memory: shape.growth,
        };
        let assets = assets
            .map(|mapping| {
                let slot = u32::try_from(vm_memory::GuestMemoryBackend::iter(&made.guest).count())?;
                memory::show_readonly(&vm, slot, mapping, arch::assets(shape.memory, room))
            })
            .transpose()?;
        arch::create(&vm, crate::fitting::InterruptController::GicV3, cpus)?;
        arch::ioapic::hide(&vm).context("the IOAPIC here cannot be hidden")?;
        stolen::hide(&vm)?;
        let program = Arc::new(Program::put(&vm, cpus, shape.stand_in)?);
        let vcpus = (0..cpus)
            .map(|id| {
                let vcpu = vm
                    .create_vcpu(u64::from(id))
                    .with_context(|| format!("cannot make processor {id}"))?;
                arch::processor_as(&vcpu, first, id, cpus)?;
                between::turn_on(&vcpu, id, first)?;
                stand_in::begin(&vcpu, id, shape.stand_in)?;
                Ok(vcpu)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let written = logged
            .then(|| Written::of(&vm, &vcpus, &made.guest))
            .transpose()?;
        let twins = vcpus
            .iter()
            .map(|vcpu| twin(&vm, vcpu))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let how = How {
            settles: shape.settles,
            logged,
            ..How::default()
        };
        memory
            .across(&how.across(false, 0), &links)
            .context("the host module cannot have the memory lie on two servers")?;

        let answers = Arc::new(Answers::default());
        lock(&answers.waited).given = vec![None; usize::from(cpus)];
        let settling = Arc::new(OnceLock::new());
        let untold = Arc::new(Untold::new(cpus));
        let places = Places::with_devices_at(Box::new(Far {
            said: said.clone(),
            answers: answers.clone(),
            settler: settling.clone(),
            untold: untold.clone(),
        }));
        for id in 0..cpus {
            places.set_elsewhere(id, true);
        }
        let buses = Arc::new(Buses {
            ports: Bus::default(),
            memory: Bus::default(),
            psci: arch::Psci,
            places,
            readonly: Vec::new(),
            // A machine that runs a hypervisor of its own borrows nothing (home.rs).
            hypervisor: Hypervisor::new(false, false),
        });
        let gate = Arc::new(Gate::new(Wanted::Run, vec![true; usize::from(cpus)]));
        let (endings, mut ended) = tokio::sync::mpsc::unbounded_channel();
        let processors = Processors::start(gate.clone(), vcpus, buses.clone(), endings)?;
        let telling = said.clone();
        std::thread::Builder::new()
            .name("virtax-ended".into())
            .spawn(move || {
                while let Some(ending) = ended.blocking_recv() {
                    let why = match ending {
                        Ending::Crash(why) => why,
                        Ending::Reset | Ending::PowerOff => String::new(),
                    };
                    let _ = telling.say(&Message::Ended { why });
                }
            })?;
        let joint = Arc::new(Joint {
            side: Side::Lender(untold.clone()),
            lender: 0,
            vm,
            reach: processors.reach(),
            buses,
            said,
            program,
            host,
        });
        for id in 0..cpus {
            joint.interrupt(id, stand_in::WAKE)?;
        }
        let settler = match shape.settles {
            true => {
                let settler = Arc::new(Settler::new(settle::Parts {
                    memory: memory.clone(),
                    reach: processors.reach(),
                    gate: gate.clone(),
                    buses: joint.buses.clone(),
                    host: arch::Host::new(&kvm)?,
                    stand_in: shape.stand_in,
                    written,
                    twins,
                    untold,
                }));
                let _ = settling.set(Arc::downgrade(&settler));
                let waking = Arc::downgrade(&joint);
                let _ = settler.wake.set(Box::new(move |id| {
                    waking
                        .upgrade()
                        .map_or(Ok(()), |joint| joint.interrupt(id, stand_in::WAKE))
                }));
                let reading = Arc::downgrade(&settler);
                gate.at_rest(move |id, vcpu| {
                    if let Some(settler) = reading.upgrade() {
                        settler.read(id, vcpu);
                    }
                });
                let looking = Arc::downgrade(&settler);
                gate.in_turn(move |id, vcpu| {
                    if let Some(settler) = looking.upgrade() {
                        settler.look(id, vcpu);
                    }
                });
                let telling = settler.clone();
                joint.buses.places.tell(
                    0,
                    Some(Arc::new(move |id, vector| {
                        telling.interrupt(id, vector);
                    })),
                );
                let (running, said) = (settler.clone(), joint.said.clone());
                let thread = std::thread::Builder::new()
                    .name("virtax-settle".into())
                    .spawn(move || {
                        if let Err(error) = running.run() {
                            tracing::error!(
                                error = format!("{error:#}"),
                                "the machine settles no more"
                            );
                            said.end();
                        }
                    })?;
                Some((settler, thread))
            }
            false => {
                joint.follow();
                None
            }
        };
        Ok(Self {
            processors,
            joint,
            answers,
            gate,
            settler,
            khz: first.tsc_khz,
            time: Mutex::default(),
            memory,
            _guest: made.guest,
            _walked: walked,
            _assets: assets,
        })
    }

    /// Does what home says until it is gone.
    fn serve(&self, heard: &mut Heard) -> anyhow::Result<()> {
        while let Some(message) = heard.hear().context("home cannot be heard")? {
            match message {
                Message::Interrupt { id, vector } => {
                    self.joint.interrupt(id, vector)?;
                    if let Some((settler, _)) = &self.settler {
                        settler.heard();
                    }
                }
                Message::Answer { id, data } => self.answers.give(id, data),
                Message::Processor { id, state } => {
                    self.joint.take_in(id, &state)?;
                    tracing::info!(processor = id, "a processor of the machine runs here");
                }
                Message::Return { id } => match &self.settler {
                    Some((settler, _)) => settler.send_home(id),
                    None => self.joint.give(id, |_| Ok(()))?,
                },
                Message::Ping { sent } => {
                    let read = clock::counter();
                    self.joint.said.say(&Message::Pong { sent, read })?;
                }
                Message::Clock {
                    counter,
                    guest,
                    clock,
                    within,
                } => {
                    self.set_time(Moment { counter, guest }, clock, within)?;
                    self.joint.said.say(&Message::Ready)?;
                }
                other => anyhow::bail!("home said what only a lender says: {other:?}"),
            }
        }
        Ok(())
    }

    /// Sets the machine's counters and clock here to what they are at home, which is
    /// known to `within` some ticks: unless they are that near already. Every
    /// processor's is set to the very same, all of them held still: KVM gives a
    /// machine one clock only while its processors count alike.
    fn set_time(&self, wanted: Moment, clock: u64, within: u64) -> anyhow::Result<()> {
        let rate = rate()?;
        let khz = if self.khz == 0 { rate } else { self.khz };
        let mut time = lock(&self.time);
        let wrong = time.map(|set| {
            let is = set.guest_at(wanted.counter, khz, rate);
            wanted.guest.wrapping_sub(is).cast_signed()
        });
        if wrong.is_some_and(|wrong| wrong.unsigned_abs() <= within) {
            return Ok(());
        }
        self.joint.reach.take_all(|vcpus| {
            let still = clock::counter();
            // One in the middle of an access waits for an answer that only comes once
            // this is done: the time is set the next time it is told.
            let held: Option<Vec<_>> = vcpus.iter().map(|vcpu| vcpu.try_lock().ok()).collect();
            let Some(held) = held else {
                return Ok(());
            };
            let should = clock::offset_for(&held[0], wanted, khz, rate)?;
            // The first time none of the machine's processors has run here yet.
            let back = match wrong {
                None => 0,
                Some(wrong) => clock::step(wrong, clock::counter() - still) - wrong,
            };
            for vcpu in &held {
                clock::set_offset(vcpu, should.wrapping_add_signed(back))?;
            }
            let nanos = i128::from(back) * 1_000_000 / i128::from(khz.max(1));
            clock::set_clock(
                &self.joint.vm,
                clock.wrapping_add_signed(nanos as i64),
                wanted.counter,
                rate,
            )?;
            *time = Some(Moment {
                guest: wanted.guest.wrapping_add_signed(back),
                ..wanted
            });
            tracing::debug!(wrong, back, "the machine's time is set here");
            Ok(())
        })?
    }

    fn end(self) {
        self.answers.gone();
        // A processor that waits for a page of home's is let go of by the
        // memory's end before its thread is waited for.
        self.gate.set(Wanted::Stop);
        self.processors.kick();
        if let Err(error) = self.memory.gather(0) {
            tracing::warn!(%error, "the memory of a machine that was lent processors is not let go");
        }
        self.joint.buses.places.tell(0, None);
        if let Some((_, thread)) = self.settler {
            let _ = thread.join();
        }
        drop(self.processors);
    }
}
