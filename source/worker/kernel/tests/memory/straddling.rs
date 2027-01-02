//! A memory that lies on two hosts, both of them here: two memories of this
//! host's module, joined by connections to itself. What threads write on one
//! side and read on the other is held to what one memory would show them.

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{Across, Memory, PAGE, Pages, Region, WALKED_AT};
use virtax_machine::Bytes;

use crate::common::{Opened, own, removed};
use crate::mapping::Mapping;

mod lenders;

const WORDS: u64 = PAGE / 8;

const HOW: Across = Across {
    home: true,
    hold: Duration::from_micros(30),
    spin: Duration::from_micros(20),
    ahead: 32,
    settles: false,
    logged: false,
    lender: 0,
};

/// One memory as its two hosts see it.
struct Straddling {
    control: Opened,
    home: (Region, Mapping),
    away: (Region, Mapping),
}

/// Two ends of `count` connections of this host to itself.
fn links(count: usize) -> (Vec<TcpStream>, Vec<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("its address");
    (0..count)
        .map(|_| {
            let near = TcpStream::connect(address).expect("a connection");
            let (far, _) = listener.accept().expect("its other end");
            (near, far)
        })
        .unzip()
}

/// Cuts the connections: the module ends the others itself as soon as one is.
fn cut(links: &[TcpStream]) {
    for (at, link) in links.iter().enumerate() {
        let is_cut = link.shutdown(std::net::Shutdown::Both);
        assert!(at != 0 || is_cut.is_ok(), "the first is cut here");
    }
}

impl Straddling {
    /// Two memories of `pages`, not joined yet.
    fn apart(pages: u64) -> Self {
        static MADE: AtomicU64 = AtomicU64::new(0);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let control = crate::common::open().expect("the module");
        let memory = |side: &str| {
            let region = control
                .create(Bytes(pages * PAGE), &[], &own())
                .expect("the module answers")
                .expect("a region is made");
            let name = crate::common::memory(&format!("{side}-{made}-{}", std::process::id()));
            control
                .map(&region.name, &name, Bytes(0))
                .expect("the module answers")
                .expect("it is mapped");
            let taken = Memory::take(&name)
                .expect("the module answers")
                .expect("the memory is there");
            (region, Mapping::of(taken))
        };
        let (home, away) = (memory("home"), memory("away"));
        Self {
            control,
            home,
            away,
        }
    }

    fn of(pages: u64) -> Self {
        let both = Self::apart(pages);
        both.join(&HOW);
        both
    }

    /// Joins the two, and gives home's and away's ends of what joins them.
    /// As many connections as give a memory that settles some of their own for that.
    fn join(&self, how: &Across) -> (Vec<TcpStream>, Vec<TcpStream>) {
        self.join_by(how, if how.settles { 5 } else { 2 })
    }

    fn join_by(&self, how: &Across, count: usize) -> (Vec<TcpStream>, Vec<TcpStream>) {
        let (near, far) = links(count);
        // It is away's processors that are logged.
        let home = Across {
            logged: false,
            ..*how
        };
        self.home.1.memory.across(&home, &near).expect("home joins");
        let away = Across {
            home: false,
            ..*how
        };
        self.away.1.memory.across(&away, &far).expect("away joins");
        (near, far)
    }

    /// Everything home again.
    fn gather(&self) {
        assert_eq!(self.home.1.memory.gather(0).expect("home gathers"), 0);
        self.away.1.memory.gather(0).expect("away lets go");
    }

    fn side(&self, home: bool) -> Words {
        Words(if home { &self.home } else { &self.away }.1.address().0)
    }

    fn end(self) {
        removed(&self.control, vec![self.home, self.away]);
    }
}

/// A side's mapping, by its words.
#[derive(Clone, Copy)]
struct Words(*mut u8);

// SAFETY: only atomics are reached through it, in a mapping that outlives the threads.
unsafe impl Send for Words {}
// SAFETY: as above.
unsafe impl Sync for Words {}

impl Words {
    fn at(&self, page: u64, word: u64) -> &AtomicU64 {
        let offset = usize::try_from(page * PAGE + word * 8).expect("it fits");
        // SAFETY: the callers name words inside the mapping, which are aligned.
        unsafe { AtomicU64::from_ptr(self.0.add(offset).cast()) }
    }
}

/// A repeatable sequence of numbers, one for each thread.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most
    }
}

