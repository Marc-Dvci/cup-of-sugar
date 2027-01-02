//! The half of a straddling machine at its home, which has its devices, lends
//! its processors out one by one and has them back, and goes on without the lender
//! when that is lost ([`super::settle`]).

use std::collections::HashMap;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use kvm_ioctls::VmFd;
use prost::Message as _;
use tokio::sync::mpsc::UnboundedSender;
use virtax_host_module::{Crossings, Memory};
use vm_memory::GuestMemoryMmap;

use super::clock::{self, Moment, Quickest};
use super::joint::{Joint, Program, Side, rate};
use super::settle::{self, Kept, is_gone};
use super::wire::{Heard, Message, Said, ends};
use super::{How, Secret, between, come};
use crate::proto::saved::{self, settled};
use crate::vm::bus::lock;
use crate::vm::interrupts::Routes;
use crate::vm::places::Access;
use crate::vm::vcpu::{Buses, Reach};
use crate::vm::{Ending, Fault, Room, arch};

/// How long the lender has for anything it is asked.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
/// How many times the lender's counter is asked for before the quickest answer
/// is taken.
const PINGS: usize = 40;
/// How often it is asked again, and how many times then.
const DRIFTS: Duration = Duration::from_millis(250);
const PINGS_AGAIN: usize = 6;
/// How often the lender is asked whether it is there, and how long it may say
/// nothing before it is taken for lost. That costs the machine no more than the
/// borrowed processors, so it need not be patient.
const BEAT: Duration = Duration::from_millis(100);
const SILENT: Duration = Duration::from_secs(1);

/// What the lender has said, for who waits for it.
struct Told {
    ready: u32,
    /// The processors that run with the lender.
    lent: Vec<bool>,
    pings: Quickest,
    pongs: usize,
    last_pong: Instant,
    /// The machine goes on without the lender: no processor goes there any more.
    lost: bool,
    /// The lender says nothing more.
    gone: bool,
    /// Nothing of the machine is with the lender, nor ever will be again.
    over: bool,
}

struct Hears {
    told: Mutex<Told>,
    changed: Condvar,
}

impl Hears {
    fn tell(&self, change: impl FnOnce(&mut Told)) {
        change(&mut lock(&self.told));
        self.changed.notify_all();
    }

    /// Processor `id` goes to the lender, unless that was lost by now: one that went after
    /// the others were taken back would run nowhere.
    fn goes(&self, id: u8) -> anyhow::Result<()> {
        let mut told = lock(&self.told);
        anyhow::ensure!(!told.lost && !told.gone, "the lending server is gone");
        told.lent[usize::from(id)] = true;
        drop(told);
        self.changed.notify_all();
        Ok(())
    }

    /// No processor goes to the lender from now on.
    fn goes_no_more(&self) {
        self.tell(|told| told.lost = true);
    }

    fn wait(&self, what: &str, done: impl Fn(&Told) -> bool) -> anyhow::Result<()> {
        let told = lock(&self.told);
        let (told, _) = self
            .changed
            .wait_timeout_while(told, ANSWERS_WITHIN, |told| !told.gone && !done(told))
            .unwrap_or_else(PoisonError::into_inner);
        anyhow::ensure!(done(&told) || !told.gone, "the lending server is gone");
        anyhow::ensure!(done(&told), "the lending server did not {what} in time");
        Ok(())
    }
}

/// All that joins home to the lender, to be cut when the lender is lost.
struct Ties {
    links: Vec<TcpStream>,
    said: Said,
    cut: AtomicBool,
}

impl Ties {
    /// The lender is lost, whether it is there or not: nothing it says or changes
    /// from now on is the machine's.
    fn cut(&self, why: &str) {
        if self.cut.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::warn!(why, "the lending server is taken for lost");
        for link in &self.links {
            let _ = link.shutdown(Shutdown::Both);
        }
        self.said.end();
    }
}

type Lost = Box<dyn Fn(&[u8]) + Send>;

