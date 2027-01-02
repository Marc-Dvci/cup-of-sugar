use std::fs::File;
use std::io;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

use virtax_machine::Bytes;

use crate::abi::{self, Plain};
use crate::failures::{NoSuchMemory, unknown};
use crate::names::MemoryName;
use crate::{MEMORY, open_device};

pub struct Memory {
    file: File,
    size: Bytes,
}

impl Memory {
    pub fn take(memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::take_at(Path::new(MEMORY), memory)
    }

    /// Takes the memory open: [`Control::write`](crate::Control::write) may
    /// go on laying into its regions until [`Memory::seal`], which a vmm
    /// calls before it first runs the machine. An ABI 1 module refuses the
    /// mode (EINVAL).
    pub fn take_open(memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::taken(Path::new(MEMORY), memory, abi::TAKE_OPEN)
    }

    pub fn take_at(device: &Path, memory: &MemoryName) -> io::Result<Result<Self, NoSuchMemory>> {
        Self::taken(device, memory, 0)
    }

    /// Seals an open take: from then on write() refuses the memory's regions.
    /// Returns once no write() into them is in flight. Sealing again, or a
    /// plain take, changes nothing and says it was sealed already.
    pub fn seal(&self) -> io::Result<Sealed> {
        // SAFETY: the ioctl takes no argument, on a descriptor this owns.
        Ok(match unsafe { abi::seal(self.file.as_raw_fd()) }? {
            0 => Sealed::Now,
            _ => Sealed::Already,
        })
    }

    fn taken(
        device: &Path,
        memory: &MemoryName,
        mode: u32,
    ) -> io::Result<Result<Self, NoSuchMemory>> {
        let file = open_device(device)?;
        let mut argument = abi::Take::zeroed();
        argument.memory = memory.encode();
        argument.mode = mode;
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::take(file.as_raw_fd(), &mut *argument) }?;
        Ok(match argument.failure {
            abi::NONE => Ok(Self {
                file,
                size: Bytes(argument.size),
            }),
            abi::NO_SUCH_MEMORY => Err(NoSuchMemory {
                memory: memory.clone(),
            }),
            other => return Err(unknown(other)),
        })
    }

    pub fn size(&self) -> Bytes {
        self.size
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn release(&self, first: u64, count: u64) -> io::Result<u64> {
        let mut argument = abi::Release {
            first,
            count,
            released: 0,
        };
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::release(self.file.as_raw_fd(), &mut argument) }?;
        Ok(argument.released)
    }
}

/// How a memory lies on two hosts: what [`Memory::across`] is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Across {
    /// Whether this host is the machine's home, which has every page at first.
    pub home: bool,
    /// How long a page that has come stays before it may go again, so that who
    /// asked for it gets to use it.
    pub hold: Duration,
    /// How long an answer is looked for before it is slept for.
    pub spin: Duration,
    /// How many pages after one asked for to read are given with it.
    pub ahead: u32,
    /// Whether the memory settles, on both hosts or on neither: then the other
    /// host may be lost at any moment, and home goes on from the last settlement
    /// ([`Memory::settle`]), whole.
    pub settles: bool,
    /// Away, where it settles: whether each settlement is told which pages were
    /// written ([`Memory::settle_logged`]). None is protected to find that out then.
    pub logged: bool,
    /// Which of up to [`abi::MOST_LENDERS`] other hosts this is, at home: the memory lies on
    /// all of them at once, and is gathered from each, or loses it, by itself. Away, 0.
    pub lender: u32,
}

/// What has crossed between the two hosts of a memory, as one of them counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Crossings {
    /// The other host is gone, or no longer answers.
    pub broken: bool,
    /// Messages this host sent, and those of them that carried a page.
    pub sent: u64,
    pub sent_pages: u64,
    /// Of those pages, the ones that went as what changed in them since they last did.
    pub sent_changes: u64,
    /// Pages that came to this host.
    pub came_pages: u64,
    /// Pages this host asked for, to read and to write.
    pub for_read: u64,
    pub for_write: u64,
    /// Pages given beside one asked for.
    pub beside: u64,
    /// Messages left for later: a page that had only just come, or that a
    /// device was still filling.
    pub later: u64,
    /// Accesses that waited for the other host, and how long in all.
    pub waits: u64,
    pub waited: Duration,
    /// Settlements, and at home the pages they brought.
    pub settled: u64,
    pub settled_pages: u64,
}

impl Memory {
    /// Has the memory lie on this host and the one `links` lead to, whose memory
    /// of the same size is asked the same from its side: from then on a page
    /// written on one host is never read as it was before on the other. The
    /// module keeps the connections until [`Memory::gather`], or until this and
    /// every other descriptor of the memory's file is closed.
    pub fn across(&self, how: &Across, links: &[TcpStream]) -> io::Result<()> {
        let micros = |time: Duration| u32::try_from(time.as_micros()).unwrap_or(u32::MAX);
        let mut argument = abi::Across {
            home: how.home.into(),
            count: u32::try_from(links.len()).unwrap_or(u32::MAX),
            hold_us: micros(how.hold),
            spin_us: micros(how.spin),
            ahead: how.ahead,
            settles: match how.settles && how.logged {
                true => abi::SETTLES_LOGGED,
                false => how.settles.into(),
            },
            lender: how.lender,
            ..Default::default()
        };
        if links.len() > abi::MOST_LINKS {
            return Err(io::Error::from_raw_os_error(nix::libc::EINVAL));
        }
        for (socket, link) in argument.sockets.iter_mut().zip(links) {
            *socket = link.as_raw_fd();
        }
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        unsafe { abi::across(self.file.as_raw_fd(), &raw const argument) }?;
        Ok(())
    }

