//! The processors a machine borrows of another worker (cluster.proto's Borrows),
//! by both workers: the one the machine is on has its vmm borrow what the cluster
//! wants it to, and the other lends it a spare vmm and an empty memory of the
//! machine's size, for as long as the machine is there.
//!
//! The vmm outlives a lender that is lost, and the machine with it. It also gives
//! back what it borrowed before the machine is paused or captured. So this worker
//! watches what its vmm borrows, and asks for the processors again until the lender
//! gives them.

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
use crate::state::{Borrows, Machine, Phase};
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
    asked: Option<Borrows>,
    looked: Option<Instant>,
    /// When a lending last failed, and why: said until one goes through.
    failed: Option<(Instant, String)>,
    /// The task that watches the vmm while it is to borrow, which ends with this.
    watched: Option<tokio_util::sync::DropGuard>,
}

/// What the machine is to borrow now: nothing while it moves, whose pages are all to
/// be on the worker it leaves.
fn wants(wanted: &Machine) -> Option<&Borrows> {
    wanted
        .borrows
        .as_ref()
        .filter(|borrows| borrows.cpus > 0)
        .filter(|_| wanted.moving.is_none() && wanted.wanted == Phase::Running)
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
        let wants = wants(wanted).cloned();
        let Some(running) = self.running.as_mut() else {
            return Ok(None);
        };
        let lately = |at: Option<Instant>, within| at.is_some_and(|at| at.elapsed() < within);
        let borrowed = &running.altered.borrowed;
        let as_asked = borrowed.asked == wants;
        if as_asked && lately(borrowed.looked, LOOKS_AGAIN) {
            return Ok(None);
        }
        if !as_asked
            && wants.is_some()
            && let Some((at, why)) = &borrowed.failed
            && lately(Some(*at), ASKS_AGAIN)
        {
            return Ok(Some(why.clone()));
        }
        let mut orders = running.orders.clone();
        let now = orders
            .crossings(vmm::CrossingsRequest {})
            .await
            .map_err(refused("say what the machine borrows"))?
            .into_inner()
            .borrowed;
        // A worker started again finds its vmm as it left it: from whom it borrows it
        // does not say, and is taken for right when it is as many.
        let right = match &wants {
            None => now.is_empty(),
            Some(wants) => {
                now.len() as u32 == wants.cpus
                    && borrowed.asked.as_ref().is_none_or(|asked| asked == wants)
            }
        };
        running.altered.borrowed = Borrowed {
            asked: right.then(|| wants.clone()).flatten(),
            looked: Some(Instant::now()),
            failed: None,
            watched: running
                .altered
                .borrowed
                .watched
                .take()
                .filter(|_| wants.is_some()),
        };
        if right {
            // The vmm of a worker started again is watched from here on.
            if wants.is_some() && running.altered.borrowed.watched.is_none() {
                let watched = self.watch(orders);
                if let Some(running) = self.running.as_mut() {
                    running.altered.borrowed.watched = Some(watched);
                }
            }
            return Ok(None);
        }
        if !now.is_empty() {
            tracing::info!(%id, processors = ?now, "the machine gives back the processors it borrowed");
            orders
                .give_back(vmm::GiveBackRequest {})
                .await
                .map_err(refused("give back the processors it borrowed"))?;
        }
        let Some(wants) = wants else {
            return Ok(None);
        };
        let done = self
            .borrow_from(id, wanted, &wants, &mut orders)
            .await
            .with_context(|| {
                format!(
                    "it does not borrow {} processors of {} yet",
                    wants.cpus, wants.from
                )
            });
        let watched = done.is_ok().then(|| self.watch(orders));
        if let Some(running) = self.running.as_mut() {
            let borrowed = &mut running.altered.borrowed;
            borrowed.watched = watched.or_else(|| borrowed.watched.take());
            match &done {
                Ok(()) => borrowed.asked = Some(wants.clone()),
                Err(error) => borrowed.failed = Some((Instant::now(), format!("{error:#}"))),
            }
        }
        done.map(|()| None)
    }

    /// Wakes the work when the vmm borrows nothing, though it is to: at once, then less
    /// and less often while that stays so.
    fn watch(&self, mut orders: crate::vmm::Orders) -> tokio_util::sync::DropGuard {
        let ends = tokio_util::sync::CancellationToken::new();
        let (ended, wake) = (ends.clone(), self.wake.clone());
        tokio::spawn(async move {
            let watching = async {
                let mut again = LOOKS_AGAIN;
                loop {
                    tokio::time::sleep(again).await;
                    match orders.crossings(vmm::CrossingsRequest {}).await {
                        Ok(now) if now.get_ref().borrowed.is_empty() => {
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
        wants: &Borrows,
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
        };
        let borrowed = tokio::time::timeout(BORROWING, orders.borrow(borrow))
            .await
            .context("the vmm does not say whether it does")?
            .map_err(refused("borrow processors"))?
            .into_inner()
            .borrowed;
        tracing::info!(%id, processors = ?borrowed, from = %wants.from, "the machine runs on another worker's processors too");
        Ok(())
    }

    /// Has the machine give back what it borrows before all of it goes elsewhere.
    pub(super) async fn give_back_first(&mut self, id: &MachineId) -> anyhow::Result<()> {
        let Some(running) = self.running.as_mut() else {
            return Ok(());
        };
        if running.altered.borrowed.asked.take().is_none() {
            return Ok(());
        }
        running.altered.borrowed.looked = None;
        tracing::info!(%id, "the machine gives back the processors it borrowed before it moves");
        running
            .orders
            .give_back(vmm::GiveBackRequest {})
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
                && wants(machine).is_some_and(|borrows| borrows.from == self.node())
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

    fn machine(borrows: Option<Borrows>) -> Machine {
        Machine {
            borrows,
            ..super::super::alter::plain()
        }
    }

    #[test]
    fn a_machine_borrows_while_it_runs_and_does_not_move() {
        let of = |cpus| {
            Some(Borrows {
                most: 4,
                cpus,
                from: NodeName::from("worker-1"),
                unguarded: false,
            })
        };
        assert_eq!(wants(&machine(None)), None);
        assert_eq!(wants(&machine(of(0))), None);
        assert_eq!(wants(&machine(of(2))), of(2).as_ref());
        let mut moves = machine(of(2));
        moves.moving = Some(NodeName::from("worker-2"));
        assert_eq!(wants(&moves), None);
        let mut stops = machine(of(2));
        stops.wanted = Phase::Stopped;
        assert_eq!(wants(&stops), None);
    }

    #[test]
    fn no_two_lendings_have_the_same_secret() {
        let (one, other) = (secret().unwrap(), secret().unwrap());
        assert_eq!((one.len(), other.len()), (32, 32));
        assert_ne!(one, other);
    }
}
