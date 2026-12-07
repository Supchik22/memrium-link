//! The encrypted connection and the streams multiplexed on it. Either side may open a stream.
//!
//! A packet is `[stream id: u32][flag: u8][data]`, sealed into one Noise record. One thread per session reads and
//! hands the data to the streams. There is no per-stream flow control yet: the services ask for bounded chunks.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use snow::TransportState;

use crate::{
    endpoint::{read_record, write_record},
    proto::Hello,
    Error, Result,
};

const OPEN: u8 = 1;
const DATA: u8 = 2;
const FIN: u8 = 3;
const PING: u8 = 4;
const PONG: u8 = 5;
const CHUNK: usize = 32 * 1024;

/// The device at the other end.
#[derive(Clone, Debug)]
pub struct Peer {
    pub key: [u8; 32],
    pub hello: Hello,
    /// Six digits both ends can show to confirm they talk to each other.
    pub code: String,
}

struct Inner {
    // lock order: writer, then transport (records must leave in the order they were sealed)
    writer: Mutex<Box<dyn Write + Send>>,
    transport: Mutex<TransportState>,
    streams: Mutex<HashMap<u32, Sender<Vec<u8>>>>,
    pongs: Mutex<Vec<Sender<()>>>,
    next_id: AtomicU32,
    closed: AtomicBool,
    closer: Box<dyn Fn() + Send + Sync>,
}

impl Inner {
    fn send(&self, id: u32, flag: u8, data: &[u8]) -> io::Result<()> {
        let mut plain = Vec::with_capacity(5 + data.len());
        plain.extend_from_slice(&id.to_le_bytes());
        plain.push(flag);
        plain.extend_from_slice(data);
        let mut sealed = vec![0; plain.len() + 16];
        let mut writer = self.writer.lock().unwrap();
        let n = self.transport.lock().unwrap().write_message(&plain, &mut sealed).map_err(io::Error::other)?;
        let sent = write_record(&mut *writer, &sealed[..n]);
        // half a record may be out: nothing after it could be read
        if sent.is_err() {
            self.close();
        }
        sent
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        (self.closer)();
    }
}

#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
    incoming: Arc<Mutex<Receiver<Stream>>>,
    peer: Arc<Peer>,
}

impl Session {
    pub(crate) fn start(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        transport: TransportState,
        peer: Peer,
        initiator: bool,
        closer: Box<dyn Fn() + Send + Sync>,
    ) -> Session {
        let inner = Arc::new(Inner {
            writer: Mutex::new(writer),
            transport: Mutex::new(transport),
            streams: Mutex::default(),
            pongs: Mutex::default(),
            // the two sides number their streams apart
            next_id: AtomicU32::new(if initiator { 1 } else { 2 }),
            closed: AtomicBool::new(false),
            closer,
        });
        let (tx, rx) = mpsc::channel();
        let shared = inner.clone();
        thread::spawn(move || {
            let _ = read_loop(&shared, reader, tx);
            shared.close();
            // dropping the senders ends every stream's reads and every waiting ping
            shared.streams.lock().unwrap().clear();
            shared.pongs.lock().unwrap().clear();
        });
        Session { inner, incoming: Arc::new(Mutex::new(rx)), peer: Arc::new(peer) }
    }

    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub fn close(&self) {
        self.inner.close()
    }

    /// Opens a new stream to the other side.
    pub fn open(&self) -> Result<Stream> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let id = self.inner.next_id.fetch_add(2, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.inner.streams.lock().unwrap().insert(id, tx);
        self.inner.send(id, OPEN, &[])?;
        Ok(Stream::new(id, self.inner.clone(), rx))
    }

    /// Waits for the next stream the other side opens; `None` once the connection is gone.
    pub fn accept(&self) -> Option<Stream> {
        self.incoming.lock().unwrap().recv().ok()
    }

    /// A round trip to the other side.
    pub fn ping(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.inner.pongs.lock().unwrap().push(tx);
        if self.is_closed() {
            return Err(Error::Closed);
        }
        self.inner.send(0, PING, &[])?;
        rx.recv_timeout(Duration::from_secs(10)).map_err(|_| Error::Closed)
    }
}

fn read_loop(inner: &Arc<Inner>, mut reader: Box<dyn Read + Send>, incoming: Sender<Stream>) -> Result<()> {
    let mut plain = vec![0; 65535];
    loop {
        let sealed = read_record(&mut *reader)?;
        let n = inner.transport.lock().unwrap().read_message(&sealed, &mut plain)?;
        if n < 5 {
            return Err(Error::Protocol("short packet"));
        }
        let id = u32::from_le_bytes(plain[..4].try_into().unwrap());
        let data = &plain[5..n];
        match plain[4] {
            OPEN => {
                // the other side's ids have the other parity
                if id == 0 || id % 2 == inner.next_id.load(Ordering::SeqCst) % 2 {
                    return Err(Error::Protocol("bad stream id"));
                }
                let (tx, rx) = mpsc::channel();
                inner.streams.lock().unwrap().insert(id, tx);
                // nobody accepting is fine: the stream is dropped and so closed
                drop(incoming.send(Stream::new(id, inner.clone(), rx)));
            }
            DATA => {
                if let Some(tx) = inner.streams.lock().unwrap().get(&id) {
                    drop(tx.send(data.to_vec()));
                }
            }
            FIN => {
                inner.streams.lock().unwrap().remove(&id);
            }
            PING => inner.send(0, PONG, &[])?,
            PONG => {
                let mut pongs = inner.pongs.lock().unwrap();
                if !pongs.is_empty() {
                    let _ = pongs.remove(0).send(());
                }
            }
            _ => {} // a newer peer
        }
    }
}

/// One two-way byte stream. Dropping it ends our direction.
pub struct Stream {
    id: u32,
    inner: Arc<Inner>,
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
    finished: bool,
    timeout: Option<Duration>,
}

impl Stream {
    fn new(id: u32, inner: Arc<Inner>, rx: Receiver<Vec<u8>>) -> Self {
        Stream { id, inner, rx, buf: Vec::new(), pos: 0, finished: false, timeout: None }
    }

    /// How long a read waits for the other side before it fails.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// Tells the other side we will send no more; we can still read its answer.
    pub fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            self.finished = true;
            self.inner.send(self.id, FIN, &[])?;
        }
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            let next = match self.timeout {
                Some(t) => self.rx.recv_timeout(t),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match next {
                Ok(b) => (self.buf, self.pos) = (b, 0),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
                Err(RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for Stream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.finished || self.inner.closed.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let n = data.len().min(CHUNK);
        self.inner.send(self.id, DATA, &data[..n])?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
