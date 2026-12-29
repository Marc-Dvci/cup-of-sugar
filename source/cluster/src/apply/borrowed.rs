//! From the thirteenth rules: the processors a machine borrows from another
//! worker. The record says what the machine is to have while it runs; the worker
//! it is on sees to it, again whenever the other worker went and came back, and a
//! machine that stops, hibernates or moves borrows again once it runs.

use virtax_machine::proto as model;

use super::{Answer, Applied, change_machine, machine_at, not_arriving, place, running, settled};
use crate::proto;
use crate::state::{Machines, State};

/// The room a machine is made with, none below the thirteenth rules.
pub(super) fn room(state: &State, most: u32) -> Option<proto::Borrows> {
    (most > 0 && crate::rules::thirteenth(state)).then(|| proto::Borrows {
        most,
        ..Default::default()
    })
}

pub(super) fn borrow(state: &mut State, change: proto::BorrowProcessors) -> Applied {
    let machine = machine_at(state, &change.machine)?;
    let has = machine.borrows.clone().unwrap_or_default();
    let asked = proto::Borrows {
        most: has.most,
        cpus: change.cpus,
        from: change.from,
        unguarded: change.unguarded,
    };
    if asked == has && asked.cpus > 0 {
        return Ok(Answer::of(machine));
    }
    settled(state, &change.machine)?;
    let machine = machine_at(state, &change.machine)?;
    not_arriving(machine, true)?;
    running(machine)?;
    if asked.cpus == 0 || asked.cpus > asked.most {
        let shape = machine.shape.clone().unwrap_or_default();
        return Err(model::OverMost {
            most: Some(model::Most {
                cpus: has.most,
                memory: shape.memory,
            }),
        }
        .into());
    }
    if machine.on.as_deref() == Some(asked.from.as_str()) {
        return Err(model::NoRoom {
            why: Some(format!(
                "the machine is on {} already: it borrows from another worker",
                asked.from
            )),
            ..Default::default()
        }
        .into());
    }
    // Any of its memory may come to be there, a page at a time.
    let need = place::Need {
        cpus: asked.cpus,
        reach: place::Reach::Anywhere,
        ..place::Need::of_machine(state, machine)
    };
    place::check(state, &asked.from, need)?;
    change_machine(state, &change.machine, |machine| {
        machine.borrows = Some(asked);
        Answer::of(&*machine)
    })
}

pub(super) fn give_back(state: &mut State, id: &str) -> Applied {
    change_machine(state, id, |machine| {
        machine.borrows = machine.borrows.take().map(nothing);
        Answer::of(&*machine)
    })
}

/// The machine goes to `worker`, and borrows nothing of the worker it is on.
pub(super) fn none_of(machine: &mut proto::Placed, worker: &str) {
    if machine
        .borrows
        .as_ref()
        .is_some_and(|borrows| borrows.from == worker)
    {
        machine.borrows = machine.borrows.take().map(nothing);
    }
}

/// The worker is to have no machine's work: those that borrow of it give back what
/// they borrowed.
pub(super) fn nothing_more_of(state: &mut State, worker: &str) {
    let borrowing: Vec<String> = state
        .table::<Machines>()
        .in_order()
        .filter(|machine| {
            machine
                .borrows
                .as_ref()
                .is_some_and(|borrows| borrows.from == worker)
        })
        .map(|machine| machine.id.clone())
        .collect();
    for id in borrowing {
        state.update::<Machines, _>(&id, |machine| none_of(machine, worker));
    }
}

/// The room alone.
fn nothing(borrows: proto::Borrows) -> proto::Borrows {
    proto::Borrows {
        most: borrows.most,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
