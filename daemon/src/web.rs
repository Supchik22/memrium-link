//! Memrium Web's sync with the phone browser, while the browser's own switch (Settings → Phone) is on: asks the phone
//! whenever either side changed, and tells of a page the phone sent. The merging and the folder shared with the browser
//! are in `web/core`; nothing is offered to the phone here, the computer only asks.

use std::{
    collections::HashSet,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};

use link_core::{hex, web, Session};
use memrium_web_core::{
    desk::{Desk, SyncError, Talk},
    Sent,
};
use zbus::{blocking::Connection, blocking::Proxy, zvariant::Value};

use crate::Result;

/// How often the browser's files are looked at.
const LOOK: Duration = Duration::from_secs(3);
/// The pause after an exchange that failed.
const AGAIN: Duration = Duration::from_secs(30);

/// The browser's data folder, as the browser finds it.
pub fn data_dir() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?).join(".local/share"),
    };
    Ok(data.join("memrium/web"))
}

/// Follows a connected phone until the connection ends.
pub fn follow(session: &Session, web_dir: &Path, arrived: impl Fn(&Sent)) -> Result<()> {
    let desk = Desk::new(web_dir);
    let peer = session.peer();
    let mut talk = Talk::new(&hex::encode(&peer.key), &peer.hello.name);
    // the phone's word that something changed there; the channel closes with the watch
    let (tx, rx) = mpsc::channel();
    let watching = session.clone();
    thread::spawn(move || {
        while !watching.is_closed() {
            if let Err(e) = web::watch(&watching, || tx.send(()).is_ok()) {
                if !watching.is_closed() {
                    eprintln!("watching the phone's browser: {e}");
                }
            }
            // (the phone may have dozed: the connection lives on, so the watch is taken up again)
            thread::sleep(LOOK);
        }
    });
    let mut stamp = None;
    loop {
        let asked = match rx.recv_timeout(LOOK) {
            Ok(()) => {
                while rx.try_recv().is_ok() {}
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if !desk.on() {
            // (switched on later: everything is new)
            stamp = None;
            continue;
        }
        let now = desk.stamp();
        // just switched on here, the phone has to be asked too
        let first = stamp.is_none();
        if !asked && stamp == Some(now) {
            continue;
        }
        stamp = Some(now);
        match talk.sync(&desk, asked || first, |message| web::exchange(session, message)) {
            Ok(pages) => pages.iter().for_each(&arrived),
            Err(SyncError::Link(e)) if session.is_closed() => return Err(e.into()),
            Err(e) => {
                eprintln!("sync with the phone's browser: {e}");
                // tried again, from the start, after a pause
                stamp = None;
                thread::sleep(AGAIN);
            }
        }
    }
    Ok(())
}

/// Whether a browser window is running (it holds this lock while it keeps the tabs).
fn browser_runs(web_dir: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new().read(true).open(web_dir.join("session.lock")) else { return false };
    // SAFETY: a descriptor we hold open; the lock, if we get it, goes with it
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

struct Told {
    bus: Connection,
    ids: Arc<Mutex<HashSet<u32>>>,
}

fn browser() -> std::ffi::OsString {
    std::env::var_os("MEMRIUM_WEB_CMD").unwrap_or_else(|| "memrium_web".into())
}

fn proxy(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    Proxy::new(bus, "org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications")
}

fn told() -> Option<&'static Told> {
    static TOLD: OnceLock<Option<Told>> = OnceLock::new();
    TOLD.get_or_init(|| {
        let made = (|| -> zbus::Result<Told> {
            let bus = Connection::session()?;
            let signals = proxy(&bus)?.receive_signal("ActionInvoked")?;
            let ids = Arc::new(Mutex::new(HashSet::new()));
            let ours = ids.clone();
            thread::spawn(move || {
                for message in signals {
                    let Ok((id, _)) = message.body().deserialize::<(u32, String)>() else { continue };
                    if !ours.lock().unwrap().remove(&id) {
                        continue;
                    }
                    let Ok(dir) = data_dir() else { continue };
                    // a running browser has the page in a tab already
                    if !browser_runs(&dir) {
                        match Command::new(browser()).stdin(Stdio::null()).spawn() {
                            Ok(mut child) => drop(thread::spawn(move || child.wait())),
                            Err(e) => eprintln!("cannot start the browser: {e}"),
                        }
                    }
                }
            });
            Ok(Told { bus, ids })
        })();
        made.map_err(|e| eprintln!("no desktop notifications: {e}")).ok()
    })
    .as_ref()
}

/// A notification: the phone sent a page. The browser opens it in a tab, now or when it next starts.
pub fn tell(page: &Sent) {
    let Some(t) = told() else { return };
    let clean = |s: &str| s.chars().filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '&')).take(200).collect::<String>();
    let summary = format!("Tab from {}", clean(&page.from));
    let body = clean(if page.title.is_empty() { &page.url } else { &page.title });
    let actions = vec!["default", "Open"];
    let hints = std::collections::HashMap::<&str, Value<'_>>::new();
    let sent: zbus::Result<u32> = proxy(&t.bus).and_then(|p| p.call("Notify", &("Memrium Web", 0u32, "memrium-web", summary.as_str(), body.as_str(), actions, hints, -1i32)));
    match sent {
        Ok(id) => {
            let mut ids = t.ids.lock().unwrap();
            if ids.len() > 100 {
                ids.clear();
            }
            ids.insert(id);
        }
        Err(e) => eprintln!("a page of the phone was not announced: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::{
        fs::{serve_all, Services},
        proto::{DeviceKind, Hello, WebEvent},
        web::WebProvider,
        Connect, Endpoint, Identity, TrustStore,
    };
    use memrium_web_core::{phone::Phone, wire::Known};
    use std::net::TcpListener;

    /// The same few lines as in `android/src/web.rs`.
    struct Browser(Arc<Phone>, Mutex<Known>);

    impl WebProvider for Browser {
        fn watch(&self, send: &mut dyn FnMut(WebEvent) -> bool) {
            self.0.follow(Duration::from_millis(200), Duration::from_millis(50), |news| send(if news { WebEvent::Changed } else { WebEvent::Alive }));
        }
        fn exchange(&self, message: Vec<u8>) -> Option<Vec<u8>> {
            self.0.answer("PC", &mut self.1.lock().unwrap(), &message).map(|a| a.bytes)
        }
    }

    fn endpoint(kind: DeviceKind) -> Arc<Endpoint> {
        Arc::new(Endpoint::new(Identity::generate().unwrap(), Hello::new("Test", kind, &["web"]), TrustStore::in_memory()))
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out: {what}");
    }

    /// Over real TCP on the loopback: pairing, the watch, exchanges both ways and a sent page; an unpaired device gets
    /// nothing.
    #[test]
    fn syncs_over_a_paired_session_only() {
        let root = std::env::temp_dir().join(format!("memrium-link-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let web_dir = root.join("desk");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("history.json"), r#"[{"url":"https://desk.example/","title":"D","last":5,"visits":1}]"#).unwrap();
        let phone = Arc::new(Phone::open(&root.join("phone")));
        phone.set_sync(true);
        phone.visit("https://phone.example/");

        let desk_end = endpoint(DeviceKind::Desktop);
        let phone_end = endpoint(DeviceKind::Phone);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let arrived = Arc::new(Mutex::new(Vec::new()));
        let (ep, dir, got) = (desk_end.clone(), web_dir.clone(), arrived.clone());
        thread::spawn(move || {
            for tcp in listener.incoming() {
                let (ep, dir, got, tcp) = (ep.clone(), dir.clone(), got.clone(), tcp.unwrap());
                thread::spawn(move || {
                    if let Ok(session) = ep.accept_tcp(tcp) {
                        let _ = follow(&session, &dir, |s| got.lock().unwrap().push(s.url.clone()));
                    }
                });
            }
        });

        // not paired: no session at all
        let stranger = endpoint(DeviceKind::Phone);
        assert!(stranger.connect_tcp(addr.as_str(), Connect::Known(None)).is_err());

        let invite = desk_end.invite(vec![addr.clone()], Duration::from_secs(30)).unwrap();
        let session = phone_end.connect_tcp(addr.as_str(), Connect::Pair(&invite)).unwrap();
        let (serving, provider) = (session.clone(), Arc::new(Browser(phone.clone(), Mutex::default())));
        thread::spawn(move || serve_all(&serving, Services { web: Some(provider), ..Services::default() }));

        // the computer's switch is off: nothing moves
        thread::sleep(Duration::from_millis(400));
        assert!(phone.history("desk", 5).is_empty() && !web_dir.join("sync/inbox.json").exists());
        let desk = Desk::new(&web_dir);
        desk.set_on(true).unwrap();
        until("history to the phone", || !phone.history("desk", 5).is_empty());
        let inbox = || std::fs::read_to_string(web_dir.join("sync/inbox.json")).unwrap_or_default();
        until("history to the computer", || inbox().contains("phone.example"));
        // a change on the phone is heard of
        assert!(phone.send("https://sent.example/", "S"));
        until("the sent page", || *arrived.lock().unwrap() == ["https://sent.example/"]);
        until("its acknowledgement", || phone.call(r#"{"op":"sync"}"#).contains(r#""waiting":0"#));
        // and one on the computer is noticed
        assert!(desk.send("https://other.example/", "O", None));
        until("the page for the phone", || phone.take_arrived().iter().any(|s| s.url == "https://other.example/"));
        session.close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
