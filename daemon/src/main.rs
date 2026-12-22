//! `memrium_link`: the desktop side of Memrium Link.
//!
//!   memrium_link [--usb]        runs the service (--usb: also reach a phone on the cable, through adb)
//!   memrium_link pair [--adb]   shows a pairing code (--adb: also opens it on the phone over the cable)
//!   memrium_link status         the paired and connected devices
//!   memrium_link forget <name>  unpairs a device and takes its programs out of the menus
//!
//! A phone's browser is synced with Memrium Web while that is switched on in both (`web.rs`).
//!
//! A connected device's files appear under `$XDG_RUNTIME_DIR/memrium-link/<name>`.

mod appmenu;
mod hands;
mod mic;
mod music;
mod codes;
mod notices;
mod remotefs;
mod rules;
mod screen;
mod sound;
mod tray;
mod twins;
mod location;
mod web;

use std::{
    collections::HashMap,
    error::Error,
    ffi::CStr,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use fuser::{BackgroundSession, MountOption};
use link_core::{
    discover,
    fs::FsClient,
    hex,
    proto::{DeviceKind, Hello},
    Endpoint, Identity, Invite, Session, TrustStore,
};
use qrcodegen::{QrCode, QrCodeEcc};

use remotefs::{RemoteFs, Shared};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A device that dropped keeps its folder this long, for the reconnect.
const GRACE: Duration = Duration::from_secs(45);
const PING: Duration = Duration::from_secs(20);

struct Mounted {
    name: String,
    path: PathBuf,
    shared: Arc<Shared>,
    session: Session,
    /// counts the connections, so an old one's end does not take down its successor
    generation: u64,
    _fuse: BackgroundSession,
}

type Mounts = Arc<Mutex<HashMap<[u8; 32], Mounted>>>;

fn runtime_dir() -> Result<PathBuf> {
    Ok(std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?.into())
}

fn state_dir() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?).join(".local/share"),
    };
    Ok(data.join("memrium/link"))
}

fn host_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "Computer".into())
}

/// The IPv4 addresses of the real network cards, then the loopback (which a phone on USB reaches through adb).
fn addresses(port: u16) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut list = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) == 0 {
            let mut i = list;
            while !i.is_null() {
                let a = &*i;
                i = a.ifa_next;
                let name = CStr::from_ptr(a.ifa_name).to_string_lossy();
                let up = a.ifa_flags & libc::IFF_UP as u32 != 0 && a.ifa_flags & libc::IFF_LOOPBACK as u32 == 0;
                let virt = ["docker", "veth", "virbr", "br-"].iter().any(|p| name.starts_with(p));
                if !up || virt || a.ifa_addr.is_null() || (*a.ifa_addr).sa_family != libc::AF_INET as u16 {
                    continue;
                }
                let sin = &*(a.ifa_addr as *const libc::sockaddr_in);
                out.push(format!("{}:{port}", std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))));
            }
            libc::freeifaddrs(list);
        }
    }
    out.push(format!("127.0.0.1:{port}"));
    out
}

fn folder_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c == '/' || c.is_control() { ' ' } else { c }).take(48).collect();
    let clean = clean.trim().trim_start_matches('.');
    if clean.is_empty() { "Phone".into() } else { clean.into() }
}

fn unmount(path: &Path) {
    // lazily: a program that still has a file open must not keep a dead folder around
    let _ = Command::new("fusermount3").args(["-u", "-z", "-q"]).arg(path).stderr(Stdio::null()).status();
    let _ = fs::remove_dir(path);
}

fn mount(base: &Path, name: &str, key: &[u8; 32], taken: &[PathBuf]) -> Result<(PathBuf, Arc<Shared>, BackgroundSession)> {
    let mut path = base.join(folder_name(name));
    if taken.contains(&path) {
        path = base.join(format!("{} {}", folder_name(name), hex::encode(&key[..2])));
    }
    unmount(&path);
    fs::create_dir_all(&path)?;
    let shared = Shared::new();
    let options = [
        MountOption::FSName("memrium-link".into()),
        MountOption::Subtype("memrium-link".into()),
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoExec,
    ];
    let fuse = fuser::spawn_mount2(RemoteFs(shared.clone()), &path, &options)?;
    Ok((path, shared, fuse))
}