/// What of a machine its home half needs.
pub struct Parts {
    pub vm: Arc<VmFd>,
    pub reach: Reach,
    pub buses: Arc<Buses>,
    pub routes: Arc<Routes>,
    pub memory: Arc<Memory>,
    pub guest: GuestMemoryMmap,
    pub host: arch::Host,
    pub endings: UnboundedSender<Ending>,
    pub size: u64,
    pub room: Room,
    /// Which of the machine's lenders this is, none else having the number now, and its name.
    pub lender: u8,
    pub from: String,
    /// The stand-ins' program, where the machine has another lender already.
    pub program: Option<Arc<Program>>,
    /// Told of the processors that were with a lender that was lost, once they run
    /// here.
    pub lost: Lost,
}

pub struct Home {
    from: String,
    joint: Arc<Joint>,
    memory: Arc<Memory>,
    hears: Arc<Hears>,
    ties: Arc<Ties>,
    /// Where the machine settles: what it goes on with if the lender is lost.
    kept: Option<Arc<Mutex<Kept>>>,
    /// Every processor and page is here, and the lender let go of on purpose.
    letting_go: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    finished: bool,
}

impl Home {
    /// Has the machine straddle this server and the one that waits at `address`
    /// for who knows `secret`. None of its processors is there yet.
    pub fn begin(
        parts: Parts,
        address: SocketAddr,
        secret: &Secret,
        how: &How,
    ) -> anyhow::Result<Self> {
        let Parts {
            vm,
            reach,
            buses,
            routes,
            memory,
            guest,
            host,
            endings,
            size,
            room,
            lender,
            from,
            program,
            lost,
        } = parts;
        anyhow::ensure!(
            !buses.hypervisor.seen(),
            "the machine runs a hypervisor of its own, and what its processors hold of that cannot be lent"
        );
        let (talk, links) = come(address, secret, how.links)?;
        let (said, heard) = ends(talk)?;
        let at = arch::stand_ins(size, room);
        let first = reach.take(0, between::is_started, |vcpu| {
            arch::save_processor(vcpu, &host)
        })?;
        between::can_be_handed(&first)?;
        said.say(&Message::Shape(Box::new(saved::Straddled {
            memory: size,
            growth: room.memory,
            possible: u32::from(room.cpus),
            stand_in: at,
            first: Some(first),
            settles: how.settles,
        })))?;
        let program = match program {
            Some(program) => program,
            None => Arc::new(Program::put(&vm, room.cpus, at)?),
        };
        let joint = Arc::new(Joint {
            side: Side::Home(guest),
            lender,
            program,
            vm,
            reach,
            buses,
            said: said.clone(),
            host,
        });
        let hears = Arc::new(Hears {
            told: Mutex::new(Told {
                ready: 0,
                lent: vec![false; usize::from(room.cpus)],
                pings: Quickest::default(),
                pongs: 0,
                last_pong: Instant::now(),
                lost: false,
                gone: false,
                over: false,
            }),
            changed: Condvar::new(),
        });
        let ties = Arc::new(Ties {
            links: links
                .iter()
                .map(TcpStream::try_clone)
                .collect::<Result<_, _>>()?,
            said,
            cut: AtomicBool::new(false),
        });
        memory
            .across(&how.across(true, lender), &links)
            .context("the host module cannot have the memory lie on two servers")?;
        // From here on the memory is gathered however this ends.
        let mut home = Self {
            from,
            joint: joint.clone(),
            memory: memory.clone(),
            hears: hears.clone(),
            ties: ties.clone(),
            kept: how.settles.then(Arc::default),
            letting_go: Arc::default(),
            threads: Vec::new(),
            finished: false,
        };
        let telling = match &home.kept {
            None => {
                joint.follow();
                None
            }
            Some(kept) => {
                joint.follow_and_keep(kept.clone());
                Some(Telling {
                    from: home.from.clone(),
                    joint: joint.clone(),
                    memory,
                    routes,
                    hears: hears.clone(),
                    ties: ties.clone(),
                    kept: kept.clone(),
                    letting_go: home.letting_go.clone(),
                    lost,
                    endings: endings.clone(),
                })
            }
        };
        let hearing = Hearing {
            joint,
            hears,
            endings: endings.clone(),
            ties: telling.is_some().then(|| ties.clone()),
        };
        home.thread("virtax-straddle", move || hearing.run(heard))?;
        home.hears
            .wait("make its half of the machine", |told| told.ready >= 1)?;
        let time = Time {
            joint: home.joint.clone(),
            hears: home.hears.clone(),
            khz: home.joint.reach.take(
                0,
                |_| Ok(true),
                |vcpu| Ok(vcpu.get_tsc_khz().unwrap_or(0)),
            )?,
            moment: home.joint.moment(0)?,
        };
        let took = time.tell(PINGS)?;
        tracing::info!(
            within_us = took * 500 / u64::from(rate()?).max(1),
            "the lending server has the machine's time"
        );
        home.thread("virtax-time", move || time.keep())?;
        if let Some(telling) = telling {
            let hears = home.hears.clone();
            home.thread("virtax-told", move || telling.run())?;
            home.hears.tell(|told| told.last_pong = Instant::now());
            home.thread("virtax-beat", move || beat(&hears, &ties))?;
        }
        Ok(home)
    }

