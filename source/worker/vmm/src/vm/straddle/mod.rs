//! One machine on two servers.
//!
//! A machine's *home* is the server that has its devices and made it. Another
//! server can lend it processors: the machine then *straddles* the two. Each
//! server has a KVM machine of the same shape, with a processor for each of the
//! machine's; a processor runs on one of them, and on the other a stand-in
//! ([`stand_in`]) takes its place and sends on what is sent to it. The memory is
//! one: the host module keeps every page of it the same on both servers
//! (worker/kernel/zig/Straddle.zig). The devices are at home, and what a
//! borrowed processor asks of them is done there ([`home`]). The machine's
//! clock says the same on both ([`clock`]). It outlives the lender, which may be
//! lost at any moment ([`settle`]).
//!
//! Several servers may lend to a machine at once. Each knows of its home alone: to it,
//! every processor it does not have is at home. What one's processors send another's goes by
//! home, where the stand-in of each catches it, and a page goes from one to another by home's
//! memory. So each is borrowed of, given back to and lost by itself: a [`home::Home`] for each.

pub mod away;
pub mod between;
pub mod clock;
pub mod home;
mod joint;
mod sealed;
mod settle;
pub mod stand_in;
mod stolen;
pub mod wire;
pub mod written;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context;
use sealed::Place;
use virtax_host_module::Across;
use zerocopy::FromBytes;

/// What home shows the lender to be let in, on each connection: made for one
/// lending, and known to the two workers that agreed it.
pub type Secret = [u8; 32];

/// How a machine straddles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct How {
    /// How many connections carry its memory.
    pub links: u8,
    /// See [`Across`].
    pub hold: Duration,
    pub spin: Duration,
    pub ahead: u32,
    /// Whether the machine outlives the lender: else it ends with it.
    pub settles: bool,
    /// The lender's: whether KVM logs there what the borrowed processors write.
    pub logged: bool,
}

impl Default for How {
    fn default() -> Self {
        Self {
            links: 9,
            hold: Duration::from_micros(50),
            spin: Duration::from_micros(50),
            ahead: 63,
            settles: true,
            logged: false,
        }
    }
}

impl How {
    fn across(&self, home: bool, lender: u8) -> Across {
        Across {
            home,
            lender: lender.into(),
            hold: self.hold,
            spin: self.spin,
            ahead: self.ahead,
            settles: self.settles,
            logged: self.logged,
        }
    }
}

fn read<T: FromBytes>(bytes: &[u8], what: &str) -> anyhow::Result<T> {
    T::read_from_bytes(bytes)
        .map_err(|_| anyhow::anyhow!("a processor's {what} came as {} bytes", bytes.len()))
}

const COMES_IN: Duration = Duration::from_secs(5);

/// Home comes to the lender at `address`: the connection the vmms talk on, and
/// `links` for the memory, each sealed ([`sealed`]).
fn come(
    address: SocketAddr,
    secret: &Secret,
    links: u8,
) -> anyhow::Result<(TcpStream, Vec<TcpStream>)> {
    let connection = |which: u8| -> anyhow::Result<TcpStream> {
        let stream = TcpStream::connect_timeout(&address, COMES_IN)
            .with_context(|| format!("cannot reach the lending server at {address}"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(COMES_IN))?;
        let stream = sealed::come(stream, secret, Place { which, links })
            .context("the lending server does not let the machine in")?;
        stream.set_read_timeout(None)?;
        Ok(stream)
    };
    let talk = connection(0)?;
    let links = (1..=links).map(connection).collect::<anyhow::Result<_>>()?;
    Ok((talk, links))
}

/// How many may be shown in at once.
const AT_THE_DOOR: usize = 64;

/// The lender lets home in: as [`come`] says it. Whoever does not know the secret
/// is turned away, and home still waited for until `until`. Each is heard by itself: one
/// that says nothing holds up no other.
fn welcome(
    listener: &TcpListener,
    secret: &Secret,
    until: Instant,
) -> anyhow::Result<(TcpStream, Vec<TcpStream>)> {
    listener.set_nonblocking(true)?;
    let secret = Arc::new(*secret);
    let (shown_in, known) = mpsc::channel();
    let mut come: Vec<Option<TcpStream>> = Vec::new();
    loop {
        let accepted = match Arc::strong_count(&secret) <= AT_THE_DOOR {
            true => listener.accept(),
            false => Err(std::io::ErrorKind::WouldBlock.into()),
        };
        match accepted {
            Ok((stream, from)) => {
                let (secret, shown_in) = (secret.clone(), shown_in.clone());
                std::thread::Builder::new()
                    .name("virtax-let-in".into())
                    .spawn(move || match let_in(stream, &secret) {
                        Ok(one) => {
                            let _ = shown_in.send(one);
                        }
                        Err(error) => tracing::warn!(
                            %from,
                            error = format!("{error:#}"),
                            "a stranger is turned away"
                        ),
                    })?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                anyhow::ensure!(
                    Instant::now() < until,
                    "the machine that was to be lent processors never came"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error).context("cannot wait for a machine"),
        }
        for (stream, Place { which, links }) in known.try_iter() {
            come.resize_with(usize::from(links) + 1, || None);
            if let Some(slot) = come.get_mut(usize::from(which)) {
                *slot = Some(stream);
            }
        }
        if come.len() > 1 && come.iter().all(Option::is_some) {
            let mut all = come.into_iter().flatten();
            let talk = all.next().context("the vmms' own connection")?;
            return Ok((talk, all.collect()));
        }
    }
}

fn let_in(stream: TcpStream, secret: &Secret) -> anyhow::Result<(TcpStream, Place)> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(COMES_IN))?;
    let (stream, place) = sealed::let_in(stream, secret)?;
    stream.set_read_timeout(None)?;
    Ok((stream, place))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[test]
    #[ignore = "needs the kernel's module tls"]
    fn home_is_let_in_with_each_connection_in_its_place_and_a_stranger_is_not() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let secret = [7; 32];
        let waiting = std::thread::spawn(move || {
            welcome(&listener, &secret, Instant::now() + Duration::from_secs(5)).unwrap()
        });
        let mut stranger = TcpStream::connect(address).unwrap();
        stranger.write_all(&[8; 34]).unwrap();
        let (mut talk, mut links) = come(address, &secret, 3).unwrap();
        talk.write_all(&[100]).unwrap();
        for (index, link) in (1..).zip(&mut links) {
            link.write_all(&[index]).unwrap();
        }
        let (mut talk, links) = waiting.join().unwrap();
        let first = |stream: &mut TcpStream| {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            byte[0]
        };
        assert_eq!(first(&mut talk), 100);
        let found: Vec<u8> = links.into_iter().map(|mut link| first(&mut link)).collect();
        assert_eq!(found, [1, 2, 3]);
        // It was heard all along, held up nobody, and does not know what it is asked.
        stranger.read_exact(&mut [0; 64]).unwrap();
        stranger.write_all(&[8; 32]).unwrap();
        assert_eq!(stranger.read(&mut [0]).unwrap_or(0), 0, "it is turned away");
    }

    #[test]
    fn a_home_that_never_comes_is_not_waited_for_for_ever() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let until = Instant::now() + Duration::from_millis(30);
        assert!(welcome(&listener, &[1; 32], until).is_err());
    }
}
