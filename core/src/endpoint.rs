//! One device on the network: it accepts and makes connections, runs the Noise handshake and applies the trust rules.
//!
//! The connector sends `MLK` and a mode byte, then three Noise `XX` messages follow; the two `Hello`s travel as the
//! payloads of the second and third one. Pairing uses `XXpsk3` with the invite's secret, so only whoever saw the
//! invite can finish it.

use std::{
    io::{Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use snow::{Builder, HandshakeState};

use crate::{proto::Hello, session::Peer, Error, Identity, Invite, Result, Session, TrustStore};

pub(crate) const NOISE_KNOWN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const NOISE_PAIR: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
const MAGIC: &[u8; 3] = b"MLK";
const MODE_KNOWN: u8 = 1;
const MODE_PAIR: u8 = 2;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub enum Connect<'a> {
    /// A paired device; with a key, only that one.
    Known(Option<[u8; 32]>),
    /// First meeting, with the invite scanned from the other device.
    Pair(&'a Invite),
}

struct Offer {
    secret: [u8; 32],
    expires: Instant,
}

pub struct Endpoint {
    identity: Identity,
    hello: Hello,
    trust: Mutex<TrustStore>,
    offer: Mutex<Option<Offer>>,
}

type Closer = Box<dyn Fn() + Send + Sync>;

impl Endpoint {
    pub fn new(identity: Identity, hello: Hello, trust: TrustStore) -> Self {
        Endpoint { identity, hello, trust: Mutex::new(trust), offer: Mutex::new(None) }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.identity.public()
    }

    pub fn trust(&self) -> MutexGuard<'_, TrustStore> {
        self.trust.lock().unwrap()
    }

    /// Opens pairing for `ttl`: one attempt, whether it succeeds or not.
    pub fn invite(&self, addrs: Vec<String>, ttl: Duration) -> Result<Invite> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| Error::Protocol("no random numbers"))?;
        *self.offer.lock().unwrap() = Some(Offer { secret, expires: Instant::now() + ttl });
        Ok(Invite { key: self.public_key(), secret, name: self.hello.name.clone(), addrs })
    }

    pub fn accept_tcp(&self, tcp: TcpStream) -> Result<Session> {
        let (r, w, close) = split_tcp(&tcp)?;
        // the timeout goes before the session's reader starts: a read already waiting would keep it
        self.accept_with(r, w, close, || tcp.set_read_timeout(None))
    }

    pub fn connect_tcp(&self, addr: impl ToSocketAddrs, how: Connect) -> Result<Session> {
        let addr = addr.to_socket_addrs()?.next().ok_or(Error::Protocol("address does not resolve"))?;
        let tcp = TcpStream::connect_timeout(&addr, HANDSHAKE_TIMEOUT)?;
        let (r, w, close) = split_tcp(&tcp)?;
        self.connect_with(r, w, close, how, || tcp.set_read_timeout(None))
    }

    /// The listening side of any byte stream (TCP, a USB forward, a pipe).
    pub fn accept_io(&self, r: impl Read + Send + 'static, w: impl Write + Send + 'static, close: Closer) -> Result<Session> {
        self.accept_with(r, w, close, || Ok(()))
    }

    fn accept_with(
        &self,
        mut r: impl Read + Send + 'static,
        mut w: impl Write + Send + 'static,
        close: Closer,
        ready: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<Session> {
        let mut head = [0; 4];
        r.read_exact(&mut head)?;
        if &head[..3] != MAGIC {
            return Err(Error::Protocol("not a Link connection"));
        }
        let psk = match head[3] {
            MODE_KNOWN => None,
            MODE_PAIR => match self.offer.lock().unwrap().take() {
                Some(o) if o.expires > Instant::now() => Some(o.secret),
                _ => return Err(Error::NoOffer),
            },
            _ => return Err(Error::Protocol("unknown mode")),
        };
        let mut hs = self.handshake(psk.as_ref(), false)?;
        let mut out = vec![0; 65535];
        let mut payload = vec![0; 65535];
        // <- e
        hs.read_message(&read_record(&mut r)?, &mut payload)?;
        // -> e, ee, s, es + our hello
        let n = hs.write_message(&postcard::to_stdvec(&self.hello)?, &mut out)?;
        write_record(&mut w, &out[..n])?;
        // <- s, se + their hello
        let n = hs.read_message(&read_record(&mut r)?, &mut payload)?;
        let hello: Hello = postcard::from_bytes(&payload[..n])?;
        let key = remote_key(&hs)?;
        match psk {
            Some(_) => self.trust().add(key, &hello.name)?,
            None if !self.trust().is_trusted(&key) => return Err(Error::Untrusted(key)),
            None => {}
        }
        ready()?;
        finish(hs, key, hello, r, w, false, close)
    }

    /// The connecting side of any byte stream.
    pub fn connect_io(&self, r: impl Read + Send + 'static, w: impl Write + Send + 'static, close: Closer, how: Connect) -> Result<Session> {
        self.connect_with(r, w, close, how, || Ok(()))
    }

    fn connect_with(
        &self,
        mut r: impl Read + Send + 'static,
        mut w: impl Write + Send + 'static,
        close: Closer,
        how: Connect,
        ready: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<Session> {
        let (mode, psk) = match &how {
            Connect::Known(_) => (MODE_KNOWN, None),
            Connect::Pair(invite) => (MODE_PAIR, Some(invite.secret)),
        };
        w.write_all(&[MAGIC[0], MAGIC[1], MAGIC[2], mode])?;
        let mut hs = self.handshake(psk.as_ref(), true)?;
        let mut out = vec![0; 65535];
        let mut payload = vec![0; 65535];
        // -> e
        let n = hs.write_message(&[], &mut out)?;
        write_record(&mut w, &out[..n])?;
        // <- e, ee, s, es + their hello
        let n = hs.read_message(&read_record(&mut r)?, &mut payload)?;
        let hello: Hello = postcard::from_bytes(&payload[..n])?;
        let key = remote_key(&hs)?;
        // checked before our identity and hello are sent
        match &how {
            Connect::Pair(invite) if invite.key != key => return Err(Error::WrongDevice),
            Connect::Known(Some(want)) if *want != key => return Err(Error::WrongDevice),
            Connect::Known(_) if !self.trust().is_trusted(&key) => return Err(Error::Untrusted(key)),
            _ => {}
        }
        // -> s, se + our hello
        let n = hs.write_message(&postcard::to_stdvec(&self.hello)?, &mut out)?;
        write_record(&mut w, &out[..n])?;
        let pairing = matches!(how, Connect::Pair(_));
        let name = hello.name.clone();
        ready()?;
        let session = finish(hs, key, hello, r, w, true, close)?;
        if pairing {
            // the listener answers the first stream only if it accepted the secret: remember it only then
            session.ping()?;
            self.trust().add(key, &name)?;
        }
        Ok(session)
    }

    fn handshake(&self, psk: Option<&[u8; 32]>, initiator: bool) -> Result<HandshakeState> {
        let pattern = if psk.is_some() { NOISE_PAIR } else { NOISE_KNOWN };
        let mut builder = Builder::new(pattern.parse()?).local_private_key(&self.identity.private)?;
        if let Some(psk) = psk {
            builder = builder.psk(3, psk)?;
        }
        Ok(if initiator { builder.build_initiator()? } else { builder.build_responder()? })
    }
}

fn split_tcp(tcp: &TcpStream) -> Result<(TcpStream, TcpStream, Closer)> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    // a peer that stopped taking data ends the session instead of blocking every writer for ever
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let (r, w, c) = (tcp.try_clone()?, tcp.try_clone()?, tcp.try_clone()?);
    Ok((r, w, Box::new(move || drop(c.shutdown(Shutdown::Both)))))
}

