use std::cell::Cell;
use std::os::unix::thread::JoinHandleExt;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kvm_bindings::kvm_run;
use kvm_ioctls::{VcpuExit, VcpuFd};
use tokio::sync::mpsc::UnboundedSender;

use super::Ending;
use super::bus::{Bus, lock};
use super::places::{Access, Space};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    Run,
    Pause,
    Stop,
}

struct GateState {
    wanted: Wanted,
    parked: usize,
    present: Vec<bool>,
    /// Whether the processors are held back for a while by a throttle, as a
    /// pause holds them, without the machine being wanted paused.
    throttled: bool,
    /// The processors held still alone, while the others run ([`Reach::take`]),
    /// and those parked now.
    held: Vec<bool>,
    resting: Vec<bool>,
    /// All of them are held still, by [`Reach::take_all`].
    still: bool,
    /// How often those parked were asked for a turn ([`Gate::all_turn`]).
    turn: u64,
    /// Whether every processor but the first is held back until the guest
    /// has taken its new randomness, and since when the machine is wanted
    /// running: [`ALONE`] after that, they run all the same.
    alone: Alone,
    /// How often a parked processor was woken.
    #[cfg(test)]
    woken: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alone {
    No,
    Held { since: Option<Instant> },
}

/// The longest the processors but the first of a machine carried on wait,
/// once it runs, for its guest to say that it has taken its new randomness.
pub const ALONE: Duration = Duration::from_millis(20);

impl GateState {
    /// Whether processor `id` is held back for the first alone, now; and
    /// lets the others go once [`ALONE`] has passed since it ran.
    fn held_alone(&mut self, id: usize) -> bool {
        match self.alone {
            Alone::Held { since: Some(since) } if since.elapsed() >= ALONE => {
                self.alone = Alone::No;
                tracing::warn!(
                    "the machine's guest did not say within {ALONE:?} that it took its new randomness: its other processors run all the same"
                );
                false
            }
            Alone::Held { .. } => id != 0,
            Alone::No => false,
        }
    }

    /// How long a processor held back for the first alone waits at most
    /// before it looks again.
    fn alone_left(&self) -> Option<Duration> {
        match self.alone {
            Alone::Held { since: Some(since) } => Some(ALONE.saturating_sub(since.elapsed())),
            Alone::Held { since: None } | Alone::No => None,
        }
    }
}

impl GateState {
    fn may_run(&self, id: usize) -> bool {
        let is = |of: &[bool]| of.get(id).copied().unwrap_or(false);
        !self.throttled && is(&self.present) && !is(&self.held)
    }
}

type AtRest = Box<dyn Fn(usize, &VcpuFd) + Send + Sync>;

/// How long a processor that is held still for a moment, or whoever holds it, looks
/// for the end of that before it sleeps.
const LOOKS: Duration = Duration::from_micros(60);

pub struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
    /// How often the state changed, and how many processors do not rest: for who
    /// looks for a change before it sleeps, without the lock others change it under.
    changes: AtomicU64,
    restless: AtomicUsize,
    /// What each processor does with itself when all are held still, on its own
    /// thread, before it rests, and in its turn once all of them do.
    at_rest: OnceLock<AtRest>,
    in_turn: OnceLock<AtRest>,
    /// How many of those parked have not had their turn yet.
    turning: AtomicUsize,
}

impl Gate {
    pub fn new(wanted: Wanted, present: Vec<bool>) -> Self {
        let processors = present.len();
        Self {
            state: Mutex::new(GateState {
                wanted,
                parked: 0,
                held: vec![false; present.len()],
                resting: vec![false; present.len()],
                still: false,
                turn: 0,
                present,
                throttled: false,
                alone: Alone::No,
                #[cfg(test)]
                woken: 0,
            }),
            in_turn: OnceLock::new(),
            turning: AtomicUsize::new(0),
            changes: AtomicU64::new(0),
            restless: AtomicUsize::new(processors),
            at_rest: OnceLock::new(),
            changed: Condvar::new(),
        }
    }

    /// Holds every processor but the first back, once the machine runs,
    /// until [`Self::all_may_run`] or [`ALONE`] after it first runs: a
    /// machine carried on takes its new randomness on its first processor
    /// before any other runs a draw of the old.
    pub fn first_alone(&self) {
        let mut state = lock(&self.state);
        let since = (state.wanted == Wanted::Run).then(Instant::now);
        state.alone = Alone::Held { since };
    }

    /// Lets every processor run again, as the guest says it has taken its
    /// new randomness; says how long the first ran alone, when it did.
    pub fn all_may_run(&self) -> Option<Duration> {
        let mut state = lock(&self.state);
        let alone = match state.alone {
            Alone::Held { since } => since.map(|since| since.elapsed()),
            Alone::No => return None,
        };
        state.alone = Alone::No;
        drop(state);
        self.changed.notify_all();
        alone
    }