fn long() -> Duration {
    let seconds = std::env::var("VIRTAX_TRY_STRADDLE_SECONDS")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(5);
    Duration::from_secs(seconds)
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn what_one_host_writes_the_other_reads() {
    let both = Straddling::of(64);
    let (home, away) = (both.side(true), both.side(false));
    for page in 0..64 {
        assert_eq!(away.at(page, 3).load(Ordering::SeqCst), 0);
        home.at(page, 3).store(page + 1, Ordering::SeqCst);
        assert_eq!(away.at(page, 3).load(Ordering::SeqCst), page + 1);
        away.at(page, 4).store(page + 2, Ordering::SeqCst);
        assert_eq!(home.at(page, 4).load(Ordering::SeqCst), page + 2);
        assert_eq!(home.at(page, 3).load(Ordering::SeqCst), page + 1);
    }
    both.gather();
    both.end();
}

/// What home had before the memory straddled is what away reads.
#[test]
#[ignore = "needs root and the host module loaded"]
fn what_was_there_before_is_there_on_both_and_after() {
    let both = Straddling::apart(4096);
    let home = both.side(true);
    for page in (0..4096).step_by(3) {
        home.at(page, 7).store(page ^ 0xabcd, Ordering::SeqCst);
    }
    both.join(&HOW);
    let away = both.side(false);
    for page in 0..4096 {
        let expected = if page % 3 == 0 { page ^ 0xabcd } else { 0 };
        assert_eq!(away.at(page, 7).load(Ordering::SeqCst), expected);
        if page % 5 == 0 {
            away.at(page, 8).store(page, Ordering::SeqCst);
        }
    }
    both.gather();
    for page in 0..4096 {
        let expected = if page % 3 == 0 { page ^ 0xabcd } else { 0 };
        assert_eq!(home.at(page, 7).load(Ordering::SeqCst), expected);
        let after = if page % 5 == 0 { page } else { 0 };
        assert_eq!(home.at(page, 8).load(Ordering::SeqCst), after);
    }
    both.end();
}

/// Threads on both hosts add to the same few words until `long()` is over, while
/// `beside` runs: not one addition is lost.
fn adds_are_kept(how: &Across, beside: impl Fn(&Memory) + Sync) {
    let both = Straddling::apart(8);
    both.join(how);
    let done = AtomicBool::new(false);
    let added: u64 = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..6u64)
            .map(|thread| {
                let (words, done) = (both.side(thread % 2 == 0), &done);
                scope.spawn(move || {
                    let mut numbers = Numbers(thread + 1);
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
        let (away, beside) = (&both.away.1.memory, &beside);
        let running = scope.spawn(move || beside(away));
        std::thread::sleep(long());
        done.store(true, Ordering::Relaxed);
        let added = threads
            .into_iter()
            .map(|thread| thread.join().expect("a thread adds"))
            .sum();
        // The last of what away changed, where it goes home so: once home is told.
        if how.settles {
            let last = away.settle(&[0]).expect("away settles");
            let (home, mut state) = (&both.home.1.memory, Vec::new());
            while home
                .told(0, &mut state)
                .expect("home is told")
                .expect("away is there")
                < last
            {}
        }
        both.gather();
        running.join().expect("it ends with the straddling");
        added
    });
    let home = both.side(true);
    let held: u64 = (0..8)
        .flat_map(|page| (0..4).map(move |word| (page, word)))
        .map(|(page, word)| home.at(page, word).load(Ordering::SeqCst))
        .sum();
    assert_eq!(held, added);
    println!("virtax-try: {added} additions on two hosts, none lost");
    both.end();
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn no_addition_is_lost_between_two_hosts() {
    adds_are_kept(&HOW, |_| {});
}

/// The same where the memory settles, and nobody holds the threads still for it: a
/// host's kernel may write a page while its processors rest.
#[test]
#[ignore = "needs root and the host module loaded"]
fn no_addition_is_lost_where_the_memory_settles() {
    let how = Across {
        settles: true,
        ..HOW
    };
    adds_are_kept(&how, |away| {
        while away.wanted().is_ok() && away.settle(&[0]).is_ok() {}
    });
}

/// Each page has a lock and a body that whoever holds the lock finds all of one
/// value and leaves all of the next: a page that was ever two versions at once,
/// or went back to an older one, is found by the next to hold it.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_is_never_of_two_versions() {
    const PAGES: u64 = 96;
    let both = Straddling::of(PAGES);
    let done = AtomicBool::new(false);
    let turns: u64 = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..6u64)
            .map(|thread| {
                let (words, done) = (both.side(thread % 2 == 0), &done);
                scope.spawn(move || {
                    let mut numbers = Numbers(thread * 77 + 5);
                    let mut turns = 0;
                    while !done.load(Ordering::Relaxed) {
                        let page = numbers.below(PAGES);
                        if words.at(page, 0).swap(1, Ordering::Acquire) != 0 {
                            std::hint::spin_loop();
                            continue;
                        }
                        let version = words.at(page, 1).load(Ordering::Relaxed);
                        for word in 2..WORDS {
                            let found = words.at(page, word).load(Ordering::Relaxed);
                            assert_eq!(found, version, "page {page}, word {word}");
                            words.at(page, word).store(version + 1, Ordering::Relaxed);
                        }
                        words.at(page, 1).store(version + 1, Ordering::Relaxed);
                        words.at(page, 0).store(0, Ordering::Release);
                        turns += 1;
                    }
                    turns
                })
            })
            .collect();
        std::thread::sleep(long());
        done.store(true, Ordering::Relaxed);
        threads
            .into_iter()
            .map(|thread| thread.join().expect("a thread takes its turns"))
            .sum()
    });
    both.gather();
    let home = both.side(true);
    let versions: u64 = (0..PAGES)
        .map(|page| home.at(page, 1).load(Ordering::SeqCst))
        .sum();
    assert_eq!(versions, turns);
    println!("virtax-try: {turns} turns at whole pages on two hosts, each found one version");
    both.end();
}