    /// At home, brings every page back from `lender`, nothing of the machine running
    /// there any more; away, lets the memory go. Says how many pages went
    /// with the other host: none, unless it is gone.
    pub fn gather(&self, lender: u32) -> io::Result<u64> {
        let mut argument = abi::Gather {
            lender: lender.into(),
            ..Default::default()
        };
        // SAFETY: the argument is the struct this ioctl fills, and lives through the call.
        unsafe { abi::gather(self.file.as_raw_fd(), &raw mut argument) }?;
        Ok(argument.missing)
    }

    /// What has crossed between this host and `lender` since [`Memory::across`]; an error
    /// (EINVAL) when the memory does not lie there.
    pub fn crossings(&self, lender: u32) -> io::Result<Crossings> {
        let mut argument = abi::Crossings {
            lender: lender.into(),
            ..Default::default()
        };
        // SAFETY: the argument is the struct this ioctl fills, and lives through the call.
        unsafe { abi::crossings(self.file.as_raw_fd(), &raw mut argument) }?;
        let count = |which: usize| argument.counts[which];
        Ok(Crossings {
            broken: argument.broken != 0,
            sent: count(abi::SENT),
            sent_pages: count(abi::SENT_PAGES),
            sent_changes: count(abi::SENT_CHANGES),
            came_pages: count(abi::CAME_PAGES),
            for_read: count(abi::FOR_READ),
            for_write: count(abi::FOR_WRITE),
            beside: count(abi::BESIDE),
            later: count(abi::LATER),
            waits: count(abi::WAITS),
            waited: Duration::from_nanos(count(abi::WAITED_NS)),
            settled: count(abi::SETTLED),
            settled_pages: count(abi::SETTLED_PAGES),
        })
    }

    /// Away, none of the machine's processors running here: settles every page changed
    /// since the last settlement as it is now, with `state`, which home is told with
    /// them ([`Memory::told`]). The processors may run again once this returns, while
    /// the pages are copied and sent. Home has all of it or none. Says which settlement it is, counted from 1.
    pub fn settle(&self, state: &[u8]) -> io::Result<u64> {
        self.settle_logged(state, &[])
    }

    /// As [`Memory::settle`], of a memory that is logged ([`Across::logged`]): `pages`
    /// are those the machine's processors wrote since the last settlement, by their
    /// numbers, at least each that they did.
    pub fn settle_logged(&self, state: &[u8], pages: &[u64]) -> io::Result<u64> {
        let mut argument = abi::Settle {
            state: state.as_ptr().addr() as u64,
            size: state.len() as u64,
            round: 0,
            pages: pages.as_ptr().addr() as u64,
            count: pages.len() as u64,
        };
        // SAFETY: the argument is the struct this ioctl takes, and it and what it names live through the call.
        unsafe { abi::settle(self.file.as_raw_fd(), &raw mut argument) }?;
        Ok(argument.round)
    }

    /// Away: waits until a settlement is wanted, by home for a page only that can
    /// give it, or by [`Memory::want`]. An error (EPIPE) once home is gone.
    pub fn wanted(&self) -> io::Result<()> {
        // SAFETY: the ioctl takes no argument, on a descriptor this owns.
        unsafe { abi::wanted(self.file.as_raw_fd()) }?;
        Ok(())
    }

    /// Has [`Memory::wanted`] return.
    pub fn want(&self) -> io::Result<()> {
        // SAFETY: the ioctl takes no argument, on a descriptor this owns.
        unsafe { abi::want(self.file.as_raw_fd()) }?;
        Ok(())
    }

    /// At home: waits for the next settlement of `lender`'s and has its state in `state`. None
    /// once that is gone and all it settled has been told.
    pub fn told(&self, lender: u32, state: &mut Vec<u8>) -> io::Result<Option<u64>> {
        loop {
            let mut argument = abi::Told {
                state: state.as_mut_ptr().addr() as u64,
                size: state.capacity() as u64,
                round: 0,
                lender: lender.into(),
            };
            // SAFETY: the argument is the struct this ioctl takes, and the module writes no more than the vector's own room.
            let told = unsafe { abi::told(self.file.as_raw_fd(), &raw mut argument) };
            let size = usize::try_from(argument.size).unwrap_or(usize::MAX);
            match told {
                Ok(_) if argument.round == 0 => return Ok(None),
                Ok(_) => {
                    // SAFETY: the module wrote this many bytes, which fit the vector's room.
                    unsafe { state.set_len(size) };
                    return Ok(Some(argument.round));
                }
                Err(nix::errno::Errno::ENOSPC) => {
                    state.clear();
                    state.reserve(size);
                }
                Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// What [`Memory::seal`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sealed {
    /// This call sealed the take.
    Now,
    /// The take was sealed already: a plain take, or one sealed before.
    Already,
}