    pub fn set_present(&self, id: usize, present: bool) {
        if let Some(slot) = lock(&self.state).present.get_mut(id) {
            *slot = present;
        }
        self.changed.notify_all();
    }

    pub fn present(&self) -> Vec<bool> {
        lock(&self.state).present.clone()
    }

    pub fn set(&self, wanted: Wanted) {
        let mut state = lock(&self.state);
        state.wanted = wanted;
        if wanted == Wanted::Run
            && let Alone::Held { since: None } = state.alone
        {
            state.alone = Alone::Held {
                since: Some(Instant::now()),
            };
        }
        drop(state);
        self.changed.notify_all();
    }

    /// A throttle holds back only a machine that runs: the processors of one
    /// wanted paused are parked whatever it says, and are not woken for it.
    fn set_throttled(&self, throttled: bool) {
        let mut state = lock(&self.state);
        state.throttled = throttled;
        if state.wanted == Wanted::Run {
            self.changed.notify_all();
        }
    }

    fn wanted(&self) -> Wanted {
        lock(&self.state).wanted
    }

    fn wanted_by(&self, id: usize) -> Wanted {
        let mut state = lock(&self.state);
        let wanted = state.wanted;
        match wanted {
            Wanted::Run if !state.may_run(id) || state.held_alone(id) => Wanted::Pause,
            wanted => wanted,
        }
    }

