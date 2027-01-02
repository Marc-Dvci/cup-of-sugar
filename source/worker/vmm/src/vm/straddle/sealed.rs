//! How a connection between a machine's home and its lender is made, and sealed.
//!
//! What goes by them is the machine: its memory and its processors. So each end shows
//! that it knows the secret of the loan without saying it, and from then on the kernel
//! seals all that the connection carries (kernel TLS, AES-GCM as in TLS 1.3), with keys made
//! from the secret and from a number each end drew for this connection alone. The host
//! module, which the memory's connections are handed to, reads and writes them as any other:
//! nothing goes through this process.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;

use anyhow::Context;
use hkdf::Hkdf;
use sha2::Sha256;

use super::Secret;

/// Which connection of a loan it is, and of how many besides the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub which: u8,
    pub links: u8,
}

type Drawn = [u8; 32];

/// Linux's: <linux/tls.h> and <linux/tcp.h>.
const SOL_TLS: libc::c_int = 282;
const TLS_TX: libc::c_int = 1;
const TLS_RX: libc::c_int = 2;
const TLS_1_3: u16 = 0x0304;
const AES_GCM_128: u16 = 51;

/// struct tls12_crypto_info_aes_gcm_128: TLS 1.3 takes the same.
#[repr(C)]
struct Keys {
    version: u16,
    cipher: u16,
    iv: [u8; 8],
    key: [u8; 16],
    salt: [u8; 4],
    record: [u8; 8],
}

/// All that comes of the secret for one connection.
struct Drawing(Hkdf<Sha256>, Place);

impl Drawing {
    fn of(secret: &Secret, home: &Drawn, lender: &Drawn, place: Place) -> Self {
        let both = [home.as_slice(), lender].concat();
        Self(Hkdf::new(Some(&both), secret), place)
    }

    fn draw<const BYTES: usize>(&self, what: &str) -> [u8; BYTES] {
        let mut drawn = [0; BYTES];
        let Place { which, links } = self.1;
        self.0
            .expand_multi_info(
                &[b"virtax straddle ", what.as_bytes(), &[which, links]],
                &mut drawn,
            )
            .expect("far less than 255 times 32 bytes");
        drawn
    }

    fn keys(&self, what: &str) -> Keys {
        let drawn: [u8; 28] = self.draw(what);
        let (key, nonce) = drawn.split_at(16);
        Keys {
            version: TLS_1_3,
            cipher: AES_GCM_128,
            key: key.try_into().expect("16 bytes"),
            salt: nonce[..4].try_into().expect("4 bytes"),
            iv: nonce[4..].try_into().expect("8 bytes"),
            record: [0; 8],
        }
    }
}

fn drawn() -> anyhow::Result<Drawn> {
    let mut drawn = [0; 32];
    getrandom::fill(&mut drawn).context("no random bytes")?;
    Ok(drawn)
}

/// Compares all of both, however soon they differ.
fn is_same(one: &[u8], other: &[u8]) -> bool {
    one.len() == other.len()
        && one
            .iter()
            .zip(other)
            .fold(0, |differs, (a, b)| differs | (a ^ b))
            == 0
}

