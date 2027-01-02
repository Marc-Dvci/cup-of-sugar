//! The processors a machine borrows of other workers (cluster.proto's Borrows),
//! by both sides: the worker the machine is on has its vmm borrow what the cluster
//! wants it to, and each of the others lends it a spare vmm and an empty memory of the
//! machine's size, for as long as the machine is there.
//!
//! The vmm outlives a lender that is lost, and the machine with it. It also gives
//! back what it borrowed before the machine is paused or captured. So this worker
//! watches what its vmm borrows, and asks for the processors again until each lender
//! gives them. What is asked of one lender does not touch what another lends.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, ensure};
use virtax_vmm as vmm;

use super::{Hand, HeldRegion, Shared, caught_up, fresh, guard, refused, seen_now};
use crate::cluster::Cluster;
use crate::names::{MachineId, MemoryLayerName, NodeName};
use crate::proto as wire;
use crate::state::{Loan, Machine, Phase};
use crate::vmm::Processes;

/// How long the other worker has to say where it waits, and how long the vmm has
/// to borrow: each processor starts in the machine first.
const LENDING: Duration = Duration::from_secs(20);
/// How long the other worker's server has to take a connection: one that lost its power
/// takes none, and nothing else is done to the machine while it is waited for.
const REACHED: Duration = Duration::from_secs(1);
const BORROWING: Duration = Duration::from_secs(60);
/// How often the vmm is asked what it borrows, and how long a lending that failed is
/// not asked for again.
const LOOKS_AGAIN: Duration = Duration::from_millis(200);
const ASKS_AGAIN: Duration = Duration::from_secs(5);

/// What the machine's vmm was last asked to borrow, and when it was looked at.
#[derive(Debug, Default)]
pub(super) struct Borrowed {
    asked: Vec<Loan>,
    looked: Option<Instant>,
    /// When a worker's lending last failed, and why: said until one goes through.
    failed: BTreeMap<NodeName, (Instant, String)>,
    /// The task that watches the vmm while it is to borrow, which ends with this, and of how
    /// many workers it is to then.
    watched: Option<(usize, tokio_util::sync::DropGuard)>,
}

impl Borrowed {
    /// Why this worker's lending failed, if that was only just.
    fn failed_lately(&self, from: &NodeName) -> Option<&String> {
        let (at, why) = self.failed.get(from)?;
        (at.elapsed() < ASKS_AGAIN).then_some(why)
    }
}

/// What the machine is to borrow now: nothing while it moves, whose pages are all to
/// be on the worker it leaves.
fn wants(wanted: &Machine) -> Vec<Loan> {
    wanted
        .borrows
        .iter()
        .filter(|_| wanted.moving.is_none() && wanted.wanted == Phase::Running)
        .flat_map(|borrows| borrows.loans.iter().cloned())
        .collect()
}

/// Whether the vmm, which borrows `now`, has of this worker what is wanted, for what it was
/// `asked`: a worker started again finds its vmm as it left it, and does not know how that was.
fn has(now: &[vmm::straddling::Loan], asked: &[Loan], wants: &Loan) -> bool {
    now.iter()
        .any(|has| has.from == wants.from.0 && has.processors.len() as u32 == wants.cpus)
        && asked
            .iter()
            .all(|asked| asked.from != wants.from || asked == wants)
}

