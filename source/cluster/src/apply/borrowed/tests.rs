use prost::Message;

use crate::apply::{Outcome, apply_to};
use crate::proto::{self, change::Change, reported::Reported};
use crate::state::State;
use virtax_machine::proto::{self as model, Architecture, Has, Phase};

fn at(rules: u32) -> State {
    let mut state = State::from(proto::State {
        rules,
        ..Default::default()
    });
    for (name, cpus) in [("home", 8), ("lender", 8), ("another", 8), ("small", 1)] {
        done::<proto::Member>(tell(
            &mut state,
            Change::Join(proto::JoinNode {
                name: name.into(),
                at: format!("10.0.0.{}", name.len()),
                kind: proto::NodeKind::Worker as i32,
                applies: Some(crate::APPLIES),
                has: Some(Has {
                    architecture: Architecture::X8664 as i32,
                    interrupt_controllers: Vec::new(),
                }),
            }),
        ));
        tell(
            &mut state,
            Change::Capacity(proto::Capacity {
                node: name.into(),
                cpus,
                memory_total: 16 << 30,
                ..Default::default()
            }),
        );
    }
    done::<model::Disk>(tell(
        &mut state,
        Change::CreateDisk(proto::CreateDisk {
            id: "dsk_1".into(),
            size: 1 << 30,
            live: "dsk_1-live".into(),
            base: "dsk_1-base".into(),
            ..Default::default()
        }),
    ));
    tell(
        &mut state,
        Change::Reported(proto::Reported {
            reported: Some(Reported::Ready(proto::ReadyDisk {
                disk: "dsk_1".into(),
                ..Default::default()
            })),
            ..Default::default()
        }),
    );
    state
}

fn tell(state: &mut State, change: Change) -> Outcome {
    apply_to(
        state,
        proto::Change {
            change: Some(change),
        },
    )
}

fn done<M: Message + Default>(outcome: Outcome) -> M {
    match outcome {
        Outcome::Done(answer) => answer.decode().expect("the answer reads"),
        Outcome::Refused(refusal) => panic!("refused: {refusal:?}"),
    }
}

fn refused(outcome: Outcome) -> String {
    match outcome {
        Outcome::Refused(refusal) => refusal.detail_type,
        Outcome::Done(answer) => panic!("done: {answer:?}"),
    }
}

/// A machine on `home` with room to borrow `most` of one worker, which runs.
fn runs(state: &mut State, most: u32) -> proto::Placed {
    runs_with(state, most, None)
}