/// A processor sees another's writes in the order they were made, though they
/// lie on two pages (a message, then the flag that says it is there).
#[test]
#[ignore = "needs root and the host module loaded"]
fn writes_are_seen_in_the_order_they_were_made() {
    let both = Straddling::of(256);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for writer_home in [true, false] {
            // The two directions use pages of their own.
            let base = if writer_home { 0 } else { 128 };
            let (writer, reader, done) = (both.side(writer_home), both.side(!writer_home), &done);
            scope.spawn(move || {
                let mut value = 0;
                while !done.load(Ordering::Relaxed) {
                    value += 1;
                    writer.at(base + 3, 0).store(value, Ordering::Release);
                    writer.at(base + 77, 5).store(value, Ordering::Release);
                }
            });
            scope.spawn(move || {
                let mut looks = 0u64;
                let mut last = 0;
                while !done.load(Ordering::Relaxed) {
                    let flag = reader.at(base + 77, 5).load(Ordering::Acquire);
                    let message = reader.at(base + 3, 0).load(Ordering::Acquire);
                    assert!(
                        message >= flag,
                        "the flag {flag} came before the message {message}"
                    );
                    assert!(flag >= last, "the flag went back from {last} to {flag}");
                    last = flag;
                    looks += 1;
                }
                println!("virtax-try: {looks} looks, the last at {last}");
            });
        }
        std::thread::sleep(long());
        done.store(true, Ordering::Relaxed);
    });
    both.gather();
    both.end();
}

/// Several processors on one host begin at once to write what both hosts have read:
/// pages go along with others, and are asked for at the same moment. Whatever goes,
/// the other host reads no page as it was before. Each 64 pages are used once: those
/// that come back soon go along with none.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_that_goes_along_with_another_is_nowhere_read_as_it_was_before() {
    const BLOCKS: u64 = 1024;
    const WRITERS: u64 = 4;
    let both = Straddling::apart(BLOCKS * 64);
    let (home, away) = (both.side(true), both.side(false));
    for page in 0..BLOCKS * 64 {
        home.at(page, 2).store(1, Ordering::SeqCst);
    }
    both.join(&HOW);
    let turns = std::sync::Barrier::new(usize::try_from(WRITERS).expect("it fits") + 1);
    let old = std::thread::scope(|scope| {
        for writer in 0..WRITERS {
            let turns = &turns;
            scope.spawn(move || {
                for block in 0..BLOCKS {
                    turns.wait();
                    for page in (writer..64).step_by(4) {
                        away.at(block * 64 + page, 2).store(2, Ordering::SeqCst);
                    }
                    turns.wait();
                }
            });
        }
        let read = |side: Words, block: u64, right: u64| {
            (block * 64..(block + 1) * 64)
                .filter(|page| side.at(*page, 2).load(Ordering::SeqCst) != right)
                .count()
        };
        let mut old = 0;
        for block in 0..BLOCKS {
            assert_eq!(read(away, block, 1) + read(home, block, 1), 0);
            turns.wait();
            turns.wait();
            old += read(home, block, 2);
        }
        old
    });
    assert_eq!(old, 0, "pages home read as they were before");
    let beside = both.home.1.memory.crossings(0).expect("counts");
    println!("virtax-try: {BLOCKS} times 64 pages read by both, then written by one: {beside:?}");
    both.gather();
    both.end();
}

/// Two processors each say they want something, then look whether the other
/// does: that neither sees the other never happens on one host, whose locks
/// depend on it, nor on two.
#[test]
#[ignore = "needs root and the host module loaded"]
fn two_that_each_write_then_look_never_miss_each_other() {
    const ROUNDS: u64 = 3000;
    let both = Straddling::of(256);
    let (home, away) = (both.side(true), both.side(false));
    let barrier = std::sync::Barrier::new(2);
    let missed = std::thread::scope(|scope| {
        let look = |words: Words, mine: u64, theirs: u64| {
            let barrier = &barrier;
            scope.spawn(move || {
                (1..=ROUNDS)
                    .map(|round| {
                        barrier.wait();
                        words.at(mine, 0).swap(round, Ordering::SeqCst);
                        words.at(theirs, 0).load(Ordering::SeqCst) == round
                    })
                    .collect::<Vec<_>>()
            })
        };
        let (one, other) = (look(home, 10, 200), look(away, 200, 10));
        let (one, other) = (
            one.join().expect("home looks"),
            other.join().expect("away looks"),
        );
        one.iter().zip(&other).filter(|(a, b)| !**a && !**b).count()
    });
    assert_eq!(missed, 0);
    both.gather();
    both.end();
}

