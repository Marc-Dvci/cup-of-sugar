//! A memory that lies on three hosts: its home and two others, each of which knows of
//! home alone.

use super::{
    Across, Again, AtomicBool, Duration, HOW, Instant, Memory, Numbers, Ordering, Straddling,
    TcpStream, WORDS, borrowed, every, links, long, states, turn,
};

const LENDERS: u32 = 2;

/// Home is the first pair's; the others are away's of each.
struct Several([Straddling; LENDERS as usize]);

// SAFETY: threads that share it use the memories' descriptors, and the mappings through Words alone.
unsafe impl Sync for Several {}

impl Several {
    fn apart(pages: u64) -> Self {
        Self(std::array::from_fn(|_| Straddling::apart(pages)))
    }

    fn home(&self) -> &Memory {
        &self.0[0].home.1.memory
    }

    fn away(&self, lender: u32) -> &Memory {
        &self.0[lender as usize].away.1.memory
    }

    /// The memory's words as each host has them: home's, then each lender's.
    fn words(&self) -> [super::Words; 1 + LENDERS as usize] {
        std::array::from_fn(|host| match host {
            0 => self.0[0].side(true),
            lender => self.0[lender - 1].side(false),
        })
    }

    fn join(&self, lender: u32, how: &Across, count: usize) -> (Vec<TcpStream>, Vec<TcpStream>) {
        let (near, far) = links(count);
        let home = Across {
            logged: false,
            lender,
            ..*how
        };
        self.home().across(&home, &near).expect("home joins");
        let away = Across {
            home: false,
            ..*how
        };
        self.away(lender).across(&away, &far).expect("away joins");
        (near, far)
    }

    fn gather(&self, lender: u32) {
        assert_eq!(self.home().gather(lender).expect("home gathers"), 0);
        self.away(lender).gather(0).expect("away lets go");
    }

    fn end(self) {
        self.0.into_iter().for_each(Straddling::end);
    }
}