    /// Processor `id` rests until it may run, and does `turn` whenever those parked are
    /// asked for one.
    fn park(&self, id: usize, turn: impl Fn()) -> Wanted {
        let mut state = lock(&self.state);
        state.parked += 1;
        self.resting(&mut state, id, true);
        self.changed.notify_all();
        let mut turned = state.turn;
        let mut until = Instant::now() + LOOKS;
        loop {
            if state.turn != turned {
                turned = state.turn;
                drop(state);
                turn();
                let last = self.turning.fetch_sub(1, Ordering::AcqRel) == 1;
                state = lock(&self.state);
                if last {
                    self.changed.notify_all();
                }
                until = Instant::now() + LOOKS;
                continue;
            }
            if state.wanted == Wanted::Stop
                || (state.wanted == Wanted::Run && state.may_run(id) && !state.held_alone(id))
            {
                break;
            }
            if state.held.get(id).copied().unwrap_or(false) && Instant::now() < until {
                let before = self.changes.load(Ordering::Acquire);
                drop(state);
                while Instant::now() < until && self.changes.load(Ordering::Acquire) == before {
                    std::hint::spin_loop();
                }
                state = lock(&self.state);
                continue;
            }
            state = match state.alone_left() {
                Some(left) => {
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            };
            #[cfg(test)]
            {
                state.woken += 1;
            }
        }
        state.parked -= 1;
        self.resting(&mut state, id, false);
        self.changed.notify_all();
        state.wanted
    }

    /// Notes whether processor `id` rests, in the lock.
    fn resting(&self, state: &mut GateState, id: usize, rests: bool) {
        let Some(resting) = state.resting.get_mut(id) else {
            return;
        };
        match (std::mem::replace(resting, rests), rests) {
            (false, true) => self.restless.fetch_sub(1, Ordering::Release),
            (true, false) => self.restless.fetch_add(1, Ordering::Release),
            _ => return,
        };
    }

    fn hold(&self, id: usize, held: bool) {
        let mut state = lock(&self.state);
        if let Some(slot) = state.held.get_mut(id) {
            *slot = held;
        }
        self.changes.fetch_add(1, Ordering::Release);
        drop(state);
        self.changed.notify_all();
    }

    fn hold_all(&self, held: bool) {
        let mut state = lock(&self.state);
        state.held.fill(held);
        state.still = held;
        self.changes.fetch_add(1, Ordering::Release);
        drop(state);
        self.changed.notify_all();
    }

    /// Has each processor do `act` with itself whenever all are held still.
    #[cfg(target_arch = "x86_64")]
    pub fn at_rest(&self, act: impl Fn(usize, &VcpuFd) + Send + Sync + 'static) {
        let _ = self.at_rest.set(Box::new(act));
    }

    /// Has each parked processor do `act` with itself in its turn ([`Gate::all_turn`]).
    #[cfg(target_arch = "x86_64")]
    pub fn in_turn(&self, act: impl Fn(usize, &VcpuFd) + Send + Sync + 'static) {
        let _ = self.in_turn.set(Box::new(act));
    }

    /// Each processor that is parked has its turn, all of them at once and each on its
    /// own thread: returns once they have. Those that rest elsewhere have none.
    #[cfg(target_arch = "x86_64")]
    pub fn all_turn(&self) {
        let mut state = lock(&self.state);
        state.turn += 1;
        self.turning.store(state.parked, Ordering::Release);
        self.changes.fetch_add(1, Ordering::Release);
        drop(state);
        self.changed.notify_all();
        let until = Instant::now() + LOOKS;
        while Instant::now() < until {
            if self.turning.load(Ordering::Acquire) == 0 {
                return;
            }
            std::hint::spin_loop();
        }
        let _state = self
            .changed
            .wait_while(lock(&self.state), |_| {
                self.turning.load(Ordering::Acquire) != 0
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }

    /// Processor `id`, which has just left the machine, is about to rest.
    fn rests_now(&self, id: usize, vcpu: &VcpuFd) {
        if let Some(act) = self.at_rest.get()
            && lock(&self.state).still
        {
            act(id, vcpu);
        }
    }

    /// Processor `id` waits for something outside the machine, and nothing of it
    /// runs: it rests, though its thread is not parked.
    pub fn rest(&self, id: usize) {
        self.resting(&mut lock(&self.state), id, true);
        self.changed.notify_all();
    }

    /// Processor `id` goes on after [`Gate::rest`]: not while it is held still.
    pub fn go_on(&self, id: usize) {
        let state = lock(&self.state);
        let mut state = self
            .changed
            .wait_while(state, |state| {
                state.wanted != Wanted::Stop && state.held.get(id).copied().unwrap_or(false)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.resting(&mut state, id, false);
    }

    /// The processors that do not rest yet, waited for a while: looked for before
    /// they are slept for, since one that runs is there in microseconds.
    fn restless(&self, patience: Duration) -> Vec<usize> {
        let until = Instant::now() + LOOKS;
        while Instant::now() < until {
            if self.restless.load(Ordering::Acquire) == 0 {
                return Vec::new();
            }
            std::hint::spin_loop();
        }
        let state = lock(&self.state);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, patience, |state| state.resting.contains(&false))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (0..state.resting.len())
            .filter(|id| !state.resting[*id])
            .collect()
    }

    /// Whether processor `id` rests, waited for a while.
    fn rests(&self, id: usize, patience: Duration) -> bool {
        let state = lock(&self.state);
        let rests = |state: &GateState| state.resting.get(id).copied().unwrap_or(true);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, patience, |state| !rests(state))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rests(&state)
    }

    fn all_parked(&self, count: usize, patience: Duration) -> bool {
        let state = lock(&self.state);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, patience, |state| {
                state.wanted == Wanted::Pause && state.parked < count
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.parked >= count
    }
}

thread_local! {
    static RUN: Cell<*mut kvm_run> = const { Cell::new(null_mut()) };
}

extern "C" fn kicked(_: libc::c_int) {
    RUN.with(|run| {
        let run = run.get();
        if !run.is_null() {
            // SAFETY: the pointer is this thread's own mapping of its vcpu's kvm_run, set while the vcpu runs on it.
            unsafe { (*run).immediate_exit = 1 };
        }
    });
}

pub(crate) fn kick_signal() -> libc::c_int {
    libc::SIGRTMIN() + 4
}

/// Installs the kick's handler (flags 0: it never runs Go). Only the vmm's
/// own process calls it, when a machine's processors run: the worker links
/// this crate but never installs it, so its rule of SA_ONSTACK for every
/// handler (worker/bin/src/onstack.rs) does not meet it.
pub(crate) fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: a zeroed sigaction is valid, and the handler only writes through a thread-local pointer.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = kicked as *const () as usize;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(kick_signal(), &raw const action, null_mut());
        }
    });
}

pub struct Buses {
    pub ports: Bus,
    pub memory: Bus,
    pub psci: super::arch::Psci,
    /// Where each processor runs: what a stand-in writes is not the machine's.
    pub places: super::places::Places,
    /// What the machine is shown read-only (its assets), by guest address:
    /// cache maintenance there is stepped over on arm64 (arch's abort.rs).
    pub readonly: Vec<std::ops::Range<u64>>,
    /// Whether the machine was seen to run a hypervisor of its own.
    pub hypervisor: Hypervisor,
}

/// How long a processor's thread lets pass between two looks at whether its
/// processor holds a hypervisor the machine runs itself.
pub const SAMPLED_EVERY: Duration = Duration::from_secs(1);