fn set<T>(
    stream: &TcpStream,
    level: libc::c_int,
    name: libc::c_int,
    to: &T,
) -> std::io::Result<()> {
    // SAFETY: the kernel reads as many bytes as `to` has, which lives through the call.
    let set = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            level,
            name,
            std::ptr::from_ref(to).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    };
    match set {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// From now on the kernel seals what is written to the connection with `says`, and
/// opens what comes with `hears`.
fn seal(stream: &TcpStream, says: &Keys, hears: &Keys) -> anyhow::Result<()> {
    set(stream, libc::IPPROTO_TCP, libc::TCP_ULP, b"tls\0")
        .context("the kernel cannot seal a connection: it has no module tls")?;
    set(stream, SOL_TLS, TLS_TX, says).context("the kernel takes no key to seal with")?;
    set(stream, SOL_TLS, TLS_RX, hears).context("the kernel takes no key to open with")
}

/// Home comes to the lender by a new connection.
pub fn come(mut stream: TcpStream, secret: &Secret, place: Place) -> anyhow::Result<TcpStream> {
    let ours = drawn()?;
    stream.write_all(&[ours.as_slice(), &[place.which, place.links]].concat())?;
    let mut said = [0; 64];
    stream.read_exact(&mut said)?;
    let (theirs, shown) = said.split_at(32);
    let drawing = Drawing::of(secret, &ours, theirs.try_into()?, place);
    anyhow::ensure!(
        is_same(shown, &drawing.draw::<32>("the lender")),
        "who answers does not know the secret"
    );
    stream.write_all(&drawing.draw::<32>("home"))?;
    seal(
        &stream,
        &drawing.keys("to the lender"),
        &drawing.keys("to home"),
    )?;
    Ok(stream)
}

/// The lender lets home in, and no one who does not know the secret.
pub fn let_in(mut stream: TcpStream, secret: &Secret) -> anyhow::Result<(TcpStream, Place)> {
    let mut said = [0; 34];
    stream.read_exact(&mut said)?;
    let theirs: Drawn = said[..32].try_into()?;
    let place = Place {
        which: said[32],
        links: said[33],
    };
    let ours = drawn()?;
    let drawing = Drawing::of(secret, &theirs, &ours, place);
    stream.write_all(&[ours.as_slice(), &drawing.draw::<32>("the lender")].concat())?;
    let mut shown = [0; 32];
    stream.read_exact(&mut shown)?;
    anyhow::ensure!(
        is_same(&shown, &drawing.draw::<32>("home")),
        "it does not know the secret"
    );
    seal(
        &stream,
        &drawing.keys("to home"),
        &drawing.keys("to the lender"),
    )?;
    Ok((stream, place))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    const PLACE: Place = Place { which: 2, links: 4 };

    #[test]
    fn each_connection_has_keys_of_its_own_and_one_for_each_way() {
        let (home, lender) = ([1; 32], [2; 32]);
        let of = |secret, home, lender, place| {
            let drawing = Drawing::of(&secret, &home, &lender, place);
            [
                drawing.keys("to home").key,
                drawing.keys("to the lender").key,
            ]
        };
        let other = Place { which: 3, ..PLACE };
        let mut all = [
            of([7; 32], home, lender, PLACE),
            of([8; 32], home, lender, PLACE),
            of([7; 32], lender, home, PLACE),
            of([7; 32], home, home, PLACE),
            of([7; 32], home, lender, other),
        ]
        .concat();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 10);
    }

    /// Who is between the two sees all that goes by the connection, and hands it on.
    fn between(
        listener: TcpListener,
        to: std::net::SocketAddr,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let (mut near, _) = listener.accept().unwrap();
            let mut far = TcpStream::connect(to).unwrap();
            let (mut back, mut into) = (far.try_clone().unwrap(), near.try_clone().unwrap());
            let other = std::thread::spawn(move || std::io::copy(&mut back, &mut into));
            let (mut seen, mut bytes) = (Vec::new(), [0; 4096]);
            while let Ok(read @ 1..) = near.read(&mut bytes) {
                seen.extend_from_slice(&bytes[..read]);
                far.write_all(&bytes[..read]).unwrap();
            }
            let _ = far.shutdown(std::net::Shutdown::Write);
            let _ = other.join();
            seen
        })
    }

    #[test]
    #[ignore = "needs the kernel's module tls"]
    fn who_is_between_sees_neither_the_secret_nor_what_is_said() {
        let secret: Secret = std::array::from_fn(|at| u8::try_from(at * 7 + 1).unwrap());
        let words = b"the machine's memory, page after page after page";
        let lender = TcpListener::bind("127.0.0.1:0").unwrap();
        let middle = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = middle.local_addr().unwrap();
        let watching = between(middle, lender.local_addr().unwrap());
        let lending = std::thread::spawn(move || {
            let (mut stream, place) = let_in(lender.accept().unwrap().0, &secret).unwrap();
            assert_eq!(place, PLACE);
            stream.write_all(&[1]).unwrap();
            let mut heard = Vec::new();
            stream.read_to_end(&mut heard).unwrap();
            heard
        });
        let mut home = come(TcpStream::connect(address).unwrap(), &secret, PLACE).unwrap();
        for _ in 0..100 {
            home.write_all(words).unwrap();
        }
        // A connection that is over cannot be sealed any more: the lender says when it has.
        home.read_exact(&mut [0]).unwrap();
        home.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(lending.join().unwrap(), words.repeat(100));
        drop(home);
        let seen = watching.join().unwrap();
        assert!(seen.len() > words.len() * 100);
        let has = |what: &[u8]| seen.windows(what.len()).any(|found| found == what);
        assert!(!has(&secret[..8]) && !has(&words[..8]));
    }

    #[test]
    fn who_does_not_know_the_secret_is_found_out_on_either_side() {
        for (home, lender) in [([1; 32], [2; 32]), ([2; 32], [1; 32])] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let lending =
                std::thread::spawn(move || let_in(listener.accept().unwrap().0, &lender).is_err());
            assert!(come(TcpStream::connect(address).unwrap(), &home, PLACE).is_err());
            assert!(lending.join().unwrap());
        }
        // One who goes on all the same, without what shows that it knows.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut stranger = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let lending =
            std::thread::spawn(move || let_in(listener.accept().unwrap().0, &[1; 32]).is_err());
        stranger.write_all(&[9; 34 + 32]).unwrap();
        assert!(lending.join().unwrap());
    }
}