/// A machine that borrows and gives back again and again, writing all the while
/// at home, keeps every write.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_memory_straddles_and_gathers_again_and_again() {
    const PAGES: u64 = 2048;
    let both = Straddling::apart(PAGES);
    let done = AtomicBool::new(false);
    let until = Instant::now() + long();
    let mut rounds = 0u64;
    std::thread::scope(|scope| {
        let (home, stop) = (both.side(true), &done);
        let writing = scope.spawn(move || {
            let mut numbers = Numbers(9);
            let mut wrote = vec![0u64; usize::try_from(PAGES).expect("it fits")];
            while !stop.load(Ordering::Relaxed) {
                let page = numbers.below(PAGES);
                home.at(page, 1).fetch_add(1, Ordering::SeqCst);
                wrote[usize::try_from(page).expect("it fits")] += 1;
            }
            wrote
        });
        while Instant::now() < until {
            both.join(&HOW);
            let away = both.side(false);
            std::thread::scope(|inner| {
                for thread in 0..2 {
                    inner.spawn(move || {
                        for page in (thread..PAGES).step_by(2) {
                            away.at(page, 2).fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            both.gather();
            rounds += 1;
        }
        done.store(true, Ordering::Relaxed);
        let wrote = writing.join().expect("home writes");
        let home = both.side(true);
        for (page, wrote) in (0..).zip(wrote) {
            assert_eq!(
                home.at(page, 1).load(Ordering::SeqCst),
                wrote,
                "page {page}"
            );
            assert_eq!(
                home.at(page, 2).load(Ordering::SeqCst),
                rounds,
                "page {page}"
            );
        }
    });
    println!("virtax-try: {rounds} rounds of straddling and gathering, every write kept");
    both.end();
}

/// A mapping of a side's memory beside its own: as the machine's page-table walkers
/// reach it, or another process.
struct Again {
    words: Words,
    size: usize,
}

impl Again {
    fn walked(side: &Mapping) -> Self {
        Self::at(side, WALKED_AT)
    }

    fn at(side: &Mapping, offset: u64) -> Self {
        // SAFETY: a second shared mapping of the memory's descriptor, unmapped when dropped.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                side.size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(side.memory.file()),
                offset.cast_signed(),
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        Self {
            words: Words(address.cast()),
            size: side.size,
        }
    }
}

impl Drop for Again {
    fn drop(&mut self) {
        // SAFETY: the mapping made in of.
        unsafe { libc::munmap(self.words.0.cast(), self.size) };
    }
}

/// Walkers on both hosts mark the entries of the same tables at once, each in
/// its own copy, while programs on both read them; then a program on one host
/// changes every entry. It finds every mark any walker made, and the entries
/// otherwise as they were written.
#[test]
#[ignore = "needs root and the host module loaded"]
fn no_mark_a_walker_made_is_lost() {
    const TABLES: u64 = 24;
    const ACCESSED: u64 = 1 << 5;
    const DIRTY: u64 = 1 << 6;
    let both = Straddling::apart(TABLES);
    let entry = |table: u64, at: u64, round: u64| (table * WORDS + at + round) << 12 | 1;
    for (table, at) in every(TABLES) {
        both.side(true)
            .at(table, at)
            .store(entry(table, at, 0), Ordering::SeqCst);
    }
    both.join(&HOW);
    let walked = [Again::walked(&both.home.1), Again::walked(&both.away.1)];
    let before = both.away.1.memory.crossings(0).expect("counts");
    let until = Instant::now() + long();
    let mut round = 0;
    let mut marks = 0u64;
    while Instant::now() < until {
        let made: Vec<Vec<(u64, u64, u64)>> = std::thread::scope(|scope| {
            let walkers: Vec<_> = walked
                .iter()
                .zip(1u64..)
                .map(|(walked, host)| {
                    let (words, reading) = (walked.words, both.side(host == 1));
                    scope.spawn(move || {
                        let mut numbers = Numbers(round * 31 + host);
                        (0..1500)
                            .map(|_| {
                                let (table, at) = (numbers.below(TABLES), numbers.below(WORDS));
                                let mark = [ACCESSED, ACCESSED | DIRTY][numbers.below(2) as usize];
                                words.at(table, at).fetch_or(mark, Ordering::SeqCst);
                                let read = reading.at(table, at).load(Ordering::SeqCst);
                                let marks = ACCESSED | DIRTY;
                                assert_eq!(read & !marks, entry(table, at, round));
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
        let program = both.side(round % 2 == 0);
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
    let after = both.away.1.memory.crossings(0).expect("counts");
    println!(
        "virtax-try: {marks} marks of walkers on two hosts in {round} rounds, none lost; {} pages came to one of them",
        after.came_pages - before.came_pages
    );
    drop(walked);
    both.gather();
    both.end();
}

/// A table a walker went by before the memory straddled is no longer its own: once
/// the other host has changed it, the walker goes by it as it is now.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_walker_goes_by_no_table_as_it_was_before() {
    let both = Straddling::apart(64);
    let home = both.side(true);
    let walked = Again::walked(&both.home.1);
    for table in 0..64 {
        home.at(table, 0).store(7, Ordering::SeqCst);
        walked.words.at(table, 1).fetch_or(1 << 5, Ordering::SeqCst);
    }
    both.join(&HOW);
    let away = both.side(false);
    for table in 0..64 {
        assert_eq!(away.at(table, 1).load(Ordering::SeqCst), 1 << 5);
        assert_eq!(away.at(table, 0).swap(8, Ordering::SeqCst), 7);
        assert_eq!(walked.words.at(table, 0).load(Ordering::SeqCst), 8);
    }
    drop(walked);
    both.gather();
    both.end();
}

fn every(tables: u64) -> impl Iterator<Item = (u64, u64)> {
    (0..tables).flat_map(|table| (0..WORDS).map(move |at| (table, at)))
}

/// How long one page takes to come from the other host, here from the same one:
/// what the module and the kernel's network take, with no wire.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_comes_in_microseconds() {
    const PAGES: u64 = 4096;
    let both = Straddling::apart(PAGES);
    let (home, away) = (both.side(true), both.side(false));
    for page in 0..PAGES {
        home.at(page, 0).store(page + 1, Ordering::Relaxed);
    }
    both.join(&Across { ahead: 0, ..HOW });
    let mut took = Vec::new();
    for page in 0..PAGES {
        let began = Instant::now();
        assert_eq!(away.at(page, 0).load(Ordering::Relaxed), page + 1);
        took.push(began.elapsed());
    }
    took.sort();
    let at = |share: usize| took[took.len() * share / 100];
    println!(
        "virtax-try: a page read on the other host comes in {:?} at the median, {:?} at p90, {:?} at p99",
        at(50),
        at(90),
        at(99)
    );
    let crossed = both.away.1.memory.crossings(0).expect("counts");
    assert_eq!(crossed.for_read, PAGES);
    assert_eq!(crossed.came_pages, PAGES);
    both.gather();
    both.end();
}

/// Some of its pages are on the other host alone: a straddling memory is not
/// frozen, read or told, and is again once it is gathered.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_straddling_memory_is_not_frozen_nor_read() {
    let both = Straddling::of(8);
    both.side(false).at(3, 0).store(9, Ordering::SeqCst);
    let region = &both.home.0;
    let mut buffer = vec![0; 8 * PAGE as usize];
    let busy = |error: std::io::Error| assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
    busy(
        both.control
            .freeze(&region.name, &own())
            .expect_err("it is not frozen"),
    );
    busy(
        both.control
            .written(&region.name, region.size)
            .expect_err("it is not told"),
    );
    busy(
        both.control
            .read(
                &region.name,
                Pages {
                    from: Bytes(0),
                    size: Bytes(8 * PAGE),
                },
                &mut buffer,
            )
            .expect_err("it is not read"),
    );
    both.gather();
    let written = both
        .control
        .written(&region.name, region.size)
        .expect("the module answers")
        .expect("the region is there");
    let page = 3 * PAGE;
    assert!(
        written
            .iter()
            .any(|run| run.from.0 <= page && page < run.from.0 + run.size.0),
        "what the other host wrote is told as written: {written:?}"
    );
    both.end();
}

/// The other host goes without a word: what was here stays, and an access to
/// what was there does not wait for ever.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_host_that_goes_leaves_the_other_with_what_it_has() {
    let both = Straddling::apart(128);
    let (near, far) = links(2);
    both.home.1.memory.across(&HOW, &near).expect("home joins");
    let how = Across { home: false, ..HOW };
    both.away.1.memory.across(&how, &far).expect("away joins");
    let (home, away) = (both.side(true), both.side(false));
    home.at(70, 0).store(5, Ordering::SeqCst);
    away.at(1, 0).store(6, Ordering::SeqCst);
    for link in &far {
        link.shutdown(std::net::Shutdown::Both).expect("it is cut");
    }
    let until = Instant::now() + Duration::from_secs(5);
    while !both.home.1.memory.crossings(0).expect("counts").broken {
        assert!(Instant::now() < until, "home hears of it");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(home.at(70, 0).load(Ordering::SeqCst), 5);
    let missing = both
        .home
        .1
        .memory
        .gather(0)
        .expect("home gathers what it can");
    assert!(missing >= 1, "page 1 went with the other host");
    both.away.1.memory.gather(0).expect("away lets go");
    both.end();
}

/// A processor's work in the tests of a lost host, `state` going from one whole
/// step of it to the next: turns at whole pages, each found of one version and left
/// of the next, and counted in the state.
/// Returns the page, which it has written to.
fn turn(words: Words, pages: u64, state: &mut [u64; 2]) -> u64 {
    let mut numbers = Numbers(state[1]);
    let page = numbers.below(pages);
    state[1] = numbers.0;
    if words.at(page, 0).swap(1, Ordering::Acquire) != 0 {
        std::hint::spin_loop();
        return page;
    }
    let version = words.at(page, 1).load(Ordering::Relaxed);
    for word in (2..WORDS).step_by(7) {
        let found = words.at(page, word).load(Ordering::Relaxed);
        assert_eq!(found, version, "page {page}, word {word}");
        words.at(page, word).store(version + 1, Ordering::Relaxed);
    }
    words.at(page, 1).store(version + 1, Ordering::Relaxed);
    words.at(page, 0).store(0, Ordering::Release);
    state[0] += 1;
    page
}

/// The machine's processors on the other host: they work until a settlement is
/// wanted, are held still for it, and work on, until the host is lost. Where it is
/// `logged` what they write, each keeps a log of it, as KVM does of a processor.
fn borrowed(memory: &Memory, words: Words, pages: u64, states: Vec<[u64; 2]>, logged: bool) {
    let held = AtomicBool::new(false);
    let resting = AtomicU64::new(0);
    let count = states.len() as u64;
    let cells: Vec<_> = states
        .into_iter()
        .map(|state| std::sync::Mutex::new((state, Vec::new())))
        .collect();
    std::thread::scope(|scope| {
        for cell in &cells {
            let (held, resting) = (&held, &resting);
            scope.spawn(move || {
                loop {
                    let mut cell = cell.lock().expect("a processor's state");
                    let (state, log) = &mut *cell;
                    while !held.load(Ordering::SeqCst) {
                        let page = turn(words, pages, state);
                        if logged && !log.contains(&page) {
                            log.push(page);
                        }
                    }
                    drop(cell);
                    resting.fetch_add(1, Ordering::SeqCst);
                    while held.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                    resting.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
        while memory.wanted().is_ok() {
            held.store(true, Ordering::SeqCst);
            while resting.load(Ordering::SeqCst) != count {
                std::hint::spin_loop();
            }
            let (mut state, mut written) = (Vec::new(), Vec::new());
            for cell in &cells {
                let (counts, log) = &mut *cell.lock().expect("a processor's state");
                state.extend(counts.iter().flat_map(|count| count.to_le_bytes()));
                written.append(log);
            }
            let settled = if logged {
                memory.settle_logged(&state, &written)
            } else {
                memory.settle(&state)
            };
            if settled.is_err() {
                break;
            }
            held.store(false, Ordering::SeqCst);
            while resting.load(Ordering::SeqCst) != 0 {
                std::hint::spin_loop();
            }
        }
        // SAFETY: the host is lost, and this process that played it with it.
        unsafe { libc::_exit(0) };
    });
}

fn states(told: &[u8]) -> Vec<[u64; 2]> {
    told.chunks(16)
        .map(|state| {
            [0, 8].map(|at| u64::from_le_bytes(state[at..at + 8].try_into().expect("a word")))
        })
        .collect()
}

/// The other host is lost at a random moment, again and again, while processors on
/// both work on the same pages. Home goes on with its own and with the lost ones as
/// they last settled: every page is of one version, and is changed as often as the
/// processors say they changed it, no turn lost and none taken twice.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_host_lost_at_any_moment_loses_nothing_that_was_seen() {
    nothing_is_lost(false, 5);
}

/// The same where the pages stay open to the processors' writes and what they write
/// is logged, as for a machine.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_host_lost_at_any_moment_loses_nothing_that_was_logged() {
    nothing_is_lost(true, 5);
}

/// The same with a single connection for the pages and the settlements.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_host_lost_at_any_moment_loses_nothing_that_was_logged_by_one_connection() {
    nothing_is_lost(true, 2);
}

fn nothing_is_lost(logged: bool, connections: usize) {
    const PAGES: u64 = 48;
    let how = Across {
        settles: true,
        logged,
        ..HOW
    };
    let both = Straddling::apart(PAGES);
    let until = Instant::now() + long();
    let mut chance = Numbers(u64::from(std::process::id()) | 1);
    let mut away: Vec<[u64; 2]> = (0..2).map(|id| [0, 1000 + id]).collect();
    let done = AtomicBool::new(false);
    let (mut losses, mut settled, mut whole) = (0u64, 0u64, 0u64);
    let home: u64 = std::thread::scope(|scope| {
        let working: Vec<_> = (0..2u64)
            .map(|id| {
                let (words, done) = (both.side(true), &done);
                scope.spawn(move || {
                    let mut state = [0, 77 + id];
                    while !done.load(Ordering::Relaxed) {
                        turn(words, PAGES, &mut state);
                    }
                    state[0]
                })
            })
            .collect();
        while Instant::now() < until {
            let (near, far) = both.join_by(&how, connections);
            // SAFETY: the child runs only what is written here, and ends in _exit or by a signal.
            let child = unsafe { libc::fork() };
            assert!(child >= 0, "a process for the other host");
            if child == 0 {
                let seen = Again::at(&both.away.1, 0);
                borrowed(&both.away.1.memory, seen.words, PAGES, away.clone(), logged);
                unreachable!("it ends with its host");
            }
            let memory = &both.home.1.memory;
            let telling = scope.spawn(move || {
                let (mut state, mut last, mut rounds) = (Vec::new(), None, 0);
                while let Some(round) = memory.told(0, &mut state).expect("home is told") {
                    rounds += 1;
                    assert_eq!(round, rounds, "every settlement, in order");
                    last = Some(states(&state));
                }
                (last, rounds)
            });
            std::thread::sleep(Duration::from_micros(chance.below(30_000)));
            // Cut at either end: what away sent last may have come or not.
            for link in if chance.below(2) == 0 { &near } else { &far } {
                let _ = link.shutdown(std::net::Shutdown::Both);
            }
            let (last, rounds) = telling.join().expect("home is told until the end");
            whole += u64::from(rounds > 0);
            settled += rounds;
            assert_eq!(
                memory.gather(0).expect("home goes on"),
                0,
                "nothing is missing"
            );
            // SAFETY: the child made above, which nobody waited for.
            unsafe {
                libc::kill(child, libc::SIGKILL);
                libc::waitpid(child, std::ptr::null_mut(), 0);
            }
            both.away.1.memory.gather(0).expect("away lets go");
            // Home runs the lost processors itself, from where they last settled.
            if let Some(last) = last {
                away = last;
            }
            for state in &mut away {
                for _ in 0..200 {
                    turn(both.side(true), PAGES, state);
                }
            }
            losses += 1;
        }
        done.store(true, Ordering::Relaxed);
        working
            .into_iter()
            .map(|home| home.join().expect("home works on"))
            .sum()
    });
    let words = both.side(true);
    let versions: u64 = (0..PAGES)
        .map(|page| words.at(page, 1).load(Ordering::SeqCst))
        .sum();
    let borrowed: u64 = away.iter().map(|state| state[0]).sum();
    assert_eq!(
        versions,
        home + borrowed,
        "no turn is lost, and none is taken twice"
    );
    assert!(
        whole * 2 > losses,
        "most of the time the other host had settled"
    );
    println!(
        "virtax-try: the other host lost {losses} times at random moments after {settled} settlements: {home} turns at home and {borrowed} by borrowed processors, all there"
    );
    both.end();
}

/// Where the memory settles, giving everything back is the last settlement alone:
/// there is nothing to bring home but what changed since the one before.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_memory_that_settled_is_home_at_once() {
    const PAGES: u64 = 16384;
    let both = Straddling::apart(PAGES);
    both.join(&Across {
        settles: true,
        ..HOW
    });
    let (home, away) = (both.side(true), both.side(false));
    for page in 0..PAGES {
        away.at(page, 5).store(page + 9, Ordering::SeqCst);
    }
    let began = Instant::now();
    assert_eq!(
        both.away.1.memory.settle(&[1, 2, 3]).expect("away settles"),
        1
    );
    let held = began.elapsed();
    let mut state = Vec::new();
    assert_eq!(
        both.home
            .1
            .memory
            .told(0, &mut state)
            .expect("home is told"),
        Some(1)
    );
    assert_eq!(state, [1, 2, 3]);
    let whole = began.elapsed();
    let began = Instant::now();
    both.gather();
    let gathered = began.elapsed();
    for page in 0..PAGES {
        assert_eq!(home.at(page, 5).load(Ordering::SeqCst), page + 9);
    }
    println!(
        "virtax-try: 64 MiB settled: its processors held for {held:?}, home had it after {whole:?}; all given back in {gathered:?}"
    );
    both.end();
}

/// A page away has not changed since it settled goes home without its bytes, and one
/// it has only read never needs a settlement.
#[test]
#[ignore = "needs root and the host module loaded"]
fn only_what_changed_waits_for_a_settlement() {
    let both = Straddling::apart(256);
    let home = both.side(true);
    for page in 0..256 {
        home.at(page, 1).store(page, Ordering::SeqCst);
    }
    both.join(&Across {
        settles: true,
        ..HOW
    });
    let away = both.side(false);
    assert_eq!(away.at(9, 1).load(Ordering::SeqCst), 9);
    home.at(9, 1).store(10, Ordering::SeqCst);
    assert_eq!(away.at(9, 1).load(Ordering::SeqCst), 10);
    away.at(100, 1).store(7, Ordering::SeqCst);
    let last = both.away.1.memory.settle(&[0]).expect("away settles");
    // Home hears of it once all of it is sent.
    let told = both.home.1.memory.told(0, &mut Vec::new());
    assert_eq!(told.expect("home is told"), Some(last));
    let before = both.away.1.memory.crossings(0).expect("counts").sent_pages;
    assert_eq!(home.at(100, 1).load(Ordering::SeqCst), 7);
    assert_eq!(
        both.away.1.memory.crossings(0).expect("counts").sent_pages,
        before
    );
    // Changed again, it waits: for as long as away does not settle.
    away.at(100, 1).store(8, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let reading = scope.spawn(move || home.at(100, 1).load(Ordering::SeqCst));
        both.away.1.memory.wanted().expect("home wants it");
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            !reading.is_finished(),
            "home sees nothing that is not settled"
        );
        both.away.1.memory.settle(&[0]).expect("away settles");
        assert_eq!(reading.join().expect("home reads"), 8);
    });
    both.gather();
    both.end();
}

/// A page that settled before goes as the words that changed in it since, and whole when
/// most of them did, when it was zeros, or when home has had it meanwhile. Home has every
/// word of it all the same, and goes on from there when the other host is lost.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_that_settles_again_goes_as_what_changed_in_it() {
    const PAGES: u64 = 256;
    let both = Straddling::apart(PAGES);
    let home = both.side(true);
    for page in 0..PAGES {
        for word in 0..WORDS {
            home.at(page, word)
                .store(page * 1000 + word, Ordering::SeqCst);
        }
    }
    let (near, _far) = both.join(&Across {
        settles: true,
        logged: true,
        ..HOW
    });
    let away = both.side(false);
    let memory = &both.away.1.memory;
    let pages: Vec<u64> = (0..PAGES).collect();
    let mut is: Vec<Vec<u64>> = pages
        .iter()
        .map(|page| (0..WORDS).map(|word| page * 1000 + word).collect())
        .collect();
    let write = |is: &mut Vec<Vec<u64>>, page: u64, word: u64, value: u64| {
        away.at(page, word).store(value, Ordering::SeqCst);
        is[usize::try_from(page).unwrap()][usize::try_from(word).unwrap()] = value;
    };
    // What went as changes of a settlement, and what home was told of it.
    let mut last = 0;
    let mut settle = |written: &[u64]| {
        let round = memory.settle_logged(&[0], written).expect("away settles");
        let told = both.home.1.memory.told(0, &mut Vec::new());
        assert_eq!(told.expect("home is told"), Some(round));
        let all = memory.crossings(0).expect("counts").sent_changes;
        std::mem::replace(&mut last, all).abs_diff(all)
    };
    // Already the first time, home has each as it gave it.
    for page in 0..PAGES {
        write(&mut is, page, page, 1);
    }
    assert_eq!(settle(&pages), PAGES);
    // From one word to three quarters of the page: only then it goes whole.
    for page in 0..PAGES {
        for word in 0..=page * 2 {
            write(&mut is, page, word * 191 % WORDS, page + word + 7);
        }
    }
    assert_eq!(settle(&pages), 192);
    // Written with what was there already, it does not go at all.
    for page in 0..PAGES {
        let same = is[usize::try_from(page).unwrap()][3];
        write(&mut is, page, 3, same);
    }
    assert_eq!(settle(&pages), 0);
    // Zeros are said to be zeros, and what comes after by what is not.
    for word in 0..WORDS {
        write(&mut is, 5, word, 0);
    }
    assert_eq!(settle(&[5]), 0);
    write(&mut is, 5, 9, 9);
    assert_eq!(settle(&[5]), 0);
    // Home has it meanwhile, and changes it: away has it anew then, as home gave it.
    std::thread::scope(|scope| {
        let taking = scope.spawn(move || home.at(6, 11).store(12, Ordering::SeqCst));
        while !taking.is_finished() {
            if memory.crossings(0).is_ok() {
                settle(&[]);
            }
        }
    });
    is[6][11] = 12;
    write(&mut is, 6, 12, 13);
    assert_eq!(settle(&[6]), 1);
    write(&mut is, 6, 13, 14);
    assert_eq!(settle(&[6]), 1);
    // Of a page of zeros home keeps nothing: once it has read it, away writes it anew.
    for word in 0..WORDS {
        write(&mut is, 7, word, 0);
    }
    assert_eq!(settle(&[7]), 0);
    std::thread::scope(|scope| {
        let reading = scope.spawn(move || home.at(7, 3).load(Ordering::SeqCst));
        while !reading.is_finished() {
            if memory.crossings(0).is_ok() {
                settle(&[]);
            }
        }
        assert_eq!(reading.join().expect("home reads it"), 0);
    });
    write(&mut is, 7, 3, 21);
    assert_eq!(settle(&[7]), 0);
    write(&mut is, 7, 4, 22);
    assert_eq!(settle(&[7]), 1);
    // The other host is lost: home has it all.
    cut(&near);
    both.gather();
    for (page, words) in (0..).zip(&is) {
        for (word, value) in (0..).zip(words) {
            let found = home.at(page, word).load(Ordering::SeqCst);
            assert_eq!(found, *value, "page {page}, word {word}");
        }
    }
    both.end();
}

/// The same for more than the connections take at once, again and again, while home asks
/// for other pages all along: what waits to be sent waits as it was told. The module built
/// for tests has a connection take nothing of every seventh message at first.
#[test]
#[ignore = "needs root and the host module loaded"]
fn changes_that_wait_for_the_connection_arrive_as_they_were_told() {
    const PAGES: u64 = 8192;
    const ASKED: u64 = 1024;
    const ROUNDS: u64 = 40;
    let both = Straddling::apart(PAGES);
    let (near, _far) = both.join(&Across {
        settles: true,
        logged: true,
        ..HOW
    });
    let (home, away) = (both.side(true), both.side(false));
    let memory = &both.away.1.memory;
    let pages: Vec<u64> = (0..PAGES).collect();
    let settle = || {
        let settled = memory.settle_logged(&[0], &pages).expect("away settles");
        let told = both.home.1.memory.told(0, &mut Vec::new());
        assert_eq!(told.expect("home is told"), Some(settled));
    };
    let is = |page: u64, word: u64, round: u64| (page << 20 | word << 8 | round) * 3 + 1;
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let done = &done;
        let asking: Vec<_> = (0..3u64)
            .map(|id| {
                scope.spawn(move || {
                    let mut numbers = Numbers(id + 5);
                    while !done.load(Ordering::Relaxed) {
                        home.at(numbers.below(ASKED), 0).load(Ordering::Relaxed);
                    }
                })
            })
            .collect();
        for round in 1..=ROUNDS {
            for page in 0..ASKED {
                away.at(page, 0).store(round, Ordering::Relaxed);
            }
            for page in ASKED..PAGES {
                // Other words each time, from a few to many.
                let apart = 2 + usize::try_from(page % 90).unwrap();
                for word in (round % 3..WORDS).step_by(apart) {
                    away.at(page, word)
                        .store(is(page, word, round), Ordering::Relaxed);
                }
            }
            settle();
        }
        done.store(true, Ordering::Relaxed);
        while asking.iter().any(|one| !one.is_finished()) {
            settle();
        }
    });
    let crossed = memory.crossings(0).expect("counts");
    let changes = (PAGES - ASKED) * (ROUNDS - 1);
    assert!(crossed.sent_changes > changes * 9 / 10, "{crossed:?}");
    let expected: Vec<Vec<u64>> = (ASKED..PAGES)
        .map(|page| {
            (0..WORDS)
                .map(|word| away.at(page, word).load(Ordering::Relaxed))
                .collect()
        })
        .collect();
    cut(&near);
    both.gather();
    for (page, words) in (ASKED..).zip(&expected) {
        for (word, value) in (0..).zip(words) {
            let found = home.at(page, word).load(Ordering::Relaxed);
            assert_eq!(found, *value, "page {page}, word {word}");
        }
    }
    both.end();
}