fn secret() -> anyhow::Result<Vec<u8>> {
    let mut bytes = vec![0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("no random bytes for a secret")?;
    Ok(bytes)
}

impl<C: Cluster, P: Processes> Hand<C, P> {
    /// Has the machine's vmm borrow what the cluster wants it to, or give it back. Says
    /// why it does not yet, where a lending failed and is not asked for again so soon.
    pub(super) async fn borrows(
        &mut self,
        id: &MachineId,
        wanted: &Machine,
    ) -> anyhow::Result<Option<String>> {
        if wanted.borrows.is_none() {
            return Ok(None);
        }
        let wants = wants(wanted);
        let Some(running) = self.running.as_mut() else {
            return Ok(None);
        };
        let borrowed = &running.altered.borrowed;
        let asked = borrowed.asked.clone();
        let missing = || wants.iter().filter(|loan| !asked.contains(loan));
        let as_asked = asked.len() == wants.len() && missing().next().is_none();
        if as_asked && borrowed.looked.is_some_and(|at| at.elapsed() < LOOKS_AGAIN) {
            return Ok(None);
        }
        // Nothing is left to do but what failed a moment ago.
        if asked.iter().all(|loan| wants.contains(loan))
            && let Some(why) = missing()
                .map(|loan| borrowed.failed_lately(&loan.from).cloned())
                .collect::<Option<Vec<_>>>()
                .filter(|why| !why.is_empty())
        {
            return Ok(Some(why.join("; ")));
        }
        let mut orders = running.orders.clone();
        let now = orders
            .crossings(vmm::CrossingsRequest {})
            .await
            .map_err(refused("say what the machine borrows"))?
            .into_inner()
            .loans;
        let (right, wrong): (Vec<Loan>, Vec<Loan>) = wants
            .iter()
            .cloned()
            .partition(|loan| has(&now, &asked, loan));
        running.altered.borrowed.looked = Some(Instant::now());
        running.altered.borrowed.asked.clone_from(&right);
        running
            .altered
            .borrowed
            .failed
            .retain(|from, _| wrong.iter().any(|loan| loan.from == *from));
        for loan in &now {
            if right.iter().any(|right| right.from.0 == loan.from) {
                continue;
            }
            tracing::info!(%id, processors = ?loan.processors, from = loan.from, "the machine gives back the processors it borrowed");
            orders
                .give_back(vmm::GiveBackRequest {
                    from: Some(loan.from.clone()),
                })
                .await
                .map_err(refused("give back the processors it borrowed"))?;
        }
        let mut whole = Ok(None);
        for loan in wrong {
            let borrowed = self
                .running
                .as_ref()
                .map(|running| &running.altered.borrowed);
            if let Some(why) = borrowed.and_then(|borrowed| borrowed.failed_lately(&loan.from)) {
                whole = whole.map(|_: Option<String>| Some(why.clone()));
                continue;
            }
            let done = self
                .borrow_from(id, wanted, &loan, &mut orders)
                .await
                .with_context(|| {
                    format!(
                        "it does not borrow {} processors of {} yet",
                        loan.cpus, loan.from
                    )
                });
            if let Some(running) = self.running.as_mut() {
                let borrowed = &mut running.altered.borrowed;
                match &done {
                    Ok(()) => {
                        borrowed.failed.remove(&loan.from);
                        borrowed.asked.push(loan);
                    }
                    Err(error) => {
                        let why = (Instant::now(), format!("{error:#}"));
                        borrowed.failed.insert(loan.from, why);
                    }
                }
            }
            if let Err(error) = done {
                whole = whole.and(Err(error));
            }
        }
        // The vmm of a worker started again is watched from here on too.
        let many = self
            .running
            .as_ref()
            .map_or(0, |running| running.altered.borrowed.asked.len());
        let watched = self
            .running
            .as_ref()
            .and_then(|running| running.altered.borrowed.watched.as_ref())
            .map_or(0, |(many, _)| *many);
        if watched != many {
            let watched = (many > 0).then(|| (many, self.watch(orders, many)));
            if let Some(running) = self.running.as_mut() {
                running.altered.borrowed.watched = watched;
            }
        }
        whole
    }

    /// Wakes the work when the vmm borrows of fewer workers than it is to, `many`: at once, then
    /// less and less often while that stays so.
    fn watch(&self, mut orders: crate::vmm::Orders, many: usize) -> tokio_util::sync::DropGuard {
        let ends = tokio_util::sync::CancellationToken::new();
        let (ended, wake) = (ends.clone(), self.wake.clone());
        tokio::spawn(async move {
            let watching = async {
                let mut again = LOOKS_AGAIN;
                loop {
                    tokio::time::sleep(again).await;
                    match orders.crossings(vmm::CrossingsRequest {}).await {
                        Ok(now) if now.get_ref().loans.len() < many => {
                            if wake.send(()).is_err() {
                                return;
                            }
                            again = (again * 2).min(ASKS_AGAIN);
                        }
                        Ok(_) => again = LOOKS_AGAIN,
                        // The vmm is gone, or answers another worker's program next.
                        Err(_) => return,
                    }
                }
            };
            tokio::select! {
                () = watching => {}
                () = ended.cancelled() => {}
            }
        });
        ends.drop_guard()
    }

    async fn borrow_from(
        &self,
        id: &MachineId,
        wanted: &Machine,
        wants: &Loan,
        orders: &mut crate::vmm::Orders,
    ) -> anyhow::Result<()> {
        let mut peer = self
            .parts
            .cluster
            .peer(&wants.from)
            .ok_or_else(|| anyhow!("no client reaches it"))?;
        if let Some(at) = self.parts.cluster.worker_at(&wants.from) {
            let server = (at, virtax_cluster::ports::WORKERS);
            tokio::time::timeout(REACHED, tokio::net::TcpStream::connect(server))
                .await
                .context("its server does not answer")?
                .context("its server takes no connection")?;
        }
        let secret = secret()?;
        let seen = seen_now(self.running.as_ref()).await?;
        let lend = wire::LendRequest {
            machine: id.0.clone(),
            from: self.node().0,
            position: self.parts.cluster.position(),
            memory: wanted.most().memory,
            secret: secret.clone(),
            assets: seen.map(|seen| seen.assets),
        };
        let address = tokio::time::timeout(LENDING, peer.lend(lend))
            .await
            .context("it does not answer")?
            .map_err(|status| anyhow!("{}", status.message().to_owned()))?
            .into_inner()
            .address;
        let borrow = vmm::BorrowRequest {
            address,
            secret,
            processors: wants.cpus,
            unsettled: wants.unguarded,
            from: wants.from.0.clone(),
        };
        let borrowed = tokio::time::timeout(BORROWING, orders.borrow(borrow))
            .await
            .context("the vmm does not say whether it does")?
            .map_err(refused("borrow processors"))?
            .into_inner()
            .borrowed;
        tracing::info!(%id, all_borrowed = ?borrowed, from = %wants.from, "the machine runs on another worker's processors too");
        Ok(())
    }

    /// Has the machine give back what it borrows before all of it goes elsewhere.
    pub(super) async fn give_back_first(&mut self, id: &MachineId) -> anyhow::Result<()> {
        let Some(running) = self.running.as_mut() else {
            return Ok(());
        };
        if std::mem::take(&mut running.altered.borrowed.asked).is_empty() {
            return Ok(());
        }
        running.altered.borrowed.looked = None;
        tracing::info!(%id, "the machine gives back the processors it borrowed before it moves");
        running
            .orders
            .give_back(vmm::GiveBackRequest { from: None })
            .await
            .map_err(refused("give back the processors it borrowed"))?;
        Ok(())
    }
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Lends a machine of another worker's a vmm here, which waits for it at an
    /// address of this host's, `at`. The cluster has agreed the lending first.
    pub(super) async fn lend(
        self: &Arc<Self>,
        request: wire::LendRequest,
        at: IpAddr,
    ) -> anyhow::Result<String> {
        let id = MachineId::from(request.machine.as_str());
        let from = NodeName::from(request.from.as_str());
        ensure!(
            self.parts.cluster.held().is_none(),
            "this worker cannot follow the cluster, so it lends no processors"
        );
        caught_up(&*self.parts.cluster, request.position).await;
        let state = self.parts.cluster.state();
        let agreed = state.machines.get(&id).is_some_and(|machine| {
            machine.on.as_ref() == Some(&from)
                && wants(machine).iter().any(|loan| loan.from == self.node())
        });
        ensure!(
            agreed,
            "the cluster has not agreed that {id} borrows of this worker"
        );
        let seen = match &request.assets {
            None => None,
            Some(assets) => Some(self.assets_of(&from, assets).await?),
        };
        let (socket, mut orders) = self.spare().await?;
        let taken = guard::Taken::new(
            socket,
            Arc::clone(&self.parts.processes),
            Arc::clone(&self.gate),
        );
        let name = fresh(&format!("lent-{id}"));
        let own = MemoryLayerName::from(name.as_str());
        let made = self.parts.memory.create(request.memory, &[], &own)?;
        let region = HeldRegion {
            name: made.name,
            at: 0,
            size: request.memory,
            under: made.under,
            own: made.own,
            unsure: false,
        };
        let lent = async {
            self.parts.memory.map(&region.name, &name, 0)?;
            let answer = orders
                .lend(vmm::LendRequest {
                    at: std::net::SocketAddr::new(at, 0).to_string(),
                    secret: request.secret,
                    memory: name.clone(),
                    seen,
                })
                .await
                .map_err(refused("lend processors"))?;
            anyhow::Ok(answer.into_inner().address)
        }
        .await;
        let shared = Arc::clone(self);
        let ending = async move {
            if let Err(error) = taken.end().await {
                tracing::error!(%id, "a vmm that lent a machine processors is not ended: {error:#}");
            }
            shared.parts.memory.unmap(&name);
            shared.let_go_of(&id, &[region]).await;
        };
        let address = match lent {
            Ok(address) => address,
            Err(error) => {
                ending.await;
                return Err(error);
            }
        };
        let machine = request.machine;
        tracing::info!(machine, %from, address, "this worker lends a machine processors");
        tokio::spawn(async move {
            // Answered once it is over, whichever side ended it.
            let over = orders.lent(vmm::LentRequest {}).await;
            tracing::info!(
                machine,
                failed = over.is_err(),
                "a machine is no longer lent processors here"
            );
            ending.await;
        });
        Ok(address)
    }

    /// The very assets the machine sees where it is, as a file on this worker.
    async fn assets_of(&self, from: &NodeName, assets: &str) -> anyhow::Result<vmm::Seen> {
        let name = assets.parse()?;
        let kept = virtax_vmm::assets::seen::kept(&self.parts.processes.assets(), &name);
        if !kept.exists() {
            self.fetch_assets(from, true, assets)
                .await
                .with_context(|| format!("the assets the machine sees do not come from {from}"))?;
        }
        Ok(vmm::Seen {
            assets: assets.to_owned(),
            file: kept.display().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loan(from: &str, cpus: u32) -> Loan {
        Loan {
            cpus,
            from: NodeName::from(from),
            unguarded: false,
        }
    }

    fn machine(loans: Option<Vec<Loan>>) -> Machine {
        Machine {
            borrows: loans.map(|loans| crate::state::Borrows {
                most: 4,
                lenders: 2,
                loans,
            }),
            ..super::super::alter::plain()
        }
    }

    #[test]
    fn a_machine_borrows_while_it_runs_and_does_not_move() {
        let two = || vec![loan("worker-1", 2), loan("worker-3", 4)];
        assert_eq!(wants(&machine(None)), []);
        assert_eq!(wants(&machine(Some(Vec::new()))), []);
        assert_eq!(wants(&machine(Some(two()))), two());
        let mut moves = machine(Some(two()));
        moves.moving = Some(NodeName::from("worker-2"));
        assert_eq!(wants(&moves), []);
        let mut stops = machine(Some(two()));
        stops.wanted = Phase::Stopped;
        assert_eq!(wants(&stops), []);
    }

    #[test]
    fn what_it_has_of_one_worker_is_right_whatever_it_has_of_another() {
        let now = [
            vmm::straddling::Loan {
                from: "worker-1".into(),
                processors: vec![4, 5],
            },
            vmm::straddling::Loan {
                from: "worker-3".into(),
                processors: vec![8],
            },
        ];
        // As a worker started again sees it: how the vmm was asked it does not know.
        assert!(has(&now, &[], &loan("worker-1", 2)));
        assert!(!has(&now, &[], &loan("worker-3", 2)));
        assert!(!has(&now, &[], &loan("worker-2", 2)));
        let unguarded = Loan {
            unguarded: true,
            ..loan("worker-1", 2)
        };
        assert!(!has(&now, &[loan("worker-1", 2)], &unguarded));
        assert!(has(&now, &[loan("worker-3", 4)], &loan("worker-1", 2)));
    }

    #[test]
    fn no_two_lendings_have_the_same_secret() {
        let (one, other) = (secret().unwrap(), secret().unwrap());
        assert_eq!((one.len(), other.len()), (32, 32));
        assert_ne!(one, other);
    }
}
