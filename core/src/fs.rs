//! The file service. A device offers a virtual root: named folders ("Photos", "Downloads", ...) mapped to real ones.
//! The other side only ever sees `/Name/...` paths and cannot leave those folders.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, UNIX_EPOCH},
};

use crate::{
    apps::AppsProvider,
    notices::NoticeProvider,
    location::LocationProvider,
    web::WebProvider,
    proto::{Entry, EntryKind, FsChange, FsError, FsRequest, FsResponse, Request, Response},
    wire::{read_msg, write_msg},
    Error, Result, Session,
};

/// The most one `Read` returns.
pub const MAX_READ: u32 = 1 << 20;
/// The most one `Write` carries.
pub const MAX_WRITE: u32 = 1 << 20;
const DOWNLOAD_CHUNK: u32 = 512 * 1024;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);

pub trait FsProvider: Send + Sync {
    fn list(&self, path: &str) -> std::result::Result<Vec<Entry>, FsError>;
    fn stat(&self, path: &str) -> std::result::Result<Entry, FsError>;
    /// Bytes from `offset`, and whether they reach the end of the file.
    fn read(&self, path: &str, offset: u64, len: u32) -> std::result::Result<(Vec<u8>, bool), FsError>;
    /// A JPEG preview about `size` pixels on its longer side, where the device can make one.
    fn thumb(&self, _path: &str, _size: u32) -> std::result::Result<Vec<u8>, FsError> {
        Err(FsError::Invalid)
    }
    /// Total and free bytes of the storage that holds `path`, where the device can tell.
    fn space(&self, _path: &str) -> std::result::Result<(u64, u64), FsError> {
        Err(FsError::Invalid)
    }
    fn change(&self, _change: FsChange) -> std::result::Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
}

/// Real folders of this machine under a virtual root.
#[derive(Default)]
pub struct LocalFs {
    roots: Vec<(String, PathBuf)>,
    writable: bool,
}

enum Resolved {
    Root,
    Real(String, PathBuf),
}

fn io_error(e: io::Error) -> FsError {
    match e.kind() {
        io::ErrorKind::NotFound => FsError::NotFound,
        io::ErrorKind::PermissionDenied => FsError::Denied,
        io::ErrorKind::NotADirectory => FsError::NotDir,
        io::ErrorKind::IsADirectory => FsError::IsDir,
        io::ErrorKind::AlreadyExists => FsError::Exists,
        io::ErrorKind::DirectoryNotEmpty => FsError::NotEmpty,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => FsError::NoSpace,
        io::ErrorKind::CrossesDevices => FsError::CrossDevice,
        io::ErrorKind::ReadOnlyFilesystem => FsError::ReadOnly,
        _ => FsError::Io(e.kind().to_string()),
    }
}

fn entry(name: String, meta: &fs::Metadata) -> Entry {
    let kind = if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    Entry { name, kind, size: if meta.is_file() { meta.len() } else { 0 }, mtime }
}

impl LocalFs {
    pub fn new() -> Self {
        Self::default()
    }

    /// The real file behind a virtual path, checked like every other access.
    pub fn real_path(&self, path: &str) -> std::result::Result<PathBuf, FsError> {
        match self.resolve(path)? {
            Resolved::Root => Err(FsError::IsDir),
            Resolved::Real(_, p) => Ok(p),
        }
    }

    pub fn root(mut self, name: &str, path: impl Into<PathBuf>) -> Self {
        self.roots.push((name.into(), path.into()));
        self
    }

    /// Lets the other side change what is in the shared folders (never the folders themselves).
    pub fn writable(mut self) -> Self {
        self.writable = true;
        self
    }

    /// The real place of something that is to be changed, which need not exist yet. Its folder is checked like every
    /// other access; the last name is taken as it is, so a symbolic link there is itself the target.
    fn place(&self, path: &str) -> std::result::Result<PathBuf, FsError> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        let Some((name, folder)) = parts.split_last() else { return Err(FsError::Denied) };
        if folder.is_empty() {
            return Err(FsError::Denied);
        }
        if *name == ".." || name.contains(['\0', '\\']) {
            return Err(FsError::Invalid);
        }
        let Resolved::Real(_, dir) = self.resolve(&folder.join("/"))? else { return Err(FsError::Denied) };
        if !fs::metadata(&dir).map_err(io_error)?.is_dir() {
            return Err(FsError::NotDir);
        }
        Ok(dir.join(name))
    }

    /// An existing ordinary file, open for writing. Links are not followed: they may lead out of the shared folder.
    fn open_to_write(&self, path: &str) -> std::result::Result<fs::File, FsError> {
        let real = self.place(path)?;
        ordinary(&real)?;
        fs::OpenOptions::new().write(true).open(real).map_err(io_error)
    }

    fn resolve(&self, path: &str) -> std::result::Result<Resolved, FsError> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        if parts.iter().any(|p| *p == ".." || p.contains(['\0', '\\'])) {
            return Err(FsError::Invalid);
        }
        let Some((first, rest)) = parts.split_first() else { return Ok(Resolved::Root) };
        let (_, base) = self.roots.iter().find(|(n, _)| n == first).ok_or(FsError::NotFound)?;
        let base = base.canonicalize().map_err(io_error)?;
        let mut real = base.clone();
        real.extend(rest);
        // a symbolic link must not lead out of the shared folder
        let real = real.canonicalize().map_err(io_error)?;
        if !real.starts_with(&base) {
            return Err(FsError::Denied);
        }
        Ok(Resolved::Real(parts.last().unwrap().to_string(), real))
    }
}