/// Whether the machine's processors were seen to hold a hypervisor it runs
/// itself (VMX on or SVM's guest running, as KVM keeps it: see the arch's
/// `holds_a_hypervisor_now`), kept once seen for as long as the machine
/// runs on, wherever: it is saved with its state and set again from it.
///
/// Each processor's thread looks, at most once every [`SAMPLED_EVERY`],
/// when it is out of KVM_RUN already for an exit it handles: the look is an
/// ioctl on its own thread between two runs (KVM_GET_NESTED_STATE, a copy of
/// a few KiB that reads and changes nothing the processor runs on), and adds
/// no exit. A processor that never leaves KVM_RUN for this vmm is not looked
/// at; a machine that takes up a hypervisor after the last look is seen at
/// its save, whose nested state then says so (and a worker that cannot read
/// it refuses it at the restore). Every machine of a host whose KVM keeps
/// nested state is watched, whatever its kind: an oci machine's kernel loads
/// modules and kexecs, so code of its own may enter VMX or SVM.
///
/// The flag is kept for life, never aged out by looks that find nothing: it
/// decides only whether a move to a worker whose vmm reads no nested state
/// (an older build, during an upgrade) is refused before the hold, and a
/// machine that says it holds none when it does is refused by that worker
/// at the restore and runs on at its source. Ageing would buy no move that
/// matters and keep more looks running.
#[derive(Debug, Default)]
pub struct Hypervisor {
    seen: std::sync::atomic::AtomicBool,
    watched: bool,
    /// The machine was restored from a state taken without the hypervisor
    /// it runs itself, and saved whole by no save since.
    without: std::sync::atomic::AtomicBool,
}

impl Hypervisor {
    /// A machine whose processors are looked at where `watched` (the host's
    /// KVM keeps nested state), and `seen` already where its state says so.
    pub fn new(watched: bool, seen: bool) -> Self {
        Self {
            seen: std::sync::atomic::AtomicBool::new(seen),
            watched,
            without: std::sync::atomic::AtomicBool::default(),
        }
    }

    pub fn seen(&self) -> bool {
        self.seen.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the machine runs on from a state taken without the hypervisor
    /// it runs itself, with no whole save of it since.
    pub fn without(&self) -> bool {
        self.without.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Keeps whether the machine's last state was taken without that
    /// hypervisor: set by a restore of such a state, and cleared by a whole
    /// save.
    pub fn taken_without(&self, without: bool) {
        self.without
            .store(without, std::sync::atomic::Ordering::Relaxed);
    }

    /// Keeps that a hypervisor was seen, where `seen`.
    pub fn saw(&self, seen: bool) {
        if seen && !self.seen.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "the machine runs a hypervisor of its own: it is kept so, and moves only to a worker whose vmm reads its nested state"
            );
        }
    }

    /// Looks at `vcpu`, where it is watched and none was seen yet, when
    /// [`SAMPLED_EVERY`] passed since `last`.
    fn sample(&self, vcpu: &VcpuFd, last: &mut Option<Instant>) {
        if !self.watched || self.seen() || last.is_some_and(|at| at.elapsed() < SAMPLED_EVERY) {
            return;
        }
        *last = Some(Instant::now());
        self.saw(super::arch::holds_a_hypervisor_now(vcpu));
    }
}

impl Buses {
    fn of(&self, space: Space) -> &Bus {
        match space {
            Space::Port => &self.ports,
            Space::Memory => &self.memory,
        }
    }

    /// Does an access of a processor that is elsewhere, whose devices are here.
    pub fn reach(&self, access: &mut Access) {
        match access.write {
            true => self.of(access.space).write(access.address, &access.data),
            false => self.of(access.space).read(access.address, &mut access.data),
        }
    }
}

/// Interrupts processor thread `thread` out of KVM_RUN.
pub fn kick_thread(thread: libc::pthread_t) {
    // SAFETY: the caller names a processor's thread, which lives as long as
    // the machine's processors; the signal's handler is installed.
    unsafe { libc::pthread_kill(thread, kick_signal()) };
}

pub struct Processor {
    thread: JoinHandle<()>,
}

/// What a pause found of the machine's processors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Paused {
    /// Each is held still where it was.
    Whole,
    /// One's thread had ended (the machine powered off or reset, or KVM
    /// failed it): the machine is ending, and its state is not to be taken.
    Ended,
}

pub type Vcpu = Arc<Mutex<VcpuFd>>;

/// A way to a running machine's processors one at a time, for as long as
/// [`Processors`] has their threads.
#[cfg(target_arch = "x86_64")]
#[derive(Clone)]
pub struct Reach {
    gate: Arc<Gate>,
    /// Held by whoever takes a processor, or all of them.
    taking: Arc<Mutex<()>>,
    vcpus: Vec<Vcpu>,
    threads: Vec<libc::pthread_t>,
}

#[cfg(target_arch = "x86_64")]
impl Reach {
    /// How often a processor is asked whether it can be taken, about 20 us
    /// apart: an interrupt's handler ends long before.
    const TRIES: u32 = 50_000;

    pub fn count(&self) -> usize {
        self.vcpus.len()
    }