fn connected(base: &Path, mounts: &Mounts, session: Session) -> Result<()> {
    let peer = session.peer().clone();
    eprintln!("connected: {}", peer.hello.name);
    if !peer.hello.services.iter().any(|s| s == "fs") {
        return Ok(());
    }
    let key = peer.key;
    let generation = {
        let mut m = mounts.lock().unwrap();
        if let Some(old) = m.get_mut(&key) {
            old.session.close();
            old.session = session.clone();
            old.generation += 1;
            old.shared.connect(Some(FsClient::new(session.clone())));
            old.generation
        } else {
            let taken: Vec<PathBuf> = m.values().map(|v| v.path.clone()).collect();
            let (path, shared, fuse) = mount(base, &peer.hello.name, &key, &taken)?;
            shared.connect(Some(FsClient::new(session.clone())));
            eprintln!("files of {} are in {}", peer.hello.name, path.display());
            m.insert(key, Mounted { name: peer.hello.name.clone(), path, shared, session: session.clone(), generation: 0, _fuse: fuse });
            0
        }
    };
    let pinger = session.clone();
    thread::spawn(move || {
        while pinger.ping().is_ok() {
            thread::sleep(PING);
        }
        pinger.close();
    });
    {
        let session = session.clone();
        thread::spawn(move || music::follow(&session));
    }
    if peer.hello.services.iter().any(|s| s == "apps") {
        let session = session.clone();
        thread::spawn(move || match appmenu::publish(&session) {
            Ok(n) => eprintln!("{n} programs of the phone are in the menus"),
            Err(e) => eprintln!("the phone's programs: {e}"),
        });
    }
    if peer.hello.services.iter().any(|s| s == "notices") {
        let session = session.clone();
        thread::spawn(move || {
            if let Err(e) = notices::follow(&session) {
                if !session.is_closed() {
                    eprintln!("the phone's notifications: {e}");
                }
            }
        });
    }
    if peer.hello.services.iter().any(|s| s == "web") {
        let session = session.clone();
        thread::spawn(move || {
            if let Err(e) = web::data_dir().and_then(|dir| web::follow(&session, &dir, web::tell)) {
                if !session.is_closed() {
                    eprintln!("the phone's browser: {e}");
                }
            }
        });
    }
    if peer.hello.services.iter().any(|s| s == "location") {
        let session = session.clone();
        thread::spawn(move || {
            if let Err(e) = location::follow(&session) {
                if !session.is_closed() {
                    eprintln!("the phone's location: {e}");
                }
            }
        });
    }
    // we offer no services of our own yet: returns when the connection ends
    link_core::fs::serve(&session, None);
    let current = |m: &HashMap<[u8; 32], Mounted>| m.get(&key).is_some_and(|v| v.generation == generation);
    {
        let m = mounts.lock().unwrap();
        if !current(&m) {
            return Ok(());
        }
        m[&key].shared.connect(None);
    }
    eprintln!("lost: {}", peer.hello.name);
    thread::sleep(GRACE);
    let mut m = mounts.lock().unwrap();
    if current(&m) {
        if let Some(gone) = m.remove(&key) {
            unmount(&gone.path);
        }
    }
    Ok(())
}

fn control(stream: UnixStream, endpoint: &Endpoint, mounts: &Mounts) -> Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let mut out = &stream;
    match line.trim() {
        "pair" => {
            let invite = endpoint.invite(addresses(discover::PORT), Duration::from_secs(600))?;
            writeln!(out, "{}", invite.to_uri())?;
        }
        "status" => {
            let mounts = mounts.lock().unwrap();
            for d in endpoint.trust().devices() {
                match mounts.get(&d.key) {
                    Some(m) if !m.session.is_closed() => writeln!(out, "{}: connected, {}", m.name, m.path.display())?,
                    _ => writeln!(out, "{}: away", d.name)?,
                }
            }
        }
        other if other.starts_with("forget ") => {
            let name = other["forget ".len()..].trim();
            let found = endpoint.trust().devices().iter().find(|d| d.name == name).map(|d| d.key);
            match found {
                Some(key) => {
                    endpoint.trust().forget(&key)?;
                    if let Some(m) = mounts.lock().unwrap().remove(&key) {
                        m.session.close();
                        unmount(&m.path);
                    }
                    // the browser keeps what was synced, but not the phone's tabs or pages waiting for it
                    if let Err(e) = web::data_dir().and_then(|dir| Ok(memrium_web_core::desk::Desk::new(&dir).forget(&hex::encode(&key))?)) {
                        eprintln!("the phone's tabs in the browser: {e}");
                    }
                    writeln!(out, "forgotten; {} programs removed from the menus", appmenu::remove(&key)?)?;
                }
                None => writeln!(out, "no device of that name")?,
            }
        }
        _ => writeln!(out, "unknown command")?,
    }
    Ok(())
}