    fn thread(&mut self, name: &str, run: impl FnOnce() + Send + 'static) -> anyhow::Result<()> {
        let thread = std::thread::Builder::new().name(name.into()).spawn(run)?;
        self.threads.push(thread);
        Ok(())
    }

    /// Lends processor `id` out: it runs with the lender once this returns.
    pub fn lend(&self, id: u8) -> anyhow::Result<()> {
        if self.lent().contains(&id) {
            return Ok(());
        }
        let began = Instant::now();
        let given = self.joint.give(id, |state| {
            self.hears.goes(id)?;
            if let Some(kept) = &self.kept {
                lock(kept).settle(id, state.clone(), false);
            }
            Ok(())
        });
        if given.is_err() && !self.joint.buses.places.is_elsewhere(id.into()) {
            // It stays here: whoever takes the others back does not wait for it.
            self.hears.tell(|told| told.lent[usize::from(id)] = false);
            if let Some(kept) = &self.kept {
                lock(kept).returned(id);
            }
        }
        given?;
        tracing::info!(
            processor = id,
            took_us = began.elapsed().as_micros(),
            "a processor of the machine is borrowed"
        );
        Ok(())
    }

    /// Has processor `id` back.
    pub fn have_back(&self, id: u8) -> anyhow::Result<()> {
        if !self.lent().contains(&id) {
            return Ok(());
        }
        let began = Instant::now();
        self.joint.said.say(&Message::Return { id })?;
        self.hears
            .wait("give a processor back", |told| !told.lent[usize::from(id)])?;
        tracing::info!(
            processor = id,
            took_us = began.elapsed().as_micros(),
            "a borrowed processor is back"
        );
        Ok(())
    }

    /// Which of the machine's lenders this is.
    pub fn lender(&self) -> u8 {
        self.joint.lender
    }

    /// The lender's name.
    pub fn from(&self) -> &str {
        &self.from
    }

    /// The stand-ins' program, for the machine's next lender.
    pub fn program(&self) -> Arc<Program> {
        self.joint.program.clone()
    }

    /// The processors that run with the lender.
    pub fn lent(&self) -> Vec<u8> {
        lent(&lock(&self.hears.told))
    }

    /// Whether nothing of the machine is with the lender any more, which was lost.
    pub fn is_over(&self) -> bool {
        lock(&self.hears.told).over
    }

    /// Of a machine whose lender was lost: returns once nothing of it is there any
    /// more, and it has let go of the processors it had borrowed. At once of any other.
    pub fn wait_over(&self, patience: Duration) {
        let told = lock(&self.hears.told);
        let _ = self
            .hears
            .changed
            .wait_timeout_while(told, patience, |told| told.gone && !told.over)
            .unwrap_or_else(PoisonError::into_inner);
    }

    pub fn crossings(&self) -> std::io::Result<Crossings> {
        self.memory.crossings(self.joint.lender.into())
    }