    /// Holds processor `id` still while the others run, at a moment `ready` says
    /// it can be taken at, does `act` with it, and lets it run on.
    pub fn take<T>(
        &self,
        id: usize,
        ready: impl Fn(&VcpuFd) -> anyhow::Result<bool>,
        act: impl FnOnce(&mut VcpuFd) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _taking = lock(&self.taking);
        let mut act = Some(act);
        let (Some(vcpu), Some(thread)) = (self.vcpus.get(id), self.threads.get(id)) else {
            anyhow::bail!("the machine has no processor {id}");
        };
        for _ in 0..Self::TRIES {
            self.gate.hold(id, true);
            kick_thread(*thread);
            while !self.gate.rests(id, Duration::from_millis(5)) {
                if self.gate.wanted() == Wanted::Stop {
                    self.gate.hold(id, false);
                    anyhow::bail!("the machine is stopping");
                }
                kick_thread(*thread);
            }
            let mut held = lock(vcpu);
            let taken = match ready(&held) {
                Ok(true) => act.take().map(|act| act(&mut held)),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            };
            drop(held);
            self.gate.hold(id, false);
            if let Some(done) = taken {
                return done;
            }
            std::thread::sleep(Duration::from_micros(20));
        }
        anyhow::bail!("processor {id} was never between two interrupts")
    }

    /// Holds every processor still, does `act`, and lets them run on: `act` has
    /// the processors, of which one that rests in the middle of an access
    /// ([`Gate::rest`]) has its thread's lock on it.
    pub fn take_all<T>(&self, act: impl FnOnce(&[Vcpu]) -> T) -> anyhow::Result<T> {
        let _taking = lock(&self.taking);
        self.gate.hold_all(true);
        self.kick();
        loop {
            let restless = self.gate.restless(Duration::from_millis(1));
            if restless.is_empty() {
                break;
            }
            if self.gate.wanted() == Wanted::Stop {
                self.gate.hold_all(false);
                anyhow::bail!("the machine is stopping");
            }
            for id in restless {
                kick_thread(self.threads[id]);
            }
        }
        let done = act(&self.vcpus);
        self.gate.hold_all(false);
        Ok(done)
    }

    pub fn kick(&self) {
        for thread in &self.threads {
            kick_thread(*thread);
        }
    }
}

pub struct Processors {
    gate: Arc<Gate>,
    running: Vec<Processor>,
    vcpus: Vec<Vcpu>,
    share: Arc<std::sync::atomic::AtomicU64>,
    throttler: Mutex<Option<JoinHandle<()>>>,
    #[cfg(target_arch = "x86_64")]
    taking: Arc<Mutex<()>>,
}

/// How long one turn of a throttle is: the processors run its share of it
/// and are held back the rest.
const TURN: Duration = Duration::from_millis(10);

impl Processors {
    pub fn start(
        gate: Arc<Gate>,
        vcpus: Vec<VcpuFd>,
        buses: Arc<Buses>,
        endings: UnboundedSender<Ending>,
    ) -> std::io::Result<Self> {
        install();
        buses.psci.seed(&vcpus);
        let vcpus: Vec<Vcpu> = vcpus
            .into_iter()
            .map(|vcpu| Arc::new(Mutex::new(vcpu)))
            .collect();
        let mut running = Vec::with_capacity(vcpus.len());
        for (id, vcpu) in vcpus.iter().cloned().enumerate() {
            let its_gate = gate.clone();
            let buses = buses.clone();
            let endings = endings.clone();
            let spawned = spawn(
                std::thread::Builder::new().name(format!("virtax-cpu-{id}")),
                move || run(id, vcpu, &its_gate, &buses, &endings),
            );
            match spawned {
                Ok(thread) => running.push(Processor { thread }),
                // The threads made so far end with the start: none is left
                // parked, holding its processor, until the vmm ends.
                Err(error) => {
                    end_all(&gate, running);
                    return Err(error);
                }
            }
        }
        Ok(Self {
            gate,
            running,
            vcpus,
            share: Arc::new(std::sync::atomic::AtomicU64::new(1.0f64.to_bits())),
            throttler: Mutex::new(None),
            #[cfg(target_arch = "x86_64")]
            taking: Arc::default(),
        })
    }