/// Lets a phone on the cable reach us at its own 127.0.0.1.
fn usb_forward() {
    thread::spawn(|| loop {
        let port = format!("tcp:{}", discover::PORT);
        let _ = Command::new(adb()).args(["reverse", &port, &port]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        thread::sleep(Duration::from_secs(10));
    });
}

fn adb() -> PathBuf {
    if let Some(p) = std::env::var_os("ADB") {
        return p.into();
    }
    let sdk = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Android/Sdk/platform-tools/adb"));
    sdk.filter(|p| p.exists()).unwrap_or_else(|| "adb".into())
}

/// Choices about the phone's programs count without a restart.
fn follow_rules() {
    thread::spawn(|| {
        let changed = || rules::Rules::path().and_then(|p| fs::metadata(p).ok()).and_then(|m| m.modified().ok());
        let mut last = changed();
        loop {
            thread::sleep(Duration::from_secs(3));
            let now = changed();
            if now != last {
                last = now;
                if let Err(e) = appmenu::apply_hidden() {
                    eprintln!("the phone's programs in the menus: {e}");
                }
            }
        }
    });
}

fn daemon(usb: bool) -> Result<()> {
    // blocked before any thread starts, so only the wait below receives them
    let mut signals: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut signals);
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut signals, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
    }
    let socket = runtime_dir()?.join("memrium-link.sock");
    if UnixStream::connect(&socket).is_ok() {
        return Err("memrium_link is already running".into());
    }
    follow_rules();
    let state = state_dir()?;
    fs::create_dir_all(&state)?;
    let endpoint = Arc::new(Endpoint::new(
        Identity::load_or_create(&state.join("identity"))?,
        Hello::new(&host_name(), DeviceKind::Desktop, &[]),
        TrustStore::load(&state.join("trusted"))?,
    ));
    let base = runtime_dir()?.join("memrium-link");
    fs::create_dir_all(&base)?;
    // folders left over from a run that was killed
    for old in fs::read_dir(&base)?.flatten() {
        unmount(&old.path());
    }
    let mounts = Mounts::default();

    let listener = TcpListener::bind(("0.0.0.0", discover::PORT))?;
    discover::answer(endpoint.public_key(), discover::PORT)?;
    let _ = fs::remove_file(&socket);
    let commands = UnixListener::bind(&socket)?;
    {
        let (endpoint, mounts) = (endpoint.clone(), mounts.clone());
        thread::spawn(move || {
            for stream in commands.incoming().flatten() {
                if let Err(e) = control(stream, &endpoint, &mounts) {
                    eprintln!("command: {e}");
                }
            }
        });
    }
    {
        let (endpoint, mounts, base) = (endpoint.clone(), mounts.clone(), base.clone());
        thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let (endpoint, mounts, base) = (endpoint.clone(), mounts.clone(), base.clone());
                thread::spawn(move || {
                    let from = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    let result = endpoint.accept_tcp(tcp).map_err(Into::into).and_then(|s| connected(&base, &mounts, s));
                    if let Err(e) = result {
                        eprintln!("{from}: {e}");
                    }
                });
            }
        });
    }
    if usb {
        usb_forward();
    }
    {
        let (endpoint, mounts) = (endpoint.clone(), mounts.clone());
        tray::start(state.clone(), move || {
            // the connected one, or else the first paired
            let here = mounts.lock().unwrap().values().find(|m| !m.session.is_closed()).map(|m| tray::Phone { name: m.name.clone(), files: Some(m.path.clone()) });
            here.or_else(|| endpoint.trust().devices().first().map(|d| tray::Phone { name: d.name.clone(), files: None }))
        });
    }
    eprintln!("memrium_link is listening on port {}", discover::PORT);
    let mut signal = 0;
    unsafe { libc::sigwait(&signals, &mut signal) };
    for m in mounts.lock().unwrap().values() {
        m.session.close();
        unmount(&m.path);
    }
    let _ = fs::remove_file(&socket);
    Ok(())
}

fn ask(command: &str) -> Result<String> {
    let mut stream = UnixStream::connect(runtime_dir()?.join("memrium-link.sock"))
        .map_err(|_| "memrium_link is not running: start it first")?;
    writeln!(stream, "{command}")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

fn print_qr(text: &str) -> Result<()> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Low)?;
    let quiet = 2;
    // two modules per character cell, dark modules on a white ground
    for y in (-quiet..qr.size() + quiet).step_by(2) {
        let row: String = (-quiet..qr.size() + quiet)
            .map(|x| match (qr.get_module(x, y), qr.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            })
            .collect();
        println!("\x1b[30;107m{row}\x1b[0m");
    }
    Ok(())
}

fn pair(over_adb: bool) -> Result<()> {
    let uri = ask("pair")?.trim().to_string();
    Invite::parse(&uri).ok_or("the service gave no invite")?;
    print_qr(&uri)?;
    println!("\nScan this with the phone (valid for 10 minutes, once):\n{uri}");
    if over_adb {
        let port = format!("tcp:{}", discover::PORT);
        Command::new(adb()).args(["reverse", &port, &port]).stdout(Stdio::null()).status()?;
        // quoted again for the phone's shell
        let quoted = format!("'{uri}'");
        Command::new(adb()).args(["shell", "am", "start", "-a", "android.intent.action.VIEW", "-d", &quoted, "ua.memrium.mobile"]).status()?;
        println!("Opened on the phone: confirm there.");
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => daemon(false),
        ["--usb"] => daemon(true),
        ["pair"] => pair(false),
        ["pair", "--adb"] => pair(true),
        ["status"] => {
            print!("{}", ask("status")?);
            Ok(())
        }
        ["forget", ref name @ ..] if !name.is_empty() => {
            print!("{}", ask(&format!("forget {}", name.join(" ")))?);
            Ok(())
        }
        _ => Err("usage: memrium_link [--usb] | pair [--adb] | status | forget <name>".into()),
    }
}

