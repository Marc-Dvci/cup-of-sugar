//! What the vmms of a straddling machine's two servers say to each other: the
//! processors that change server, the interrupts sent to one that is on the
//! other, and what a borrowed processor asks of a device, which are all at home.
//!
//! One connection carries it, apart from the memory's (the host module's own):
//! an interrupt never waits behind pages.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prost::Message as _;

use crate::proto::saved;
use crate::vm::bus::lock;
use crate::vm::places::{Access, Space};

/// How long the next message is looked for before it is slept for: about what
/// going to sleep and being woken take.
const SPIN: Duration = Duration::from_micros(50);
/// Larger than any message: a processor's state is some 20 KiB.
const MOST: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Processor `id` runs with whoever receives this from now on.
    Processor {
        id: u8,
        state: Box<saved::Processor>,
    },
    /// Home asks for processor `id` back.
    Return {
        id: u8,
    },
    /// An interrupt was sent to processor `id`, which runs with whoever
    /// receives this: its vector, 2 for an NMI.
    Interrupt {
        id: u8,
        vector: u8,
    },
    /// Processor `id` reaches for a device, and waits for the answer.
    Access {
        id: u8,
        access: Access,
    },
    Answer {
        id: u8,
        data: Vec<u8>,
    },
    /// The machine as home has it, which the lender makes its half of.
    Shape(Box<saved::Straddled>),
    /// The lender's half is made.
    Ready,
    /// Home's moment `sent`, and the lender's when it read that.
    Ping {
        sent: u64,
    },
    Pong {
        sent: u64,
        read: u64,
    },
    /// When the lender's counter says `counter`, the machine's says `guest`, and
    /// its clock `clock` nanoseconds: known to within `within` of the machine's ticks.
    Clock {
        counter: u64,
        guest: u64,
        clock: u64,
        within: u64,
    },
    /// The machine ended on the lender's side: a processor shut down (none said)
    /// or could not go on.
    Ended {
        why: String,
    },
}

fn put_bytes(into: &mut Vec<u8>, bytes: &[u8]) {
    into.extend_from_slice(bytes);
}

impl Message {
    fn encode(&self) -> Vec<u8> {
        let mut said = vec![0; 4];
        match self {
            Self::Processor { id, state } => {
                said.extend([1, *id]);
                put_bytes(&mut said, &state.encode_to_vec());
            }
            Self::Return { id } => said.extend([2, *id]),
            Self::Interrupt { id, vector } => said.extend([3, *id, *vector]),
            Self::Access { id, access } => {
                said.extend([
                    4,
                    *id,
                    (access.space == Space::Port).into(),
                    access.write.into(),
                ]);
                put_bytes(&mut said, &access.address.to_le_bytes());
                put_bytes(&mut said, &access.data);
            }
            Self::Answer { id, data } => {
                said.extend([5, *id]);
                put_bytes(&mut said, data);
            }
            Self::Shape(shape) => {
                said.push(6);
                put_bytes(&mut said, &shape.encode_to_vec());
            }
            Self::Ready => said.push(7),
            Self::Ping { sent } => {
                said.push(8);
                put_bytes(&mut said, &sent.to_le_bytes());
            }
            Self::Pong { sent, read } => {
                said.push(9);
                put_bytes(&mut said, &sent.to_le_bytes());
                put_bytes(&mut said, &read.to_le_bytes());
            }
            Self::Clock {
                counter,
                guest,
                clock,
                within,
            } => {
                said.push(10);
                for word in [counter, guest, clock, within] {
                    put_bytes(&mut said, &word.to_le_bytes());
                }
            }
            Self::Ended { why } => {
                said.push(11);
                put_bytes(&mut said, why.as_bytes());
            }
        }
        let length = u32::try_from(said.len() - 4).unwrap_or(u32::MAX);
        said[..4].copy_from_slice(&length.to_le_bytes());
        said
    }

    fn of(said: &[u8]) -> Option<Self> {
        let (&kind, rest) = said.split_first()?;
        let first = || rest.first().copied();
        let word = |index: usize| {
            let bytes = rest.get(index * 8..index * 8 + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        };
        Some(match kind {
            1 => Self::Processor {
                id: first()?,
                state: Box::new(saved::Processor::decode(&rest[1..]).ok()?),
            },
            2 => Self::Return { id: first()? },
            3 => Self::Interrupt {
                id: first()?,
                vector: *rest.get(1)?,
            },
            4 => Self::Access {
                id: first()?,
                access: Access {
                    space: match *rest.get(1)? {
                        0 => Space::Memory,
                        _ => Space::Port,
                    },
                    write: *rest.get(2)? != 0,
                    address: u64::from_le_bytes(rest.get(3..11)?.try_into().ok()?),
                    data: rest.get(11..)?.to_vec(),
                },
            },
            5 => Self::Answer {
                id: first()?,
                data: rest[1..].to_vec(),
            },
            6 => Self::Shape(Box::new(saved::Straddled::decode(rest).ok()?)),
            7 => Self::Ready,
            8 => Self::Ping { sent: word(0)? },
            9 => Self::Pong {
                sent: word(0)?,
                read: word(1)?,
            },
            10 => Self::Clock {
                counter: word(0)?,
                guest: word(1)?,
                clock: word(2)?,
                within: word(3)?,
            },
            11 => Self::Ended {
                why: String::from_utf8_lossy(rest).into_owned(),
            },
            _ => return None,
        })
    }
}

/// The end that says things: shared by all who have something to say, each
/// message whole.
#[derive(Clone)]
pub struct Said(Arc<Mutex<TcpStream>>);

impl Said {
    pub fn say(&self, message: &Message) -> io::Result<()> {
        let said = message.encode();
        lock(&self.0).write_all(&said)
    }