fn runs_with(state: &mut State, most: u32, lenders: Option<u32>) -> proto::Placed {
    let made: proto::Placed = done(tell(
        state,
        Change::CreateMachine(proto::CreateMachine {
            id: "mch_1".into(),
            on: "home".into(),
            start: Some(model::Start {
                from: Some(model::start::From::Oci(Box::new(model::FromOci {
                    disk: "dsk_1".into(),
                    size: Some(model::Size {
                        cpus: 2,
                        memory: 1 << 30,
                        most: None,
                    }),
                    inside: Some(model::Inside {
                        run: Some(model::Run {
                            command: vec!["/work".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    interrupt_controller: None,
                    borrows: Some(most),
                    lenders,
                }))),
            }),
            ..Default::default()
        }),
    ));
    tell(
        state,
        Change::Reported(proto::Reported {
            reported: Some(Reported::Transition(proto::Transition {
                machine: "mch_1".into(),
                to: Phase::Running as i32,
                on: "home".into(),
            })),
            ..Default::default()
        }),
    );
    made
}

fn borrow(state: &mut State, from: &str, cpus: u32) -> Outcome {
    tell(
        state,
        Change::BorrowProcessors(proto::BorrowProcessors {
            machine: "mch_1".into(),
            from: from.into(),
            cpus,
            unguarded: false,
        }),
    )
}

fn give_back(state: &mut State, from: Option<&str>) -> Outcome {
    tell(
        state,
        Change::GiveBackProcessors(proto::GiveBackProcessors {
            machine: "mch_1".into(),
            from: from.map(Into::into),
        }),
    )
}

/// How many it has room for of one worker, and what it borrows of the first and how many.
fn has(placed: &proto::Placed) -> (u32, u32, &str) {
    let borrows = placed.borrows.as_ref().expect("room to borrow");
    let first = borrows.loans.first();
    (
        borrows.most,
        first.map_or(0, |loan| loan.cpus),
        first.map_or("", |loan| &loan.from),
    )
}

/// What it borrows, of each.
fn all(placed: &proto::Placed) -> Vec<(u32, &str)> {
    let borrows = placed.borrows.as_ref().expect("room to borrow");
    borrows
        .loans
        .iter()
        .map(|loan| (loan.cpus, loan.from.as_str()))
        .collect()
}

#[test]
fn a_machine_borrows_what_it_has_room_for_and_gives_it_back() {
    let mut state = at(crate::rules::SEVENTEENTH);
    assert_eq!(has(&runs(&mut state, 4)), (4, 0, ""));
    let placed: proto::Placed = done(borrow(&mut state, "lender", 4));
    assert_eq!(has(&placed), (4, 4, "lender"));
    // Asked again it is as it was.
    let placed: proto::Placed = done(borrow(&mut state, "lender", 4));
    assert_eq!(has(&placed), (4, 4, "lender"));
    let placed: proto::Placed = done(give_back(&mut state, None));
    assert_eq!(has(&placed), (4, 0, ""));
}

#[test]
fn it_borrows_no_more_than_that_and_of_no_worker_that_cannot_lend() {
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    assert_eq!(
        refused(borrow(&mut state, "lender", 5)),
        "virtax.machine.OverMost"
    );
    assert_eq!(
        refused(borrow(&mut state, "lender", 0)),
        "virtax.machine.OverMost"
    );
    assert_eq!(
        refused(borrow(&mut state, "home", 2)),
        "virtax.machine.NoRoom"
    );
    refused(borrow(&mut state, "nobody", 2));
}

#[test]
fn a_machine_borrows_of_as_many_workers_as_it_was_made_for() {
    let mut state = at(crate::rules::SEVENTEENTH);
    let made = runs_with(&mut state, 4, Some(2));
    assert_eq!(made.borrows.expect("room to borrow").lenders, 2);
    done::<proto::Placed>(borrow(&mut state, "lender", 4));
    let placed: proto::Placed = done(borrow(&mut state, "another", 2));
    assert_eq!(all(&placed), [(4, "lender"), (2, "another")]);
    // Of one it has some of already it has so many from then on.
    let placed: proto::Placed = done(borrow(&mut state, "lender", 1));
    assert_eq!(all(&placed), [(1, "lender"), (2, "another")]);
    let placed: proto::Placed = done(give_back(&mut state, Some("lender")));
    assert_eq!(all(&placed), [(2, "another")]);
    done::<proto::Placed>(borrow(&mut state, "lender", 4));
    let placed: proto::Placed = done(give_back(&mut state, None));
    assert_eq!(all(&placed), []);
}

#[test]
fn and_of_no_more_at_once() {
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    assert_eq!(
        refused(borrow(&mut state, "another", 2)),
        "virtax.machine.NoRoom"
    );
    let most = runs_with(&mut at(crate::rules::SEVENTEENTH), 1, Some(9));
    assert_eq!(most.borrows.expect("room to borrow").lenders, 4);
}

#[test]
fn what_it_borrows_of_one_worker_stays_when_another_drains() {
    use crate::apply::place::{given_to, given_to_walked};
    let mut state = at(crate::rules::SEVENTEENTH);
    runs_with(&mut state, 4, Some(2));
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    done::<proto::Placed>(borrow(&mut state, "another", 2));
    for worker in ["lender", "another"] {
        assert_eq!(given_to(&state, worker), 1 << 30);
        assert_eq!(given_to_walked(&state, worker), 1 << 30);
    }
    done::<proto::Member>(tell(
        &mut state,
        Change::Drain(proto::DrainNode {
            node: "lender".into(),
        }),
    ));
    let machine = crate::apply::machine_at(&state, "mch_1").expect("it is there");
    assert_eq!(all(machine), [(2, "another")]);
    assert_eq!(given_to(&state, "lender"), 0);
    assert_eq!(given_to(&state, "another"), 1 << 30);
}

#[test]
fn a_machine_made_without_room_borrows_nothing() {
    let mut state = at(crate::rules::SEVENTEENTH);
    assert_eq!(runs(&mut state, 0).borrows, None);
    assert_eq!(
        refused(borrow(&mut state, "lender", 1)),
        "virtax.machine.OverMost"
    );
}

#[test]
fn a_machine_that_moves_to_its_lender_borrows_of_it_no_more() {
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    let placed: proto::Placed = done(tell(
        &mut state,
        Change::MoveMachine(proto::MoveMachine {
            machine: "mch_1".into(),
            to: "lender".into(),
            ..Default::default()
        }),
    ));
    assert_eq!(has(&placed), (4, 0, ""));
}

#[test]
fn a_machine_that_wakes_on_its_lender_borrows_of_it_no_more() {
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    done::<proto::Wanted>(tell(
        &mut state,
        Change::HibernateMachine(proto::HibernateMachine {
            machine: "mch_1".into(),
        }),
    ));
    tell(
        &mut state,
        Change::Reported(proto::Reported {
            reported: Some(Reported::Transition(proto::Transition {
                machine: "mch_1".into(),
                to: Phase::Hibernated as i32,
                on: "home".into(),
            })),
            ..Default::default()
        }),
    );
    // It wakes elsewhere once the worker it was on has let go of its disk.
    tell(
        &mut state,
        Change::Reported(proto::Reported {
            reported: Some(Reported::Dropped(proto::reported::Dropped {
                node: "home".into(),
                volumes: vec!["dsk_1".into()],
            })),
            ..Default::default()
        }),
    );
    done::<proto::Wanted>(tell(
        &mut state,
        Change::WakeMachine(proto::WakeMachine {
            machine: "mch_1".into(),
            on: "lender".into(),
        }),
    ));
    let machine = crate::apply::machine_at(&state, "mch_1").expect("it is there");
    assert_eq!(machine.on.as_deref(), Some("lender"));
    assert_eq!(has(machine), (4, 0, ""));
}

#[test]
fn what_it_borrows_is_room_the_lender_has_given() {
    use crate::apply::place::{given_to, given_to_walked};
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    let given = |state: &State| {
        let given = given_to(state, "lender");
        assert_eq!(given, given_to_walked(state, "lender"));
        given
    };
    assert_eq!(given(&state), 0);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    assert_eq!(given(&state), 1 << 30);
    done::<proto::Placed>(give_back(&mut state, None));
    assert_eq!(given(&state), 0);
}

#[test]
fn a_worker_that_drains_lends_nothing_more() {
    let mut state = at(crate::rules::SEVENTEENTH);
    runs(&mut state, 4);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    let drained: proto::Member = done(tell(
        &mut state,
        Change::Drain(proto::DrainNode {
            node: "lender".into(),
        }),
    ));
    assert_eq!(drained.membership(), proto::Membership::Drained);
    let machine = crate::apply::machine_at(&state, "mch_1").expect("it is there");
    assert_eq!(has(machine), (4, 0, ""));
    refused(borrow(&mut state, "lender", 2));
}

#[test]
fn below_the_seventeenth_rules_there_is_no_room_and_no_borrowing() {
    let mut state = at(crate::rules::TWELFTH);
    assert_eq!(runs(&mut state, 4).borrows, None);
    refused(borrow(&mut state, "lender", 1));
}
