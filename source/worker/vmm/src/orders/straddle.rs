//! The orders of a machine that straddles two servers: a spare vmm lends it
//! processors, its own borrows them and gives them back.

use tonic::{Response, Status};
use virtax_machine::Phase;

use super::{Held, Holding, Shared, busy, ending, unoccupied, wrong_phase};
use crate::proto;
use crate::vm::bus::lock;
#[cfg(target_arch = "x86_64")]
use crate::vm::straddle::{How, Secret, away::Lent};

/// What a vmm lends now.
#[cfg(target_arch = "x86_64")]
pub(super) type Lending = Option<Lent>;
#[cfg(not(target_arch = "x86_64"))]
pub(super) type Lending = ();

fn cannot(error: &anyhow::Error) -> Status {
    Status::unavailable(format!("{error:#}"))
}

#[cfg(not(target_arch = "x86_64"))]
fn not_here() -> Status {
    Status::unimplemented("only an x86-64 machine straddles two servers")
}

#[cfg(target_arch = "x86_64")]
fn secret(bytes: &[u8]) -> Result<Secret, Status> {
    bytes
        .try_into()
        .map_err(|_| Status::invalid_argument("a lending's secret is 32 bytes"))
}

/// The machine that runs in `holding`.
fn running(holding: &mut Holding) -> Result<&mut Held, Status> {
    let Holding::Busy(held) = holding else {
        return Err(unoccupied());
    };
    if held.ending {
        return Err(ending());
    }
    match (held.phase, &held.vm) {
        (Phase::Running, Some(_)) => Ok(held),
        (phase, _) => Err(wrong_phase(phase)),
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn lend(
    shared: &Shared,
    request: &proto::LendRequest,
) -> Result<Response<proto::LendAnswer>, Status> {
    let at = request
        .at
        .parse()
        .map_err(|_| Status::invalid_argument("a lending waits at an address and a port"))?;
    let memory =
        request.memory.as_str().try_into().map_err(|_| {
            Status::invalid_argument("the memory's name is none of the host module's")
        })?;
    let assets = request
        .seen
        .as_ref()
        .map(|seen| {
            let taken = seen
                .assets
                .parse()
                .map_err(|_| Status::invalid_argument("the assets' name does not read"))?;
            crate::assets::Shown::open_as(std::path::Path::new(&seen.file), &taken)
                .map(|shown| shown.mapping())
                .map_err(super::unshown)
        })
        .transpose()?;
    if let Holding::Busy(held) = &*lock(&shared.holding) {
        return Err(wrong_phase(held.phase));
    }
    let mut lending = lock(&shared.lending);
    if lending.as_ref().is_some_and(|lent| !*lent.ended().borrow()) {
        return Err(Status::failed_precondition(
            "this vmm lends a machine processors already",
        ));
    }
    let lent = Lent::begin(at, secret(&request.secret)?, memory, assets)
        .map_err(|error| cannot(&error))?;
    let address = lent.address().to_string();
    tracing::info!(%address, "waiting for a machine to lend processors to");
    *lending = Some(lent);
    Ok(Response::new(proto::LendAnswer { address }))
}

/// Whether what this vmm lends is over, and when that changes; none when it lends
/// nothing.
#[cfg(target_arch = "x86_64")]
pub(super) fn lent(shared: &Shared) -> Option<tokio::sync::watch::Receiver<bool>> {
    lock(&shared.lending).as_ref().map(Lent::ended)
}

#[cfg(target_arch = "x86_64")]
pub(super) fn borrow(
    shared: &Shared,
    request: &proto::BorrowRequest,
) -> Result<Response<proto::Straddling>, Status> {
    let address = request
        .address
        .parse()
        .map_err(|_| Status::invalid_argument("a lending server is an address and a port"))?;
    let secret = secret(&request.secret)?;
    let mut holding = lock(&shared.holding);
    let held = running(&mut holding)?;
    let vm = held.vm.as_ref().ok_or_else(unoccupied)?;
    let how = How {
        settles: !request.unsettled,
        ..How::default()
    };
    vm.borrow_processors(&request.from, address, &secret, request.processors, &how)
        .map_err(|error| {
            tracing::warn!(error = format!("{error:#}"), "no processors are borrowed");
            cannot(&error)
        })?;
    Ok(Response::new(straddling(vm)))
}

#[cfg(target_arch = "x86_64")]
pub(super) fn give_back(
    shared: &Shared,
    request: &proto::GiveBackRequest,
) -> Result<Response<proto::Busy>, Status> {
    let mut holding = lock(&shared.holding);
    let held = running(&mut holding)?;
    let vm = held.vm.as_ref().ok_or_else(unoccupied)?;
    vm.give_back_processors(request.from.as_deref())
        .map_err(|error| cannot(&error))?;
    Ok(Response::new(busy(held)))
}

#[cfg(target_arch = "x86_64")]
pub(super) fn crossings(shared: &Shared) -> Result<Response<proto::Straddling>, Status> {
    let mut holding = lock(&shared.holding);
    let held = running(&mut holding)?;
    let vm = held.vm.as_ref().ok_or_else(unoccupied)?;
    Ok(Response::new(straddling(vm)))
}

#[cfg(target_arch = "x86_64")]
fn straddling(vm: &crate::vm::Vm) -> proto::Straddling {
    let mut all = proto::Straddling::default();
    for (from, processors, crossed) in vm.straddling() {
        let processors: Vec<u32> = processors.into_iter().map(u32::from).collect();
        all.borrowed.extend(&processors);
        all.loans.push(proto::straddling::Loan { from, processors });
        all.pages_in += crossed.came_pages;
        all.pages_out += crossed.sent_pages;
        all.waits += crossed.waits;
        all.waited_us += u64::try_from(crossed.waited.as_micros()).unwrap_or(u64::MAX);
        all.settled += crossed.settled;
        all.settled_pages += crossed.settled_pages;
    }
    all
}

#[cfg(not(target_arch = "x86_64"))]
mod nowhere {
    use super::*;

    pub(in crate::orders) fn lend(
        _: &Shared,
        _: &proto::LendRequest,
    ) -> Result<Response<proto::LendAnswer>, Status> {
        Err(not_here())
    }

    pub(in crate::orders) fn lent(_: &Shared) -> Option<tokio::sync::watch::Receiver<bool>> {
        None
    }

    pub(in crate::orders) fn borrow(
        _: &Shared,
        _: &proto::BorrowRequest,
    ) -> Result<Response<proto::Straddling>, Status> {
        Err(not_here())
    }

    pub(in crate::orders) fn give_back(
        shared: &Shared,
        _: &proto::GiveBackRequest,
    ) -> Result<Response<proto::Busy>, Status> {
        let mut holding = lock(&shared.holding);
        Ok(Response::new(busy(running(&mut holding)?)))
    }

    pub(in crate::orders) fn crossings(
        shared: &Shared,
    ) -> Result<Response<proto::Straddling>, Status> {
        running(&mut lock(&shared.holding))?;
        Ok(Response::new(proto::Straddling::default()))
    }
}
#[cfg(not(target_arch = "x86_64"))]
pub(super) use nowhere::{borrow, crossings, give_back, lend, lent};