    /// Lets the processors run only `share` of the time, from just above 0
    /// to 1; 1 lets them run freely again. A paused machine stays paused.
    pub fn throttle(&self, share: f64) {
        let share = share.clamp(0.01, 1.0);
        self.share
            .store(share.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let mut throttler = lock(&self.throttler);
        if share >= 1.0 {
            if let Some(running) = throttler.take() {
                let _ = running.join();
            }
            self.gate.set_throttled(false);
            return;
        }
        if throttler
            .as_ref()
            .is_some_and(|running| !running.is_finished())
        {
            return;
        }
        let (gate, shared) = (self.gate.clone(), self.share.clone());
        let threads: Vec<libc::pthread_t> = self
            .running
            .iter()
            .map(|processor| processor.thread.as_pthread_t())
            .collect();
        let spawned = std::thread::Builder::new()
            .name("virtax-throttle".into())
            .spawn(move || {
                loop {
                    let share = f64::from_bits(shared.load(std::sync::atomic::Ordering::Relaxed));
                    let wanted = gate.wanted();
                    if share >= 1.0 || wanted == Wanted::Stop {
                        gate.set_throttled(false);
                        return;
                    }
                    // A paused machine's processors are parked: neither held
                    // back nor kicked for the throttle until it runs again.
                    if wanted == Wanted::Pause {
                        std::thread::sleep(TURN);
                        continue;
                    }
                    gate.set_throttled(false);
                    std::thread::sleep(TURN.mul_f64(share));
                    gate.set_throttled(true);
                    for thread in &threads {
                        // SAFETY: the processors' threads are joined only after this thread is stopped and joined (Processors::drop), so each pthread_t is valid; the signal's handler is installed.
                        unsafe { libc::pthread_kill(*thread, kick_signal()) };
                    }
                    std::thread::sleep(TURN.mul_f64(1.0 - share));
                }
            });
        match spawned {
            Ok(running) => *throttler = Some(running),
            Err(error) => tracing::warn!(%error, "cannot throttle the machine's processors"),
        }
    }

    pub fn vcpus(&self) -> &[Vcpu] {
        &self.vcpus
    }

    #[cfg(target_arch = "x86_64")]
    pub fn reach(&self) -> Reach {
        Reach {
            gate: self.gate.clone(),
            taking: self.taking.clone(),
            vcpus: self.vcpus.clone(),
            threads: self
                .running
                .iter()
                .map(|processor| processor.thread.as_pthread_t())
                .collect(),
        }
    }

    pub fn present(&self) -> Vec<bool> {
        self.gate.present()
    }

    pub fn kick(&self) {
        for processor in &self.running {
            // SAFETY: the thread has not been joined, so its pthread_t is valid; the signal's handler is installed.
            unsafe { libc::pthread_kill(processor.thread.as_pthread_t(), kick_signal()) };
        }
    }

    /// Holds the machine's processors still: returns once each processor
    /// whose thread still runs has parked. A processor whose thread ended (the
    /// machine powered off, reset, or KVM failed it) never parks, and is not
    /// waited on: the pause says so. A parked processor runs nothing, so none
    /// ends while the machine is held.
    pub fn pause(&self) -> Paused {
        self.gate.set(Wanted::Pause);
        self.kick();
        while !self
            .gate
            .all_parked(self.still_running(), Duration::from_millis(20))
        {
            if self.gate.wanted() != Wanted::Pause {
                break;
            }
            self.kick();
        }
        match self.still_running() < self.running.len() {
            true => Paused::Ended,
            false => Paused::Whole,
        }
    }

    pub fn resume(&self) {
        self.gate.set(Wanted::Run);
    }

    /// How many of the processors' threads have not ended.
    fn still_running(&self) -> usize {
        self.running
            .iter()
            .filter(|processor| !processor.thread.is_finished())
            .count()
    }
}

impl Drop for Processors {
    fn drop(&mut self) {
        self.throttle(1.0);
        end_all(&self.gate, std::mem::take(&mut self.running));
    }
}

/// Has KVM finish what the processor left KVM_RUN for, and run nothing more of the
/// machine. That may begin the next part of the same access (the second half of one that
/// lies across two pages), which is still to be done: it is returned.
#[cfg(target_arch = "x86_64")]
pub(super) fn finish(vcpu: &mut VcpuFd) -> Option<Access> {
    vcpu.set_kvm_immediate_exit(1);
    match vcpu.run() {
        Err(error) if error.errno() == libc::EINTR => None,
        Ok(exit) => {
            let next = access(&exit);
            if next.is_none() {
                tracing::debug!(?exit, "a processor left while it finished an access");
            }
            next
        }
        Err(error) => {
            tracing::warn!(%error, "a processor cannot finish an access");
            None
        }
    }
}

/// Ends each processor's thread and joins it: the machine is wanted stopped,
/// and each is kicked until it has ended.
fn end_all(gate: &Gate, running: Vec<Processor>) {
    gate.set(Wanted::Stop);
    for processor in running {
        while !processor.thread.is_finished() {
            // SAFETY: the thread has not been joined, so its pthread_t is valid; the signal's handler is installed.
            unsafe { libc::pthread_kill(processor.thread.as_pthread_t(), kick_signal()) };
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = processor.thread.join();
    }
}

/// Spawns a processor's thread; under test, the one `SPAWN_FAILS_AT` names
/// fails, as a host out of threads makes it.
fn spawn<F: FnOnce() + Send + 'static>(
    builder: std::thread::Builder,
    run: F,
) -> std::io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if SPAWN_FAILS_AT
        .with(|at| at.get() == Some(SPAWNED.with(|spawned| spawned.replace(spawned.get() + 1))))
    {
        return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory));
    }
    builder.spawn(run)
}

