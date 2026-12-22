//! The messages of the services. Every stream carries one `Request` and gets one `Response`.

use serde::{Deserialize, Serialize};

/// Bumped when a message changes incompatibly; peers ignore services they do not know.
pub const PROTOCOL: u16 = 1;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Desktop,
    Phone,
    Tablet,
    Other,
}

/// What a device says about itself during the handshake (already encrypted and authenticated).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Hello {
    pub protocol: u16,
    pub name: String,
    pub kind: DeviceKind,
    /// The services it offers: "fs", later "apps", "window", "share", ...
    pub services: Vec<String>,
}

impl Hello {
    pub fn new(name: &str, kind: DeviceKind, services: &[&str]) -> Self {
        Hello { protocol: PROTOCOL, name: name.into(), kind, services: services.iter().map(|s| s.to_string()).collect() }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Seconds since the Unix epoch (0 when unknown).
    pub mtime: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum FsError {
    NotFound,
    Denied,
    NotDir,
    IsDir,
    Invalid,
    Io(String),
    /// The device does not let its files be changed.
    ReadOnly,
    Exists,
    NotEmpty,
    NoSpace,
    /// A rename between two storages: the file has to be copied instead.
    CrossDevice,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FsRequest {
    List { path: String },
    Stat { path: String },
    Read { path: String, offset: u64, len: u32 },
    /// A small JPEG of a photo or video, made by the device that has it. Answered with `Data`.
    Thumb { path: String, size: u32 },
    /// Room on the storage that holds `path`. Answered with `Space`.
    Space { path: String },
    /// Answered with `Done`.
    Change(FsChange),
}

/// Everything that alters a device's files, in one type: the owner has one place to say no.
#[derive(Serialize, Deserialize, Debug)]
pub enum FsChange {
    /// A new empty file; an existing one is emptied unless `exclusive`.
    Create { path: String, exclusive: bool },
    /// Bytes into an existing file.
    Write { path: String, offset: u64, bytes: Vec<u8> },
    SetLen { path: String, len: u64 },
    SetMtime { path: String, mtime: i64 },
    Mkdir { path: String },
    Rename { from: String, to: String, replace: bool },
    /// A file, or with `dir` an empty folder.
    Remove { path: String, dir: bool },
}

impl FsChange {
    /// Everything the change touches.
    pub fn paths(&self) -> Vec<&str> {
        match self {
            FsChange::Create { path, .. }
            | FsChange::Write { path, .. }
            | FsChange::SetLen { path, .. }
            | FsChange::SetMtime { path, .. }
            | FsChange::Mkdir { path }
            | FsChange::Remove { path, .. } => vec![path],
            FsChange::Rename { from, to, .. } => vec![from, to],
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FsResponse {
    List(Vec<Entry>),
    Stat(Entry),
    Data { bytes: Vec<u8>, eof: bool },
    Error(FsError),
    Space { total: u64, free: u64 },
    Done,
}

/// A program of the device that can be started.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct App {
    pub package: String,
    pub label: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum AppsRequest {
    List,
    /// The program's icon as PNG.
    Icon { package: String },
}

#[derive(Serialize, Deserialize, Debug)]
pub enum AppsResponse {
    List(Vec<App>),
    Icon(Vec<u8>),
    Missing,
}

/// A notification of the device: a call or a message, mostly.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Notice {
    pub key: String,
    pub package: String,
    pub app: String,
    pub title: String,
    pub text: String,
    pub call: bool,
    /// its buttons: the number to press, and the label
    pub actions: Vec<(u16, String)>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum NoticeEvent {
    Posted(Notice),
    Removed(String),
    Alive,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum NoticeRequest {
    Watch,
    Press { key: String, action: u16 },
}

#[derive(Serialize, Deserialize, Debug)]
pub enum WebRequest {
    Watch,
    /// The browsers' sync message (see `web/core`).
    Exchange(Vec<u8>),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum WebEvent {
    Changed,
    Alive,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum WebResponse {
    Event(WebEvent),
    Exchange(Vec<u8>),
    /// The device's owner has the browser sync switched off.
    Off,
}

/// Where the device is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Fix {
    pub lat: f64,
    pub lon: f64,
    /// radius of the doubt, metres
    pub acc: f64,
    /// seconds since the epoch, by the device's clock
    pub at: u64,
}

/// What the satellite receiver hears, for telling jamming and spoofing: jamming drowns the signals (few satellites,
/// weak), spoofing makes them all alike and strong, and often shifts the time.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Sky {
    /// satellites heard
    pub seen: u16,
    /// satellites used in the fix
    pub used: u16,
    /// mean carrier-to-noise density of the used ones, dB-Hz (open sky ~35-45, jammed < 20)
    pub cn0: f32,
    /// how much they differ (standard deviation, dB): real skies 3-8, one fake transmitter ~1
    pub spread: f32,
}

/// Everything the device knows about where it is, each source apart, so the receiver can judge them.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Report {
    /// from the satellites
    pub gnss: Option<Fix>,
    /// from Wi-Fi networks and cell towers (does not depend on the satellites)
    pub network: Option<Fix>,
    pub sky: Option<Sky>,
    /// the satellite fix's time minus the device's network clock, seconds (spoofers often shift it)
    pub skew: Option<f32>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum LocationEvent {
    Fix(Fix),
    Alive,
    /// (newer devices) each source apart
    Report(Report),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum LocationRequest {
    Watch,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum LocationResponse {
    Event(LocationEvent),
    /// The device's owner has sharing the location switched off.
    Off,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Request {
    Fs(FsRequest),
    Apps(AppsRequest),
    Notices(NoticeRequest),
    Web(WebRequest),
    Location(LocationRequest),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Response {
    Fs(FsResponse),
    /// The service is not offered by this device.
    Unsupported,
    Apps(AppsResponse),
    Notice(NoticeEvent),
    Pressed(bool),
    Web(WebResponse),
    Location(LocationResponse),
}