    /// Ends the connection, for both ends of it.
    pub fn end(&self) {
        let _ = lock(&self.0).shutdown(std::net::Shutdown::Both);
    }
}

/// The end that hears: one thread's.
pub struct Heard {
    stream: TcpStream,
    kept: Vec<u8>,
}

/// The two ends of the connection to the other server's vmm.
pub fn ends(stream: TcpStream) -> io::Result<(Said, Heard)> {
    stream.set_nodelay(true)?;
    let said = Said(Arc::new(Mutex::new(stream.try_clone()?)));
    Ok((
        said,
        Heard {
            stream,
            kept: Vec::new(),
        },
    ))
}

impl Heard {
    /// The next message, or none once the other end has closed.
    pub fn hear(&mut self) -> io::Result<Option<Message>> {
        loop {
            if let Some(length) = self.kept.first_chunk::<4>() {
                let length = u32::from_le_bytes(*length) as usize;
                if length > MOST {
                    return Err(io::Error::other(format!("a message of {length} bytes")));
                }
                if let Some(said) = self.kept.get(4..4 + length) {
                    let message = Message::of(said)
                        .ok_or_else(|| io::Error::other("a message that says nothing known"))?;
                    self.kept.drain(..4 + length);
                    return Ok(Some(message));
                }
            }
            if self.more()? == 0 {
                return match self.kept.is_empty() {
                    true => Ok(None),
                    false => Err(io::ErrorKind::UnexpectedEof.into()),
                };
            }
        }
    }

    fn more(&mut self) -> io::Result<usize> {
        let mut bytes = [0; 4096];
        let began = Instant::now();
        while began.elapsed() < SPIN {
            // SAFETY: the descriptor is the stream's, and the buffer is as long as is said.
            let read = unsafe {
                libc::recv(
                    self.stream.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if let Ok(read) = usize::try_from(read) {
                self.kept.extend_from_slice(&bytes[..read]);
                return Ok(read);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error);
            }
            std::hint::spin_loop();
        }
        let read = self.stream.read(&mut bytes)?;
        self.kept.extend_from_slice(&bytes[..read]);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every() -> Vec<Message> {
        vec![
            Message::Processor {
                id: 3,
                state: Box::new(saved::Processor {
                    regs: vec![1, 2, 3],
                    tsc_khz: 3_800_000,
                    ..Default::default()
                }),
            },
            Message::Return { id: 7 },
            Message::Interrupt { id: 2, vector: 251 },
            Message::Access {
                id: 1,
                access: Access {
                    space: Space::Port,
                    address: 0x3f8,
                    data: vec![65],
                    write: true,
                },
            },
            Message::Access {
                id: 1,
                access: Access {
                    space: Space::Memory,
                    address: 0xc000_3004,
                    data: vec![0; 8],
                    write: false,
                },
            },
            Message::Answer {
                id: 1,
                data: vec![1, 2, 3, 4],
            },
            Message::Shape(Box::default()),
            Message::Ready,
            Message::Ping { sent: u64::MAX },
            Message::Pong { sent: 5, read: 6 },
            Message::Clock {
                counter: 1,
                guest: 2,
                clock: 3,
                within: 4,
            },
            Message::Ended {
                why: "a processor shut down".into(),
            },
        ]
    }

    #[test]
    fn what_is_said_is_heard_however_it_is_cut_on_its_way() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        let (_, mut heard) = ends(far).unwrap();
        let hearing = std::thread::spawn(move || {
            let mut all = Vec::new();
            while let Some(message) = heard.hear().unwrap() {
                all.push(message);
            }
            all
        });
        for message in every() {
            for piece in message.encode().chunks(3) {
                near.write_all(piece).unwrap();
                near.flush().unwrap();
            }
        }
        drop(near);
        assert_eq!(hearing.join().unwrap(), every());
    }

    #[test]
    fn a_message_cut_short_or_unknown_is_nothing() {
        for message in every() {
            let said = message.encode();
            assert_eq!(Message::of(&said[4..]), Some(message));
        }
        assert_eq!(Message::of(&[]), None);
        assert_eq!(Message::of(&[3, 1]), None);
        assert_eq!(Message::of(&[200, 1, 2]), None);
    }
}