    /// Has every processor and every page back: the machine is all here again.
    pub fn end(mut self) -> anyhow::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        let began = Instant::now();
        self.finished = true;
        // The memory is only gathered once nothing of the machine runs there.
        let back = self
            .lent()
            .into_iter()
            .try_for_each(|id| self.have_back(id));
        let whole = match (&self.kept, &back) {
            // What does not come back is run here, as it last settled.
            (Some(_), Err(error)) => {
                self.ties.cut(&format!("{error:#}"));
                Ok(())
            }
            _ => {
                if back.is_err() {
                    self.joint.said.end();
                }
                self.letting_go.store(back.is_ok(), Ordering::SeqCst);
                self.gather()
            }
        };
        self.joint.said.end();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.joint.buses.places.tell(self.joint.lender, None);
        whole?;
        if self.kept.is_none() {
            back?;
        }
        tracing::info!(
            took_ms = began.elapsed().as_millis(),
            "the machine is all here again"
        );
        Ok(())
    }

    fn gather(&self) -> anyhow::Result<()> {
        let missing = match self.memory.gather(self.joint.lender.into()) {
            // The lender was lost meanwhile, and the memory gathered then.
            Err(error) if self.kept.is_some() && is_gone(&error) => 0,
            gathered => gathered.context("cannot have the memory back")?,
        };
        anyhow::ensure!(
            missing == 0,
            "{missing} pages of the machine's memory went with the lending server"
        );
        Ok(())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if !self.finished
            && let Err(error) = self.finish()
        {
            tracing::error!(
                error = format!("{error:#}"),
                "the machine did not come together again"
            );
        }
    }
}

fn lent(told: &Told) -> Vec<u8> {
    (0u8..=u8::MAX)
        .zip(&told.lent)
        .filter_map(|(id, lent)| lent.then_some(id))
        .collect()
}

/// Keeps the machine's time on the lender what it is here.
struct Time {
    joint: Arc<Joint>,
    hears: Arc<Hears>,
    /// How fast the machine's counter runs, or 0 when it is as fast as the server's.
    khz: u32,
    /// What it was at one moment: it is never set here.
    moment: Moment,
}

impl Time {
    /// Tells the lender what the machine's time is there, by the quickest of `pings`
    /// questions, and says how long that took.
    fn tell(&self, pings: usize) -> anyhow::Result<u64> {
        self.hears.tell(|told| {
            told.pings = Quickest::default();
            told.pongs = 0;
        });
        for ping in 0..pings {
            let sent = clock::counter();
            self.joint.said.say(&Message::Ping { sent })?;
            self.hears.wait("say its time", |told| told.pongs > ping)?;
        }
        let found = lock(&self.hears.told).pings.found();
        let (here, there, took) = found.context("the lending server never said its time")?;
        let rate = rate()?;
        let khz = if self.khz == 0 { rate } else { self.khz };
        // One that runs at another rate than the server's is read again: how KVM
        // makes the one of the other is known only nearly.
        let moment = match khz == rate {
            true => self.moment,
            false => self.joint.moment(0)?,
        };
        let (nanos, when) = clock::clock(&self.joint.vm)?;
        let since = i128::from(here) - i128::from(when);
        let clock = nanos.wrapping_add_signed((since * 1_000_000 / i128::from(rate)) as i64);
        let ready = lock(&self.hears.told).ready;
        self.joint.said.say(&Message::Clock {
            counter: there,
            guest: moment.guest_at(here, khz, rate),
            clock,
            within: took / 2 * u64::from(khz) / u64::from(rate).max(1),
        })?;
        self.hears
            .wait("take the machine's time", |told| told.ready > ready)?;
        Ok(took)
    }

    /// Tells it again and again, until the lender is let go of.
    fn keep(&self) {
        loop {
            let told = lock(&self.hears.told);
            let (told, _) = self
                .hears
                .changed
                .wait_timeout_while(told, DRIFTS, |told| !told.gone && !told.over)
                .unwrap_or_else(PoisonError::into_inner);
            if told.gone || told.over {
                return;
            }
            drop(told);
            if self.tell(PINGS_AGAIN).is_err() {
                // The lender is on its way out, and whoever hears that acts on it.
                return;
            }
        }
    }
}

