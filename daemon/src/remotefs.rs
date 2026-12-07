//! A device's files as a FUSE file system. The connection behind it can be swapped, so a short drop does not unmount
//! the folder. Every call that may wait for the network runs on a thread of its own. Whether anything may be changed
//! is the device's decision: the mount always asks, and reports "read-only file system" when the answer is no.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow,
};
use link_core::{
    fs::{FsClient, MAX_READ, MAX_WRITE},
    proto::{Entry, EntryKind, FsChange, FsError},
    Error,
};

/// How long the kernel and we believe what the device said.
const TTL: Duration = Duration::from_secs(3);

type Errno = i32;

/// A hidden folder of the mount (not listed): `/.thumbs/<path>` is the device's preview of `<path>`.
const THUMBS: &str = "/.thumbs";
const THUMB_SIZE: u32 = 512;
/// Previews kept in memory.
const THUMB_ROOM: usize = 48 << 20;
/// How long the device's free room is believed.
const SPACE_TTL: Duration = Duration::from_secs(10);
const BLOCK: u32 = 4096;

#[derive(Default)]
struct Thumbs {
    by_path: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    bytes: usize,
}

#[derive(Default)]
struct Inodes {
    /// by number - 1; `None` once the file was removed, so an old handle cannot reach a newer file of the same name
    paths: Vec<Option<String>>,
    numbers: HashMap<String, u64>,
}

impl Inodes {
    fn number(&mut self, path: &str) -> u64 {
        if let Some(n) = self.numbers.get(path) {
            return *n;
        }
        self.paths.push(Some(path.into()));
        let n = self.paths.len() as u64;
        self.numbers.insert(path.into(), n);
        n
    }

    fn path(&self, n: u64) -> Option<String> {
        self.paths.get((n as usize).checked_sub(1)?)?.clone()
    }

    /// The numbers of `path` and of everything in it.
    fn under(&self, path: &str) -> Vec<(String, u64)> {
        self.numbers.iter().filter(|(p, _)| within(p, path)).map(|(p, n)| (p.clone(), *n)).collect()
    }

    fn removed(&mut self, path: &str) {
        for (p, n) in self.under(path) {
            self.numbers.remove(&p);
            self.paths[n as usize - 1] = None;
        }
    }

    fn renamed(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        self.removed(to);
        for (p, n) in self.under(from) {
            let new = format!("{to}{}", &p[from.len()..]);
            self.numbers.remove(&p);
            self.numbers.insert(new.clone(), n);
            self.paths[n as usize - 1] = Some(new);
        }
    }
}

fn within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The last piece read from an open file: the kernel asks in small pieces, the network is quicker with large ones.
#[derive(Default)]
struct Ahead {
    at: u64,
    bytes: Vec<u8>,
    eof: bool,
}

/// Written but not yet sent: the kernel writes in small pieces, which are joined into large ones.
#[derive(Default)]
struct Pending {
    at: u64,
    bytes: Vec<u8>,
    /// a piece did not arrive: the file stays broken, and closing it says so
    failed: Option<Errno>,
}

#[derive(Default)]
struct Open {
    ino: u64,
    ahead: Mutex<Ahead>,
    pending: Mutex<Pending>,
}

#[derive(Default)]
pub struct Shared {
    client: Mutex<Option<FsClient>>,
    inodes: Mutex<Inodes>,
    lists: Mutex<HashMap<String, (Instant, Arc<Vec<Entry>>)>>,
    files: Mutex<HashMap<u64, Arc<Open>>>,
    next_file: AtomicU64,
    thumbs: Mutex<Thumbs>,
    /// counts the changes, so a listing asked for before one is not kept after it
    changes: AtomicU64,
    space: Mutex<Option<(Instant, u64, u64)>>,
}