#[cfg(test)]
thread_local! {
    static SPAWN_FAILS_AT: Cell<Option<usize>> = const { Cell::new(None) };
    static SPAWNED: Cell<usize> = const { Cell::new(0) };
}

/// What one run of a processor came to.
enum Step {
    /// It left for an access or a call, which was done.
    Went,
    /// It was interrupted (a kick, or the immediate exit asked).
    Interrupted,
    /// The machine ends.
    Ended(Ending),
}

/// Runs processor `id` once, and does what it left for.
fn step(id: usize, vcpu: &mut VcpuFd, buses: &Buses) -> Step {
    match vcpu.run() {
        Ok(VcpuExit::IoOut(_, data)) if buses.places.caught(id, data) => {}
        Ok(
            exit @ (VcpuExit::IoIn(..)
            | VcpuExit::IoOut(..)
            | VcpuExit::MmioRead(..)
            | VcpuExit::MmioWrite(..)),
        ) if buses.places.at_home().is_some() => {
            let access = access(&exit);
            if let (Some(home), Some(access)) = (buses.places.at_home(), access) {
                home.reach(id, vcpu, access);
            }
        }
        Ok(VcpuExit::IoIn(port, data)) => {
            let port = u64::from(port);
            if !buses.places.found(id, Space::Port, port, data) {
                buses.ports.read(port, data);
            }
        }
        Ok(VcpuExit::IoOut(port, data)) => buses.ports.write(u64::from(port), data),
        Ok(VcpuExit::MmioRead(address, data)) => {
            if !buses.places.found(id, Space::Memory, address, data) {
                buses.memory.read(address, data);
            }
        }
        Ok(VcpuExit::MmioWrite(address, data)) => buses.memory.write(address, data),
        Ok(VcpuExit::Shutdown) => return Step::Ended(Ending::Reset),
        Ok(VcpuExit::SystemEvent(kind, _)) => {
            return Step::Ended(match kind {
                kvm_bindings::KVM_SYSTEM_EVENT_SHUTDOWN => Ending::PowerOff,
                kvm_bindings::KVM_SYSTEM_EVENT_RESET => Ending::Reset,
                other => {
                    Ending::Crash(super::Fault::Faulted.said(&format!("system event {other}")))
                }
            });
        }
        Ok(VcpuExit::Hlt) => std::thread::yield_now(),
        Ok(VcpuExit::FailEntry(reason, cpu)) => {
            return Step::Ended(Ending::Crash(
                super::Fault::Refused("to enter a processor of the machine")
                    .said(&format!("entry failed on cpu {cpu}: {reason:#x}")),
            ));
        }
        Ok(VcpuExit::InternalError) => {
            return Step::Ended(Ending::Crash(
                super::Fault::Refused("to go on running a processor of the machine")
                    .said("KVM internal error"),
            ));
        }
        Ok(VcpuExit::Hypercall(call)) => {
            let function = call.nr;
            buses.psci.call(id, vcpu, function, kick_thread);
        }
        // KVM leaves these to us for one register only, and only of a lent processor.
        #[cfg(target_arch = "x86_64")]
        Ok(VcpuExit::X86Wrmsr(said)) => match buses.places.at_home() {
            Some(home) => _ = home.stolen(id, Some(said.data)),
            None => *said.error = 1,
        },
        #[cfg(target_arch = "x86_64")]
        Ok(VcpuExit::X86Rdmsr(asked)) => match buses.places.at_home() {
            Some(home) => *asked.data = home.stolen(id, None),
            None => *asked.error = 1,
        },
        #[cfg(target_arch = "x86_64")]
        Ok(VcpuExit::Unsupported(kvm_bindings::KVM_EXIT_DIRTY_RING_FULL)) => {
            if let Some(home) = buses.places.at_home() {
                home.wrote_much(id);
            }
        }
        #[cfg(target_arch = "aarch64")]
        Ok(VcpuExit::Unsupported(kvm_bindings::KVM_EXIT_ARM_NISV)) => {
            if let Err(words) = super::arch::without_syndrome(vcpu, &buses.readonly) {
                return Step::Ended(Ending::Crash(super::Fault::Faulted.said(&words)));
            }
        }
        Ok(other) => tracing::debug!(exit = ?other, "unhandled exit"),
        Err(error) if matches!(error.errno(), libc::EINTR | libc::EAGAIN) => {
            return Step::Interrupted;
        }
        Err(error) => {
            let fault = super::Fault::of_run(&std::io::Error::from_raw_os_error(error.errno()));
            return Step::Ended(Ending::Crash(
                fault.said(&format!("cannot run a processor: {error}")),
            ));
        }
    }
    Step::Went
}