/// Asks the lender again and again whether it is there: one whose power is cut says
/// nothing of it.
fn beat(hears: &Hears, ties: &Ties) {
    loop {
        let silent = {
            let told = lock(&hears.told);
            let (told, _) = hears
                .changed
                .wait_timeout_while(told, BEAT, |told| !told.gone && !told.over)
                .unwrap_or_else(PoisonError::into_inner);
            if told.gone || told.over {
                return;
            }
            told.last_pong.elapsed()
        };
        if silent > SILENT {
            ties.cut("it says nothing");
            return;
        }
        let sent = clock::counter();
        if ties.said.say(&Message::Ping { sent }).is_err() {
            return;
        }
    }
}

/// Hears what the lender's vmm says, until it is gone.
struct Hearing {
    joint: Arc<Joint>,
    hears: Arc<Hears>,
    endings: UnboundedSender<Ending>,
    /// Where the machine settles, it outlives the lender: else it ends with it.
    ties: Option<Arc<Ties>>,
}

impl Hearing {
    fn run(&self, mut heard: Heard) {
        let mut errands = Errands::new(self.joint.clone(), None);
        let done = loop {
            match heard.hear() {
                Ok(Some(message)) => {
                    if let Err(error) = self.act(message, &mut errands) {
                        break Err(error);
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(anyhow::Error::from(error)),
            }
        };
        match &self.ties {
            Some(ties) => ties.cut(&match &done {
                Ok(()) => "it let go of its connection".to_owned(),
                Err(error) => format!("{error:#}"),
            }),
            None => {
                let crash = |why: &str| {
                    let _ = self.endings.send(Ending::Crash(Fault::Faulted.said(why)));
                };
                self.hears.goes_no_more();
                if let Err(error) = &done {
                    crash(&format!("{error:#}"));
                } else if !lent(&lock(&self.hears.told)).is_empty() {
                    crash("the server that lent it processors is gone, and they with it");
                }
            }
        }
        self.hears.tell(|told| told.gone = true);
    }

    fn act(&self, message: Message, errands: &mut Errands) -> anyhow::Result<()> {
        match message {
            Message::Pong { sent, read } => {
                let now = clock::counter();
                self.hears.tell(|told| {
                    told.pings.heard(sent, read, now);
                    told.pongs += 1;
                    told.last_pong = Instant::now();
                });
            }
            Message::Ready => self.hears.tell(|told| told.ready += 1),
            Message::Ended { why } if !why.is_empty() => anyhow::bail!(why),
            Message::Ended { .. } if self.ties.is_some() => {
                // Home runs it again from where it settled: if the machine means to
                // reset, it will.
                anyhow::bail!("a processor there shut down");
            }
            Message::Ended { .. } => {
                let _ = self.endings.send(Ending::Reset);
            }
            Message::Interrupt { id, vector } if self.ties.is_none() => {
                self.joint.interrupt(id, vector)?;
            }
            Message::Access { id, access } if self.ties.is_none() => errands.run(id, access)?,
            Message::Processor { id, state } if self.ties.is_none() => {
                self.joint.take_in(id, &state)?;
                self.hears.tell(|told| told.lent[usize::from(id)] = false);
            }
            other => anyhow::bail!("the lender said what only home says: {other:?}"),
        }
        Ok(())
    }
}

/// Acts on every settlement as it comes, and goes on alone after the last.
struct Telling {
    from: String,
    joint: Arc<Joint>,
    memory: Arc<Memory>,
    routes: Arc<Routes>,
    hears: Arc<Hears>,
    ties: Arc<Ties>,
    kept: Arc<Mutex<Kept>>,
    letting_go: Arc<AtomicBool>,
    lost: Lost,
    endings: UnboundedSender<Ending>,
}

impl Telling {
    fn run(self) {
        let mut errands = Errands::new(self.joint.clone(), Some(self.kept.clone()));
        let mut bytes = Vec::with_capacity(1 << 20);
        loop {
            let acted = match self.memory.told(self.joint.lender.into(), &mut bytes) {
                Ok(Some(_)) => self.act(&bytes, &mut errands),
                Ok(None) => break,
                Err(error) if is_gone(&error) => break,
                Err(error) => Err(error.into()),
            };
            if let Err(error) = acted {
                self.ties.cut(&format!("{error:#}"));
            }
        }
        // What was settled is done to the last of it, whatever became of the lender.
        errands.finish();
        if self.letting_go.load(Ordering::SeqCst) {
            // Every processor is here: what was still on its way to the lender is for them.
            let unheard = lock(&self.kept).unheard();
            for (id, vector) in unheard {
                if let Err(error) = self.joint.interrupt(id, vector) {
                    tracing::error!(
                        processor = id,
                        vector,
                        error = format!("{error:#}"),
                        "an interrupt that was on its way to the lending server is lost"
                    );
                }
            }
        } else {
            self.ties.cut("the memory's connections to it ended");
            match self.go_on_alone() {
                Ok(ids) => (self.lost)(&ids),
                Err(error) => {
                    // Its borrowed processors run nowhere now: it ends, and says why.
                    let why =
                        format!("the machine cannot go on without the lending server: {error:#}");
                    tracing::error!("{why}");
                    let _ = self.endings.send(Ending::Crash(Fault::Faulted.said(&why)));
                }
            }
        }
        self.hears.tell(|told| {
            told.gone = true;
            told.over = true;
        });
    }

    fn act(&self, bytes: &[u8], errands: &mut Errands) -> anyhow::Result<()> {
        let settled = saved::Settled::decode(bytes).context("a settlement does not read")?;
        let mut returned = Vec::new();
        {
            let mut kept = lock(&self.kept);
            kept.heard(settled.heard);
            for processor in settled.processors {
                let id = u8::try_from(processor.id)?;
                let state = processor
                    .state
                    .context("a processor settled without its state")?;
                if processor.returned {
                    returned.push((id, state));
                } else {
                    kept.settle(id, state, processor.inside);
                }
            }
        }
        for (id, state) in returned {
            self.joint.take_in(id, &state)?;
            lock(&self.kept).returned(id);
            self.hears.tell(|told| told.lent[usize::from(id)] = false);
        }
        for asked in settled.asked {
            match asked.what.context("a settlement asks for nothing")? {
                settled::asked::What::Interrupt(sent) => self
                    .joint
                    .interrupt(u8::try_from(sent.id)?, u8::try_from(sent.vector)?)?,
                settled::asked::What::Access(asked) => {
                    errands.run(u8::try_from(asked.id)?, settle::access(asked))?;
                }
            }
        }
        Ok(())
    }

    /// The lender is lost: takes the processors it had in as they last settled, and
    /// says which they were. The pages it had are home's already.
    fn go_on_alone(&self) -> anyhow::Result<Vec<u8>> {
        let began = Instant::now();
        // From here on every processor is here, or on its way to the lender and taken back below.
        self.hears.goes_no_more();
        // Until this, whoever here needs a page the lender had waits.
        match self.memory.gather(self.joint.lender.into()) {
            Err(error) if !is_gone(&error) => {
                return Err(error).context("cannot gather the memory");
            }
            _ => {}
        }
        let places = &self.joint.buses.places;
        let lender = self.joint.lender;
        // What is put in a stand-in's place runs once that has: it does in microseconds. One that
        // was on its way just now is there then too, or has stayed here.
        let until = Instant::now() + ANSWERS_WITHIN;
        while lent(&lock(&self.hears.told))
            .into_iter()
            .any(|id| !(places.is_with(id.into(), lender) && places.is_awake(id)))
        {
            anyhow::ensure!(
                Instant::now() < until,
                "a processor's stand-in does not run"
            );
            std::thread::yield_now();
        }
        let regained = self
            .joint
            .reach
            .take_all(|vcpus| -> anyhow::Result<Vec<u8>> {
                let mut kept = lock(&self.kept);
                let ids: Vec<u8> = (0u8..)
                    .take(vcpus.len())
                    .filter(|id| places.is_with(usize::from(*id), lender))
                    .collect();
                for id in &ids {
                    let (state, inside) = kept
                        .processors
                        .remove(id)
                        .with_context(|| format!("processor {id} was lent and never kept"))?;
                    between::regain(&lock(&vcpus[usize::from(*id)]), &state, kept.owed(*id))
                        .with_context(|| format!("cannot run processor {id} here"))?;
                    if inside && let Some(found) = kept.found.remove(id) {
                        places.has_found(*id, found);
                    }
                    places.set_elsewhere(*id, false);
                }
                Ok(ids)
            })??;
        self.routes.raise_again(&regained);
        self.hears.tell(|told| told.lent.fill(false));
        tracing::warn!(
            processors = ?regained,
            took_us = began.elapsed().as_micros(),
            from = self.from,
            "the lending server is lost: the machine goes on without it"
        );
        Ok(regained)
    }
}

/// The accesses of the borrowed processors to the machine's devices, each done
/// here by a thread of its processor's: one that takes long holds up no other.
struct Errands {
    joint: Arc<Joint>,
    /// Where the machine settles: what each found is kept until its processor is
    /// known to have it.
    kept: Option<Arc<Mutex<Kept>>>,
    threads: HashMap<u8, (mpsc::Sender<Access>, JoinHandle<()>)>,
}

impl Errands {
    fn new(joint: Arc<Joint>, kept: Option<Arc<Mutex<Kept>>>) -> Self {
        Self {
            joint,
            kept,
            threads: HashMap::new(),
        }
    }

    fn run(&mut self, id: u8, access: Access) -> anyhow::Result<()> {
        if let std::collections::hash_map::Entry::Vacant(vacant) = self.threads.entry(id) {
            let (asking, asked) = mpsc::channel::<Access>();
            let (joint, kept) = (self.joint.clone(), self.kept.clone());
            let thread = std::thread::Builder::new()
                .name(format!("virtax-errand-{id}"))
                .spawn(move || {
                    for mut access in asked {
                        match arch::ioapic::reach(&joint.vm, &mut access) {
                            Ok(true) => {}
                            Ok(false) => joint.buses.reach(&mut access),
                            Err(error) => tracing::error!(
                                error = format!("{error:#}"),
                                "a borrowed processor's access to the IOAPIC is not done"
                            ),
                        }
                        let data = match access.write {
                            true => Vec::new(),
                            false => access.data.clone(),
                        };
                        if let Some(kept) = kept.as_ref().filter(|_| !access.write) {
                            lock(kept).found.insert(id, access);
                        }
                        // A lender that is lost needs no answer: what it asked is done.
                        let _ = joint.said.say(&Message::Answer { id, data });
                    }
                })?;
            vacant.insert((asking, thread));
        }
        self.threads[&id]
            .0
            .send(access)
            .map_err(|_| anyhow::anyhow!("a borrowed processor's errands have ended"))
    }

    /// Returns once every access asked for is done.
    fn finish(&mut self) {
        for (_, (asking, thread)) in self.threads.drain() {
            drop(asking);
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hears() -> Hears {
        Hears {
            told: Mutex::new(Told {
                ready: 1,
                lent: vec![false; 4],
                pings: Quickest::default(),
                pongs: 0,
                last_pong: Instant::now(),
                lost: false,
                gone: false,
                over: false,
            }),
            changed: Condvar::new(),
        }
    }

    #[test]
    fn a_processor_goes_to_no_lender_that_is_lost_and_what_went_before_is_known() {
        let hears = hears();
        hears.goes(2).unwrap();
        hears.goes_no_more();
        assert!(hears.goes(3).is_err());
        assert_eq!(lent(&lock(&hears.told)), [2], "it is to be taken back");
    }

    #[test]
    fn of_a_processor_and_the_loss_of_its_lender_one_comes_first() {
        for _ in 0..2_000 {
            let hears = Arc::new(hears());
            let losing = std::thread::spawn({
                let hears = hears.clone();
                move || {
                    hears.goes_no_more();
                    lent(&lock(&hears.told))
                }
            });
            let went = hears.goes(3).is_ok();
            let taken_back = losing.join().unwrap();
            assert_eq!(went, taken_back == [3], "it went, and is run nowhere");
        }
    }
}