fn remote_key(hs: &HandshakeState) -> Result<[u8; 32]> {
    hs.get_remote_static().and_then(|k| k.try_into().ok()).ok_or(Error::Protocol("no remote key"))
}

fn finish(
    hs: HandshakeState,
    key: [u8; 32],
    hello: Hello,
    r: impl Read + Send + 'static,
    w: impl Write + Send + 'static,
    initiator: bool,
    close: Closer,
) -> Result<Session> {
    // both ends derive the same six digits from the handshake, for a "do they match?" screen
    let h = hs.get_handshake_hash();
    let code = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) % 1_000_000;
    let code = format!("{:03} {:03}", code / 1000, code % 1000);
    let transport = hs.into_transport_mode()?;
    Ok(Session::start(Box::new(r), Box::new(w), transport, Peer { key, hello, code }, initiator, close))
}

pub(crate) fn write_record(w: &mut impl Write, record: &[u8]) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(2 + record.len());
    out.extend_from_slice(&(record.len() as u16).to_be_bytes());
    out.extend_from_slice(record);
    w.write_all(&out)?;
    w.flush()
}

pub(crate) fn read_record(r: &mut (impl Read + ?Sized)) -> std::io::Result<Vec<u8>> {
    let mut len = [0; 2];
    r.read_exact(&mut len)?;
    let mut record = vec![0; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut record)?;
    Ok(record)
}