/// Finishes every access the processor had begun, running nothing more of
/// the machine: KVM completes an access only at the next KVM_RUN, and
/// completing one may begin its next part with no instruction run (the
/// second half of an access split across pages, the next element of a rep
/// string), which is done as any access is, until KVM says it is held.
fn settle(id: usize, vcpu: &mut VcpuFd, buses: &Buses) -> Option<Ending> {
    vcpu.set_kvm_immediate_exit(1);
    let ending = loop {
        match step(id, vcpu, buses) {
            Step::Went => {}
            Step::Interrupted => break None,
            Step::Ended(ending) => break Some(ending),
        }
    };
    vcpu.set_kvm_immediate_exit(0);
    ending
}

/// The access to a device that an exit is for.
fn access(exit: &VcpuExit) -> Option<Access> {
    let (space, address, data, write) = match exit {
        VcpuExit::IoIn(port, data) => (Space::Port, u64::from(*port), &**data, false),
        VcpuExit::IoOut(port, data) => (Space::Port, u64::from(*port), *data, true),
        VcpuExit::MmioRead(address, data) => (Space::Memory, *address, &**data, false),
        VcpuExit::MmioWrite(address, data) => (Space::Memory, *address, *data, true),
        _ => return None,
    };
    let data = match write {
        true => data.to_vec(),
        false => vec![0; data.len()],
    };
    Some(Access {
        space,
        address,
        data,
        write,
    })
}

/// Has the read that `vcpu` left KVM_RUN for find `data`.
#[cfg(target_arch = "x86_64")]
pub(super) fn answer(vcpu: &mut VcpuFd, access: &Access, data: &[u8]) {
    let run: *mut kvm_run = vcpu.get_kvm_run();
    // SAFETY: the processor left KVM_RUN for this very access and has not run since, so the field
    // named by its exit reason is the one KVM filled; a port's data lie in the mapping of kvm_run
    // where it says, as many as were asked for.
    unsafe {
        let into = match access.space {
            Space::Port => run
                .cast::<u8>()
                .add((*run).__bindgen_anon_1.io.data_offset as usize),
            Space::Memory => (&raw mut (*run).__bindgen_anon_1.mmio.data).cast::<u8>(),
        };
        std::ptr::copy_nonoverlapping(data.as_ptr(), into, data.len().min(access.data.len()));
    }
}

fn run(id: usize, cell: Vcpu, gate: &Gate, buses: &Buses, endings: &UnboundedSender<Ending>) {
    RUN.with(|run| run.set(lock(&cell).get_kvm_run()));
    // SAFETY: pthread_self has no preconditions.
    buses.psci.here(id, unsafe { libc::pthread_self() });
    let mut looked = None;
    let ending = loop {
        match gate.wanted_by(id) {
            Wanted::Run => {}
            Wanted::Pause => {
                let mut vcpu = lock(&cell);
                // A start the machine was answered SUCCESS for is applied
                // before the pause, so that a state taken now has it.
                buses.psci.before_run(id, &vcpu);
                if let Some(ending) = settle(id, &mut vcpu, buses) {
                    break Some(ending);
                }
                gate.rests_now(id, &vcpu);
                buses.hypervisor.sample(&vcpu, &mut looked);
                drop(vcpu);
                let turn = || {
                    if let Some(act) = gate.in_turn.get() {
                        act(id, &lock(&cell));
                    }
                };
                match gate.park(id, turn) {
                    Wanted::Stop => break None,
                    _ => continue,
                }
            }
            Wanted::Stop => break None,
        }
        let mut vcpu = lock(&cell);
        buses.psci.before_run(id, &vcpu);
        match step(id, &mut vcpu, buses) {
            Step::Went => {}
            Step::Interrupted => vcpu.set_kvm_immediate_exit(0),
            Step::Ended(ending) => break Some(ending),
        }
        buses.hypervisor.sample(&vcpu, &mut looked);
    };
    RUN.with(|run| run.set(null_mut()));
    tracing::debug!(?ending, "a processor stops");
    if let Some(ending) = ending {
        let _ = endings.send(ending);
    }
}

#[cfg(test)]
#[path = "vcpu_pause_tests.rs"]
mod pause_tests;

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "vcpu_settle_tests.rs"]
mod settle_tests;

#[cfg(test)]
#[path = "vcpu_alone_tests.rs"]
mod alone_tests;