fn errno(e: Error) -> Errno {
    match e {
        Error::Fs(FsError::NotFound) => libc::ENOENT,
        Error::Fs(FsError::Denied) => libc::EACCES,
        Error::Fs(FsError::NotDir) => libc::ENOTDIR,
        Error::Fs(FsError::IsDir) => libc::EISDIR,
        Error::Fs(FsError::Invalid) => libc::EINVAL,
        Error::Fs(FsError::ReadOnly) => libc::EROFS,
        Error::Fs(FsError::Exists) => libc::EEXIST,
        Error::Fs(FsError::NotEmpty) => libc::ENOTEMPTY,
        Error::Fs(FsError::NoSpace) => libc::ENOSPC,
        Error::Fs(FsError::CrossDevice) => libc::EXDEV,
        _ => libc::EIO,
    }
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

impl Shared {
    pub fn new() -> Arc<Self> {
        let shared = Shared::default();
        shared.inodes.lock().unwrap().number("/");
        Arc::new(shared)
    }

    pub fn connect(&self, client: Option<FsClient>) {
        *self.client.lock().unwrap() = client;
        self.lists.lock().unwrap().clear();
    }

    fn client(&self) -> Result<FsClient, Errno> {
        self.client.lock().unwrap().clone().ok_or(libc::ENOTCONN)
    }

    fn path(&self, ino: u64) -> Result<String, Errno> {
        self.inodes.lock().unwrap().path(ino).ok_or(libc::ENOENT)
    }

    fn cached(&self, dir: &str) -> Option<Arc<Vec<Entry>>> {
        self.lists.lock().unwrap().get(dir).filter(|(at, _)| at.elapsed() < TTL).map(|(_, l)| l.clone())
    }

    fn list(&self, dir: &str) -> Result<Arc<Vec<Entry>>, Errno> {
        if let Some(l) = self.cached(dir) {
            return Ok(l);
        }
        let before = self.changes.load(Ordering::SeqCst);
        let list = Arc::new(self.client()?.list(dir).map_err(errno)?);
        let mut lists = self.lists.lock().unwrap();
        if self.changes.load(Ordering::SeqCst) == before {
            lists.insert(dir.into(), (Instant::now(), list.clone()));
        }
        drop(lists);
        Ok(list)
    }

    fn thumb(&self, of: &str) -> Result<Arc<Vec<u8>>, Errno> {
        if let Some(t) = self.thumbs.lock().unwrap().by_path.get(of) {
            return Ok(t.clone());
        }
        let made = Arc::new(self.client()?.thumb(of, THUMB_SIZE).map_err(errno)?);
        let mut t = self.thumbs.lock().unwrap();
        if t.by_path.insert(of.into(), made.clone()).is_none() {
            t.bytes += made.len();
            t.order.push_back(of.into());
        }
        while t.bytes > THUMB_ROOM {
            let Some(old) = t.order.pop_front() else { break };
            if let Some(gone) = t.by_path.remove(&old) {
                t.bytes -= gone.len();
            }
        }
        Ok(made)
    }

    fn entry(&self, path: &str) -> Result<Entry, Errno> {
        if let Some(of) = path.strip_prefix(THUMBS) {
            if of.is_empty() {
                return Ok(Entry { name: ".thumbs".into(), kind: EntryKind::Dir, size: 0, mtime: 0 });
            }
            if of.starts_with('/') {
                let mut e = self.entry(of)?;
                // the kernel wants the size before the first read, so the preview is made now
                if e.kind == EntryKind::File {
                    e.size = self.thumb(of)?.len() as u64;
                }
                return Ok(e);
            }
        }
        if path != "/" {
            let (dir, name) = path.rsplit_once('/').ok_or(libc::ENOENT)?;
            let dir = if dir.is_empty() { "/" } else { dir };
            // a folder just listed answers for its entries without another round trip
            if let Some(l) = self.cached(dir) {
                return l.iter().find(|e| e.name == name).cloned().ok_or(libc::ENOENT);
            }
        }
        self.client()?.stat(path).map_err(errno)
    }

    fn attr(&self, ino: u64, e: &Entry) -> FileAttr {
        let time = UNIX_EPOCH + Duration::from_secs(e.mtime.max(0) as u64);
        let dir = e.kind == EntryKind::Dir;
        FileAttr {
            ino,
            size: e.size,
            blocks: e.size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: SystemTime::UNIX_EPOCH,
            kind: if dir { FileType::Directory } else { FileType::RegularFile },
            perm: if dir { 0o700 } else { 0o600 },
            nlink: if dir { 2 } else { 1 },
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: MAX_WRITE,
            flags: 0,
        }
    }

    fn read(&self, path: &str, ahead: &Mutex<Ahead>, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        if let Some(of) = path.strip_prefix(THUMBS).filter(|of| of.starts_with('/')) {
            let t = self.thumb(of)?;
            let from = t.len().min(offset as usize);
            return Ok(t[from..t.len().min(from + size as usize)].to_vec());
        }
        let mut a = ahead.lock().unwrap();
        let end = a.at + a.bytes.len() as u64;
        let have = offset >= a.at && offset <= end && (offset + size as u64 <= end || a.eof);
        if !have {
            // reading on from where the last piece ended: fetch a large one
            let want = if offset > 0 && offset >= a.at && offset <= end { MAX_READ } else { size.max(128 * 1024) };
            let (bytes, eof) = self.client()?.read(path, offset, want).map_err(errno)?;
            *a = Ahead { at: offset, bytes, eof };
        }
        let from = (offset - a.at) as usize;
        let to = a.bytes.len().min(from + size as usize);
        Ok(a.bytes[from.min(to)..to].to_vec())
    }

    /// `path` is not what we remember any more.
    fn changed(&self, path: &str) {
        let parent = match path.rsplit_once('/') {
            Some(("", _)) | None => "/",
            Some((p, _)) => p,
        };
        let mut lists = self.lists.lock().unwrap();
        self.changes.fetch_add(1, Ordering::SeqCst);
        lists.retain(|dir, _| dir != parent && !within(dir, path));
        drop(lists);
        let mut t = self.thumbs.lock().unwrap();
        let t = &mut *t;
        t.by_path.retain(|p, made| {
            let keep = !within(p, path);
            if !keep {
                t.bytes -= made.len();
            }
            keep
        });
        t.order.retain(|p| !within(p, path));
        *self.space.lock().unwrap() = None;
    }

    fn change(&self, path: &str, change: FsChange) -> Result<(), Errno> {
        let done = self.client()?.change(change).map_err(errno);
        // also after a failure: it may have got half way
        self.changed(path);
        done
    }

    fn send(&self, ino: u64, pending: &mut Pending) -> Result<(), Errno> {
        if pending.failed.is_none() && !pending.bytes.is_empty() {
            let bytes = std::mem::take(&mut pending.bytes);
            let sent = self.path(ino).and_then(|path| self.change(&path.clone(), FsChange::Write { path, offset: pending.at, bytes }));
            pending.failed = sent.err();
        }
        pending.failed.map_or(Ok(()), Err)
    }

    /// Sends what any open handle of a file still holds, so the device is up to date before it is asked.
    fn settle(&self, ino: u64) {
        let open: Vec<_> = self.files.lock().unwrap().values().filter(|o| o.ino == ino).cloned().collect();
        for o in open {
            // a failure is kept for the handle that wrote, to report when it closes
            let _ = self.send(ino, &mut o.pending.lock().unwrap());
            *o.ahead.lock().unwrap() = Ahead::default();
        }
    }

    fn settle_under(&self, path: &str) {
        let inos = self.inodes.lock().unwrap().under(path);
        inos.into_iter().for_each(|(_, ino)| self.settle(ino));
    }

    fn write(&self, open: &Open, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let mut p = open.pending.lock().unwrap();
        if let Some(e) = p.failed {
            return Err(e);
        }
        if !p.bytes.is_empty() && (offset != p.at + p.bytes.len() as u64 || p.bytes.len() + data.len() > MAX_WRITE as usize) {
            self.send(open.ino, &mut p)?;
        }
        if p.bytes.is_empty() {
            p.at = offset;
        }
        p.bytes.extend_from_slice(data);
        if p.bytes.len() >= MAX_WRITE as usize {
            self.send(open.ino, &mut p)?;
        }
        Ok(())
    }

    fn add_open(&self, ino: u64) -> u64 {
        let fh = self.next_file.fetch_add(1, Ordering::SeqCst) + 1;
        self.files.lock().unwrap().insert(fh, Arc::new(Open { ino, ..Open::default() }));
        fh
    }

    fn open_file(&self, fh: u64) -> Result<Arc<Open>, Errno> {
        self.files.lock().unwrap().get(&fh).cloned().ok_or(libc::EBADF)
    }

    /// The path of `name` in folder `parent`, for something that is to be changed.
    fn target(&self, parent: u64, name: Option<String>) -> Result<String, Errno> {
        let path = join(&self.path(parent)?, &name.ok_or(libc::EINVAL)?);
        if within(&path, THUMBS) {
            return Err(libc::EROFS);
        }
        Ok(path)
    }

    fn make_dir(&self, path: &str) -> Result<FileAttr, Errno> {
        self.change(path, FsChange::Mkdir { path: path.into() })?;
        self.fresh(path, EntryKind::Dir)
    }

    fn make_file(&self, path: &str, exclusive: bool) -> Result<FileAttr, Errno> {
        self.settle_under(path);
        self.change(path, FsChange::Create { path: path.into(), exclusive })?;
        self.fresh(path, EntryKind::File)
    }

    fn fresh(&self, path: &str, kind: EntryKind) -> Result<FileAttr, Errno> {
        let ino = self.inodes.lock().unwrap().number(path);
        Ok(self.attr(ino, &Entry { name: String::new(), kind, size: 0, mtime: now() }))
    }

    fn remove(&self, path: &str, dir: bool) -> Result<(), Errno> {
        self.settle_under(path);
        self.change(path, FsChange::Remove { path: path.into(), dir })?;
        self.inodes.lock().unwrap().removed(path);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Errno> {
        self.settle_under(from);
        self.settle_under(to);
        let done = self.change(from, FsChange::Rename { from: from.into(), to: to.into(), replace });
        self.changed(to);
        done?;
        self.inodes.lock().unwrap().renamed(from, to);
        Ok(())
    }

    fn set(&self, ino: u64, size: Option<u64>, mtime: Option<i64>) -> Result<FileAttr, Errno> {
        let path = self.path(ino)?;
        if size.is_some() || mtime.is_some() {
            if within(&path, THUMBS) {
                return Err(libc::EROFS);
            }
            self.settle(ino);
        }
        if let Some(len) = size {
            self.change(&path, FsChange::SetLen { path: path.clone(), len })?;
        }
        if let Some(mtime) = mtime {
            match self.change(&path, FsChange::SetMtime { path: path.clone(), mtime }) {
                Err(libc::EROFS) => return Err(libc::EROFS),
                // folders and some storages keep their own times; a copy must not fail over that
                _ => {}
            }
        }
        Ok(self.attr(ino, &self.entry(&path)?))
    }

    /// Total and free bytes. A device that cannot tell is taken to have plenty: it will say when it is full.
    fn space(&self) -> (u64, u64) {
        if let Some((_, total, free)) = self.space.lock().unwrap().filter(|(at, ..)| at.elapsed() < SPACE_TTL) {
            return (total, free);
        }
        match self.client().ok().and_then(|c| c.space("/").ok()) {
            Some((total, free)) => {
                *self.space.lock().unwrap() = Some((Instant::now(), total, free));
                (total, free)
            }
            None => (1 << 40, 1 << 40),
        }
    }
}

fn now() -> i64 {
    seconds(SystemTime::now())
}

fn seconds(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn utf8(name: &OsStr) -> Option<String> {
    name.to_str().map(str::to_string)
}

pub struct RemoteFs(pub Arc<Shared>);

impl RemoteFs {
    fn run(&self, job: impl FnOnce(Arc<Shared>) + Send + 'static) {
        let shared = self.0.clone();
        thread::spawn(move || job(shared));
    }
}

impl Filesystem for RemoteFs {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), i32> {
        // the kernel may refuse and keep its own smaller pieces; they are joined either way
        let _ = config.set_max_write(MAX_WRITE);
        Ok(())
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_str().map(str::to_string);
        self.run(move |s| {
            let found = (|| {
                let path = join(&s.path(parent)?, &name.ok_or(libc::ENOENT)?);
                let known = s.inodes.lock().unwrap().numbers.get(&path).copied();
                if let Some(ino) = known {
                    s.settle(ino);
                }
                let entry = s.entry(&path)?;
                let ino = s.inodes.lock().unwrap().number(&path);
                Ok::<_, Errno>(s.attr(ino, &entry))
            })();
            match found {
                Ok(attr) => reply.entry(&TTL, &attr, 0),
                Err(e) => reply.error(e),
            }
        });
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        self.run(move |s| {
            // the root answers at once, also while the device is away: file managers ask it often
            let found = if ino == 1 {
                Ok(s.attr(1, &Entry { name: String::new(), kind: EntryKind::Dir, size: 0, mtime: 0 }))
            } else {
                s.settle(ino);
                s.path(ino).and_then(|p| s.entry(&p)).map(|e| s.attr(ino, &e))
            };
            match found {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(e),
            }
        });
    }

    fn readdir(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        self.run(move |s| {
            let listed = s.path(ino).and_then(|p| Ok((s.list(&p)?, p)));
            let (list, dir) = match listed {
                Ok(l) => l,
                Err(e) => return reply.error(e),
            };
            let dots = [(ino, FileType::Directory, "."), (ino, FileType::Directory, "..")].map(|(i, k, n)| (i, k, n.to_string()));
            let entries = list.iter().map(|e| {
                let ino = s.inodes.lock().unwrap().number(&join(&dir, &e.name));
                let kind = if e.kind == EntryKind::Dir { FileType::Directory } else { FileType::RegularFile };
                (ino, kind, e.name.clone())
            });
            for (i, (ino, kind, name)) in dots.into_iter().chain(entries).enumerate().skip(offset.max(0) as usize) {
                if reply.add(ino, i as i64 + 1, kind, name) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if flags & libc::O_ACCMODE == libc::O_RDONLY {
            return reply.opened(self.0.add_open(ino), 0);
        }
        self.run(move |s| {
            // writing nothing: the device says now, not at the first piece, whether this file may be written
            let allowed = s.path(ino).and_then(|path| {
                if within(&path, THUMBS) {
                    return Err(libc::EROFS);
                }
                s.client()?.change(FsChange::Write { path, offset: 0, bytes: Vec::new() }).map_err(errno)
            });
            match allowed {
                Ok(()) => reply.opened(s.add_open(ino), 0),
                Err(e) => reply.error(e),
            }
        });
    }

    fn create(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, flags: i32, reply: ReplyCreate) {
        let name = utf8(name);
        self.run(move |s| match s.target(parent, name).and_then(|p| s.make_file(&p, flags & libc::O_EXCL != 0)) {
            Ok(attr) => reply.created(&TTL, &attr, 0, s.add_open(attr.ino), 0),
            Err(e) => reply.error(e),
        });
    }

    fn mknod(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, mode: u32, _umask: u32, _rdev: u32, reply: ReplyEntry) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(libc::EPERM);
        }
        let name = utf8(name);
        self.run(move |s| match s.target(parent, name).and_then(|p| s.make_file(&p, true)) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        });
    }

    fn mkdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let name = utf8(name);
        self.run(move |s| match s.target(parent, name).and_then(|p| s.make_dir(&p)) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        });
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = utf8(name);
        self.run(move |s| done(s.target(parent, name).and_then(|p| s.remove(&p, false)), reply));
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = utf8(name);
        self.run(move |s| done(s.target(parent, name).and_then(|p| s.remove(&p, true)), reply));
    }

    fn rename(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, new_parent: u64, new_name: &OsStr, flags: u32, reply: ReplyEmpty) {
        if flags & !libc::RENAME_NOREPLACE != 0 {
            return reply.error(libc::EINVAL);
        }
        let (name, new_name) = (utf8(name), utf8(new_name));
        self.run(move |s| {
            let renamed = (|| s.rename(&s.target(parent, name)?, &s.target(new_parent, new_name)?, flags & libc::RENAME_NOREPLACE == 0))();
            done(renamed, reply);
        });
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // owners and modes do not exist over there: accepted and forgotten, so that copying tools are content
        let mtime = mtime.map(|t| match t {
            TimeOrNow::SpecificTime(t) => seconds(t),
            TimeOrNow::Now => now(),
        });
        self.run(move |s| match s.set(ino, size, mtime) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        });
    }

    fn write(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, offset: i64, data: &[u8], _write_flags: u32, _flags: i32, _lock: Option<u64>, reply: ReplyWrite) {
        let data = data.to_vec();
        self.run(move |s| match s.open_file(fh).and_then(|o| s.write(&o, offset.max(0) as u64, &data)) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        });
    }

    fn flush(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _lock: u64, reply: ReplyEmpty) {
        self.run(move |s| done(s.open_file(fh).and_then(|o| s.send(o.ino, &mut o.pending.lock().unwrap())), reply));
    }

    fn fsync(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        self.run(move |s| done(s.open_file(fh).and_then(|o| s.send(o.ino, &mut o.pending.lock().unwrap())), reply));
    }

    fn read(&mut self, _req: &Request<'_>, ino: u64, fh: u64, offset: i64, size: u32, _flags: i32, _lock: Option<u64>, reply: ReplyData) {
        self.run(move |s| {
            let data = s.open_file(fh).and_then(|o| {
                let unsent = s.files.lock().unwrap().values().any(|x| x.ino == ino && x.pending.try_lock().map_or(true, |p| !p.bytes.is_empty()));
                if unsent {
                    s.settle(ino);
                }
                s.read(&s.path(ino)?, &o.ahead, offset.max(0) as u64, size)
            });
            match data {
                Ok(d) => reply.data(&d),
                Err(e) => reply.error(e),
            }
        });
    }

    fn release(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _flags: i32, _lock: Option<u64>, _flush: bool, reply: ReplyEmpty) {
        self.run(move |s| {
            if let Ok(o) = s.open_file(fh) {
                let _ = s.send(o.ino, &mut o.pending.lock().unwrap());
            }
            s.files.lock().unwrap().remove(&fh);
            reply.ok();
        });
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        self.run(move |s| {
            let (total, free) = s.space();
            let blocks = |b: u64| b / BLOCK as u64;
            reply.statfs(blocks(total), blocks(free), blocks(free), 1 << 20, 1 << 20, BLOCK, 255, BLOCK);
        });
    }
}

fn done(result: Result<(), Errno>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}
