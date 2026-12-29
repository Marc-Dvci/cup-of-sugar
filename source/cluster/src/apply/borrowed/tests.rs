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
    for (name, cpus) in [("home", 8), ("lender", 8), ("small", 1)] {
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

/// A machine on `home` with room to borrow `most`, which runs.
fn runs(state: &mut State, most: u32) -> proto::Placed {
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

fn has(placed: &proto::Placed) -> (u32, u32, &str) {
    let borrows = placed.borrows.as_ref().expect("room to borrow");
    (borrows.most, borrows.cpus, &borrows.from)
}

#[test]
fn a_machine_borrows_what_it_has_room_for_and_gives_it_back() {
    let mut state = at(crate::rules::THIRTEENTH);
    assert_eq!(has(&runs(&mut state, 4)), (4, 0, ""));
    let placed: proto::Placed = done(borrow(&mut state, "lender", 4));
    assert_eq!(has(&placed), (4, 4, "lender"));
    // Asked again it is as it was.
    let placed: proto::Placed = done(borrow(&mut state, "lender", 4));
    assert_eq!(has(&placed), (4, 4, "lender"));
    let placed: proto::Placed = done(tell(
        &mut state,
        Change::GiveBackProcessors(proto::GiveBackProcessors {
            machine: "mch_1".into(),
        }),
    ));
    assert_eq!(has(&placed), (4, 0, ""));
}

#[test]
fn it_borrows_no_more_than_that_and_of_no_worker_that_cannot_lend() {
    let mut state = at(crate::rules::THIRTEENTH);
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
fn a_machine_made_without_room_borrows_nothing() {
    let mut state = at(crate::rules::THIRTEENTH);
    assert_eq!(runs(&mut state, 0).borrows, None);
    assert_eq!(
        refused(borrow(&mut state, "lender", 1)),
        "virtax.machine.OverMost"
    );
}

#[test]
fn a_machine_that_moves_to_its_lender_borrows_of_it_no_more() {
    let mut state = at(crate::rules::THIRTEENTH);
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
    let mut state = at(crate::rules::THIRTEENTH);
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
    let mut state = at(crate::rules::THIRTEENTH);
    runs(&mut state, 4);
    let given = |state: &State| {
        let given = given_to(state, "lender");
        assert_eq!(given, given_to_walked(state, "lender"));
        given
    };
    assert_eq!(given(&state), 0);
    done::<proto::Placed>(borrow(&mut state, "lender", 2));
    assert_eq!(given(&state), 1 << 30);
    done::<proto::Placed>(tell(
        &mut state,
        Change::GiveBackProcessors(proto::GiveBackProcessors {
            machine: "mch_1".into(),
        }),
    ));
    assert_eq!(given(&state), 0);
}

#[test]
fn a_worker_that_drains_lends_nothing_more() {
    let mut state = at(crate::rules::THIRTEENTH);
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
fn below_the_thirteenth_rules_there_is_no_room_and_no_borrowing() {
    let mut state = at(crate::rules::TWELFTH);
    assert_eq!(runs(&mut state, 4).borrows, None);
    refused(borrow(&mut state, "lender", 1));
}