fn ordinary(real: &Path) -> std::result::Result<(), FsError> {
    let meta = fs::symlink_metadata(real).map_err(io_error)?;
    if meta.is_file() {
        Ok(())
    } else if meta.is_dir() {
        Err(FsError::IsDir)
    } else {
        Err(FsError::Denied)
    }
}

impl FsProvider for LocalFs {
    fn list(&self, path: &str) -> std::result::Result<Vec<Entry>, FsError> {
        match self.resolve(path)? {
            // folders that do not exist on this device are not offered
            Resolved::Root => Ok(self.roots.iter().filter_map(|(n, p)| Some(entry(n.clone(), &fs::metadata(p).ok()?))).collect()),
            Resolved::Real(_, dir) => Ok(fs::read_dir(dir)
                .map_err(io_error)?
                .filter_map(|e| {
                    let e = e.ok()?;
                    let meta = fs::metadata(e.path()).or_else(|_| e.metadata()).ok()?;
                    // names that are not UTF-8 are skipped
                    Some(entry(e.file_name().into_string().ok()?, &meta))
                })
                .collect()),
        }
    }

    fn stat(&self, path: &str) -> std::result::Result<Entry, FsError> {
        match self.resolve(path)? {
            Resolved::Root => Ok(Entry { name: String::new(), kind: EntryKind::Dir, size: 0, mtime: 0 }),
            Resolved::Real(name, p) => Ok(entry(name, &fs::metadata(p).map_err(io_error)?)),
        }
    }

    fn read(&self, path: &str, offset: u64, len: u32) -> std::result::Result<(Vec<u8>, bool), FsError> {
        let Resolved::Real(_, p) = self.resolve(path)? else { return Err(FsError::IsDir) };
        // checked before opening: opening a FIFO would hang
        let meta = fs::metadata(&p).map_err(io_error)?;
        if !meta.is_file() {
            return Err(if meta.is_dir() { FsError::IsDir } else { FsError::Invalid });
        }
        let mut file = fs::File::open(p).map_err(io_error)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        let mut bytes = Vec::new();
        file.take(len.min(MAX_READ) as u64).read_to_end(&mut bytes).map_err(io_error)?;
        let eof = offset.saturating_add(bytes.len() as u64) >= meta.len();
        Ok((bytes, eof))
    }

    fn change(&self, change: FsChange) -> std::result::Result<(), FsError> {
        if !self.writable {
            return Err(FsError::ReadOnly);
        }
        match change {
            FsChange::Create { path, exclusive } => {
                let real = self.place(&path)?;
                match ordinary(&real) {
                    Ok(()) if exclusive => return Err(FsError::Exists),
                    Ok(()) | Err(FsError::NotFound) => {}
                    Err(e) => return Err(e),
                }
                // `create_new` also refuses a link that appeared meanwhile
                let mut options = fs::OpenOptions::new();
                options.write(true);
                if fs::symlink_metadata(&real).is_ok() {
                    options.truncate(true);
                } else {
                    options.create_new(true);
                }
                options.open(real).map_err(io_error)?;
            }
            FsChange::Write { path, offset, bytes } => {
                if bytes.len() > MAX_WRITE as usize || offset.checked_add(bytes.len() as u64).is_none() {
                    return Err(FsError::Invalid);
                }
                let mut file = self.open_to_write(&path)?;
                file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                file.write_all(&bytes).map_err(io_error)?;
            }
            FsChange::SetLen { path, len } => self.open_to_write(&path)?.set_len(len).map_err(io_error)?,
            FsChange::SetMtime { path, mtime } => {
                let time = UNIX_EPOCH + Duration::from_secs(mtime.max(0) as u64);
                self.open_to_write(&path)?.set_modified(time).map_err(io_error)?;
            }
            FsChange::Mkdir { path } => fs::create_dir(self.place(&path)?).map_err(io_error)?,
            FsChange::Rename { from, to, replace } => {
                let (from, to) = (self.place(&from)?, self.place(&to)?);
                if !replace && fs::symlink_metadata(&to).is_ok() {
                    return Err(FsError::Exists);
                }
                fs::rename(from, to).map_err(io_error)?;
            }
            FsChange::Remove { path, dir } => {
                let real = self.place(&path)?;
                if dir {
                    // only an empty folder: whoever removes a tree removes it file by file
                    fs::remove_dir(real).map_err(io_error)?;
                } else {
                    fs::remove_file(real).map_err(io_error)?;
                }
            }
        }
        Ok(())
    }
}