fn adds_are_kept(how: &Across) {
    let all = Several::apart(8);
    for lender in 0..LENDERS {
        all.join(lender, how, if how.settles { 5 } else { 2 });
    }
    let done = AtomicBool::new(false);
    let added: u64 = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..6usize)
            .map(|thread| {
                let (words, done) = (all.words()[thread % 3], &done);
                scope.spawn(move || {
                    let mut numbers = Numbers(thread as u64 + 1);
                    let mut added = 0;
                    while !done.load(Ordering::Relaxed) {
                        words
                            .at(numbers.below(8), numbers.below(4))
                            .fetch_add(1, Ordering::SeqCst);
                        added += 1;
                    }
                    added
                })
            })
            .collect();
        let settling: Vec<_> = (0..LENDERS)
            .filter(|_| how.settles)
            .map(|lender| {
                let away = all.away(lender);
                scope.spawn(
                    move || {
                        while away.wanted().is_ok() && away.settle(&[0]).is_ok() {}
                    },
                )
            })
            .collect();
        std::thread::sleep(long());
        done.store(true, Ordering::Relaxed);
        let added = threads
            .into_iter()
            .map(|thread| thread.join().expect("a thread adds"))
            .sum();
        for lender in 0..LENDERS {
            if how.settles {
                let last = all.away(lender).settle(&[0]).expect("away settles");
                let mut state = Vec::new();
                while all
                    .home()
                    .told(lender, &mut state)
                    .expect("home is told")
                    .expect("away is there")
                    < last
                {}
            }
            all.gather(lender);
        }
        for settling in settling {
            settling.join().expect("it ends with the straddling");
        }
        added
    });
    let held: u64 = (0..8)
        .flat_map(|page| (0..4).map(move |word| (page, word)))
        .map(|(page, word)| all.words()[0].at(page, word).load(Ordering::SeqCst))
        .sum();
    assert_eq!(held, added);
    println!("virtax-try: {added} additions on three hosts, none lost");
    all.end();
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn no_addition_is_lost_between_three_hosts() {
    adds_are_kept(&HOW);
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn no_addition_is_lost_between_three_hosts_where_the_memory_settles() {
    adds_are_kept(&Across {
        settles: true,
        ..HOW
    });
}

/// What one lender wrote another reads, by way of home, and home may have any of them while
/// the others stay.
#[test]
#[ignore = "needs root and the host module loaded"]
fn what_one_lender_writes_another_reads_and_each_may_go() {
    const PAGES: u64 = 256;
    let all = Several::apart(PAGES);
    let [home, one, other] = all.words();
    for page in 0..PAGES {
        home.at(page, 0).store(page + 1, Ordering::SeqCst);
    }
    for lender in 0..LENDERS {
        all.join(lender, &HOW, 2);
    }
    for page in 0..PAGES {
        assert_eq!(one.at(page, 0).swap(page + 2, Ordering::SeqCst), page + 1);
        assert_eq!(other.at(page, 0).load(Ordering::SeqCst), page + 2);
        other.at(page, 1).store(page, Ordering::SeqCst);
        assert_eq!(one.at(page, 1).load(Ordering::SeqCst), page);
        assert_eq!(home.at(page, 1).load(Ordering::SeqCst), page);
    }
    // The last writes are with one lender, and stay there as the other goes.
    for page in 0..PAGES {
        other.at(page, 2).store(page + 3, Ordering::SeqCst);
    }
    all.gather(0);
    for page in 0..PAGES {
        assert_eq!(home.at(page, 2).load(Ordering::SeqCst), page + 3);
        other.at(page, 2).store(page + 4, Ordering::SeqCst);
    }
    // And it comes back beside the one that stayed.
    all.join(0, &HOW, 2);
    for page in 0..PAGES {
        assert_eq!(one.at(page, 2).load(Ordering::SeqCst), page + 4);
    }
    for lender in 0..LENDERS {
        all.gather(lender);
    }
    for page in 0..PAGES {
        assert_eq!(home.at(page, 2).load(Ordering::SeqCst), page + 4);
    }
    all.end();
}

/// As `no_mark_a_walker_made_is_lost`, by walkers on all three.
#[test]
#[ignore = "needs root and the host module loaded"]
fn no_mark_a_walker_made_on_three_hosts_is_lost() {
    const TABLES: u64 = 16;
    const ACCESSED: u64 = 1 << 5;
    const DIRTY: u64 = 1 << 6;
    let all = Several::apart(TABLES);
    let entry = |table: u64, at: u64, round: u64| (table * WORDS + at + round) << 12 | 1;
    for (table, at) in every(TABLES) {
        all.words()[0]
            .at(table, at)
            .store(entry(table, at, 0), Ordering::SeqCst);
    }
    for lender in 0..LENDERS {
        all.join(lender, &HOW, 2);
    }
    let walked = [
        Again::walked(&all.0[0].home.1),
        Again::walked(&all.0[0].away.1),
        Again::walked(&all.0[1].away.1),
    ];
    let until = Instant::now() + long();
    let (mut round, mut marks) = (0, 0u64);
    while Instant::now() < until {
        let made: Vec<Vec<(u64, u64, u64)>> = std::thread::scope(|scope| {
            let walkers: Vec<_> = walked
                .iter()
                .zip(all.words())
                .zip(1u64..)
                .map(|((walked, reading), host)| {
                    let words = walked.words;
                    scope.spawn(move || {
                        let mut numbers = Numbers(round * 31 + host);
                        (0..1000)
                            .map(|_| {
                                let (table, at) = (numbers.below(TABLES), numbers.below(WORDS));
                                let mark = [ACCESSED, ACCESSED | DIRTY][numbers.below(2) as usize];
                                words.at(table, at).fetch_or(mark, Ordering::SeqCst);
                                let read = reading.at(table, at).load(Ordering::SeqCst);
                                assert_eq!(read & !(ACCESSED | DIRTY), entry(table, at, round));
                                (table, at, mark)
                            })
                            .collect()
                    })
                })
                .collect();
            walkers
                .into_iter()
                .map(|walker| walker.join().expect("a walker walks"))
                .collect()
        });
        let mut expected = std::collections::HashMap::new();
        for (table, at, mark) in made.into_iter().flatten() {
            *expected.entry((table, at)).or_insert(0) |= mark;
        }
        let program = all.words()[round as usize % 3];
        for (table, at) in every(TABLES) {
            let found = program
                .at(table, at)
                .swap(entry(table, at, round + 1), Ordering::SeqCst);
            let mark = expected.get(&(table, at)).copied().unwrap_or(0);
            assert_eq!(
                found,
                entry(table, at, round) | mark,
                "round {round}, table {table}, entry {at}"
            );
            marks += u64::from(mark.count_ones());
        }
        round += 1;
    }
    println!("virtax-try: {marks} marks of walkers on three hosts in {round} rounds, none lost");
    drop(walked);
    for lender in 0..LENDERS {
        all.gather(lender);
    }
    all.end();
}

/// One lender, lost at a random moment again and again until `until`, its processors at work on
/// the pages all have in common: as `nothing_is_lost`, which says more. Gives the turns they
/// took, and how often it was lost.
fn is_lost_again_and_again(all: &Several, lender: u32, pages: u64, until: Instant) -> (u64, u64) {
    let how = Across {
        settles: true,
        logged: true,
        ..HOW
    };
    let mut chance = Numbers(u64::from(std::process::id()) * 7 + u64::from(lender) + 1);
    let mut away: Vec<[u64; 2]> = (0..2)
        .map(|id| [0, 1000 * (u64::from(lender) + 1) + id])
        .collect();
    let mut losses = 0;
    while Instant::now() < until {
        let (near, far) = all.join(lender, &how, 5);
        // SAFETY: the child runs only what is written here, and ends in _exit or by a signal.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "a process for the other host");
        if child == 0 {
            let seen = Again::at(&all.0[lender as usize].away.1, 0);
            borrowed(all.away(lender), seen.words, pages, away.clone(), true);
            unreachable!("it ends with its host");
        }
        let last = std::thread::scope(|scope| {
            let telling = scope.spawn(|| {
                let (mut state, mut last, mut rounds) = (Vec::new(), None, 0);
                while let Some(round) = all.home().told(lender, &mut state).expect("home is told") {
                    rounds += 1;
                    assert_eq!(round, rounds, "every settlement, in order");
                    last = Some(states(&state));
                }
                last
            });
            std::thread::sleep(Duration::from_micros(chance.below(40_000)));
            for link in if chance.below(2) == 0 { &near } else { &far } {
                let _ = link.shutdown(std::net::Shutdown::Both);
            }
            telling.join().expect("home is told until the end")
        });
        assert_eq!(all.home().gather(lender).expect("home goes on"), 0);
        // SAFETY: the child made above, which nobody waited for.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        all.away(lender).gather(0).expect("away lets go");
        if let Some(last) = last {
            away = last;
        }
        for state in &mut away {
            for _ in 0..100 {
                turn(all.words()[0], pages, state);
            }
        }
        losses += 1;
    }
    (away.iter().map(|state| state[0]).sum(), losses)
}

/// Each of two lenders is lost at random moments of its own, while processors of both and of
/// home work on the same pages. Home goes on with what each last settled, the other lender with
/// what it has: no turn is lost and none is taken twice.
#[test]
#[ignore = "needs root and the host module loaded"]
fn two_lenders_lost_at_any_moment_lose_nothing_that_was_seen() {
    const PAGES: u64 = 48;
    let all = Several::apart(PAGES);
    let until = Instant::now() + long();
    let done = AtomicBool::new(false);
    let (home, lost) = std::thread::scope(|scope| {
        let working: Vec<_> = (0..2u64)
            .map(|id| {
                let (words, done) = (all.words()[0], &done);
                scope.spawn(move || {
                    let mut state = [0, 77 + id];
                    while !done.load(Ordering::Relaxed) {
                        turn(words, PAGES, &mut state);
                    }
                    state[0]
                })
            })
            .collect();
        let losing: Vec<_> = (0..LENDERS)
            .map(|lender| {
                let all = &all;
                scope.spawn(move || is_lost_again_and_again(all, lender, PAGES, until))
            })
            .collect();
        let lost: Vec<(u64, u64)> = losing
            .into_iter()
            .map(|losing| losing.join().expect("a lender is lost"))
            .collect();
        done.store(true, Ordering::Relaxed);
        let home: u64 = working
            .into_iter()
            .map(|home| home.join().expect("home works on"))
            .sum();
        (home, lost)
    });
    let versions: u64 = (0..PAGES)
        .map(|page| all.words()[0].at(page, 1).load(Ordering::SeqCst))
        .sum();
    let borrowed: u64 = lost.iter().map(|(turns, _)| turns).sum();
    assert_eq!(
        versions,
        home + borrowed,
        "no turn is lost, and none is taken twice"
    );
    println!(
        "virtax-try: two lenders lost {} and {} times at random moments: {home} turns at home and {borrowed} by borrowed processors, all there",
        lost[0].1, lost[1].1
    );
    all.end();
}
