//! From the seventeenth rules: the processors a machine borrows from other
//! workers. The record says what the machine is to have while it runs; the worker
//! it is on sees to it, again whenever another worker went and came back, and a
//! machine that stops, hibernates or moves borrows again once it runs.

use virtax_machine::proto as model;

use super::{Answer, Applied, change_machine, machine_at, not_arriving, place, running, settled};
use crate::proto;
use crate::state::{Machines, State};

/// Of how many workers at once a machine may borrow at most.
const MOST_LENDERS: u32 = 4;

/// The room a machine is made with, `most` processors of each of `lenders` workers: none below
/// the seventeenth rules.
pub(super) fn room(state: &State, most: u32, lenders: u32) -> Option<proto::Borrows> {
    (most > 0 && crate::rules::seventeenth(state)).then(|| proto::Borrows {
        most,
        lenders: lenders.clamp(1, MOST_LENDERS),
        loans: Vec::new(),
    })
}

pub(super) fn borrow(state: &mut State, change: proto::BorrowProcessors) -> Applied {
    let machine = machine_at(state, &change.machine)?;
    let has = machine.borrows.clone().unwrap_or_default();
    let asked = proto::Loan {
        cpus: change.cpus,
        from: change.from,
        unguarded: change.unguarded,
    };
    if asked.cpus > 0 && has.loans.contains(&asked) {
        return Ok(Answer::of(machine));
    }
    settled(state, &change.machine)?;
    let machine = machine_at(state, &change.machine)?;
    not_arriving(machine, true)?;
    running(machine)?;
    if asked.cpus == 0 || asked.cpus > has.most {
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
        return Err(no_room(format!(
            "the machine is on {} already: it borrows from another worker",
            asked.from
        )));
    }
    let at = has.loans.iter().position(|loan| loan.from == asked.from);
    if at.is_none() && has.loans.len() >= has.lenders as usize {
        let of: Vec<&str> = has.loans.iter().map(|loan| loan.from.as_str()).collect();
        return Err(no_room(format!(
            "the machine has room to borrow from {} at once, and borrows from {} now",
            match has.lenders {
                1 => "one worker".to_owned(),
                lenders => format!("{lenders} workers"),
            },
            of.join(" and ")
        )));
    }
    // Any of its memory may come to be there, a page at a time.
    let need = place::Need {
        cpus: asked.cpus,
        reach: place::Reach::Anywhere,
        ..place::Need::of_machine(state, machine)
    };
    place::check(state, &asked.from, &need)?;
    change_machine(state, &change.machine, |machine| {
        if let Some(borrows) = &mut machine.borrows {
            match at {
                Some(at) => borrows.loans[at] = asked,
                None => borrows.loans.push(asked),
            }
        }
        Answer::of(&*machine)
    })
}

fn no_room(why: String) -> super::Refusal {
    model::NoRoom {
        why: Some(why),
        ..Default::default()
    }
    .into()
}

pub(super) fn give_back(state: &mut State, change: &proto::GiveBackProcessors) -> Applied {
    change_machine(state, &change.machine, |machine| {
        match &change.from {
            Some(from) => none_of(machine, from),
            None => {
                if let Some(borrows) = &mut machine.borrows {
                    borrows.loans.clear();
                }
            }
        }
        Answer::of(&*machine)
    })
}

/// Whether the machine is to have processors of `worker`'s.
pub(super) fn is_of(machine: &proto::Placed, worker: &str) -> bool {
    machine
        .borrows
        .as_ref()
        .is_some_and(|borrows| borrows.loans.iter().any(|loan| loan.from == worker))
}

/// The machine goes to `worker`, or that is to have no machine's work: it borrows nothing of it.
pub(super) fn none_of(machine: &mut proto::Placed, worker: &str) {
    if let Some(borrows) = &mut machine.borrows {
        borrows.loans.retain(|loan| loan.from != worker);
    }
}

/// The worker is to have no machine's work: those that borrow of it give back what
/// they borrowed.
pub(super) fn nothing_more_of(state: &mut State, worker: &str) {
    let borrowing: Vec<String> = state
        .table::<Machines>()
        .in_order()
        .filter(|machine| is_of(machine, worker))
        .map(|machine| machine.id.clone())
        .collect();
    for id in borrowing {
        state.update::<Machines, _>(&id, |machine| none_of(machine, worker));
    }
}

#[cfg(test)]
mod tests;