fn answer(provider: &dyn FsProvider, request: FsRequest) -> FsResponse {
    let result = match request {
        FsRequest::List { path } => provider.list(&path).map(FsResponse::List),
        FsRequest::Stat { path } => provider.stat(&path).map(FsResponse::Stat),
        FsRequest::Read { path, offset, len } => {
            provider.read(&path, offset, len).map(|(bytes, eof)| FsResponse::Data { bytes, eof })
        }
        FsRequest::Thumb { path, size } => provider.thumb(&path, size.clamp(32, 1024)).and_then(|bytes| {
            if bytes.len() > MAX_READ as usize {
                return Err(FsError::Invalid);
            }
            Ok(FsResponse::Data { bytes, eof: true })
        }),
        FsRequest::Space { path } => provider.space(&path).map(|(total, free)| FsResponse::Space { total, free }),
        FsRequest::Change(change) => provider.change(change).map(|()| FsResponse::Done),
    };
    result.unwrap_or_else(FsResponse::Error)
}

/// Answers the other side's requests until the connection ends. Without a provider the file service is off.
pub fn serve(session: &Session, provider: Option<Arc<dyn FsProvider>>) {
    serve_all(session, Services { fs: provider, ..Services::default() })
}

/// What this device offers on a connection.
#[derive(Clone, Default)]
pub struct Services {
    pub fs: Option<Arc<dyn FsProvider>>,
    pub apps: Option<Arc<dyn AppsProvider>>,
    pub notices: Option<Arc<dyn NoticeProvider>>,
    pub web: Option<Arc<dyn WebProvider>>,
    pub location: Option<Arc<dyn LocationProvider>>,
}

pub fn serve_all(session: &Session, services: Services) {
    while let Some(mut stream) = session.accept() {
        let services = services.clone();
        thread::spawn(move || -> Result<()> {
            let response = match read_msg(&mut stream)? {
                Request::Fs(request) => match &services.fs {
                    Some(p) => Response::Fs(answer(&**p, request)),
                    None => Response::Unsupported,
                },
                Request::Notices(request) => match &services.notices {
                    Some(p) => return crate::notices::serve(&**p, request, &mut stream),
                    None => Response::Unsupported,
                },
                Request::Apps(request) => match &services.apps {
                    Some(p) => Response::Apps(crate::apps::answer(&**p, request)),
                    None => Response::Unsupported,
                },
                Request::Web(request) => match &services.web {
                    Some(p) => return crate::web::serve(&**p, request, &mut stream),
                    None => Response::Unsupported,
                },
                Request::Location(request) => match &services.location {
                    Some(p) => return crate::location::serve(&**p, request, &mut stream),
                    None => Response::Unsupported,
                },
            };
            write_msg(&mut stream, &response)
        });
    }
}

/// The other device's files.
#[derive(Clone)]
pub struct FsClient {
    session: Session,
}

impl FsClient {
    pub fn new(session: Session) -> Self {
        FsClient { session }
    }

    fn call(&self, request: FsRequest) -> Result<FsResponse> {
        let mut stream = self.session.open()?;
        stream.set_timeout(Some(ANSWER_TIMEOUT));
        write_msg(&mut stream, &Request::Fs(request))?;
        match read_msg(&mut stream)? {
            Response::Fs(FsResponse::Error(e)) => Err(e.into()),
            Response::Fs(r) => Ok(r),
            _ => Err(Error::Protocol("the device does not share files")),
        }
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>> {
        match self.call(FsRequest::List { path: path.into() })? {
            FsResponse::List(l) => Ok(l),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    pub fn stat(&self, path: &str) -> Result<Entry> {
        match self.call(FsRequest::Stat { path: path.into() })? {
            FsResponse::Stat(e) => Ok(e),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    pub fn read(&self, path: &str, offset: u64, len: u32) -> Result<(Vec<u8>, bool)> {
        match self.call(FsRequest::Read { path: path.into(), offset, len })? {
            FsResponse::Data { bytes, eof } => Ok((bytes, eof)),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    pub fn thumb(&self, path: &str, size: u32) -> Result<Vec<u8>> {
        match self.call(FsRequest::Thumb { path: path.into(), size })? {
            FsResponse::Data { bytes, .. } => Ok(bytes),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    pub fn space(&self, path: &str) -> Result<(u64, u64)> {
        match self.call(FsRequest::Space { path: path.into() })? {
            FsResponse::Space { total, free } => Ok((total, free)),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    pub fn change(&self, change: FsChange) -> Result<()> {
        match self.call(FsRequest::Change(change))? {
            FsResponse::Done => Ok(()),
            _ => Err(Error::Protocol("unexpected answer")),
        }
    }

    /// Copies a whole file into `out`; returns its length.
    pub fn download(&self, path: &str, out: &mut impl Write) -> Result<u64> {
        let mut offset = 0;
        loop {
            let (bytes, eof) = self.read(path, offset, DOWNLOAD_CHUNK)?;
            out.write_all(&bytes)?;
            offset += bytes.len() as u64;
            if eof {
                return Ok(offset);
            }
            if bytes.is_empty() {
                return Err(Error::Protocol("the file stopped short"));
            }
        }
    }
}
