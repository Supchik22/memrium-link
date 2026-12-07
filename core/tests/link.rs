//! Two endpoints over real TCP on the loopback.

use std::{
    fs,
    net::TcpListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use link_core::{
    apps::{self, AppsProvider},
    notices::{self, NoticeProvider},
    fs::{serve, serve_all, FsClient, LocalFs, Services},
    proto::{App, DeviceKind, EntryKind, FsChange, FsError, Hello, Notice, NoticeEvent},
    Connect, Endpoint, Error, Identity, Invite, TrustStore,
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("link-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&p).unwrap();
        Temp(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn endpoint(name: &str, kind: DeviceKind) -> Arc<Endpoint> {
    Arc::new(Endpoint::new(Identity::generate().unwrap(), Hello::new(name, kind, &["fs"]), TrustStore::in_memory()))
}

/// A "phone" that shares `dir` as "Docs" and serves every connection.
fn phone(dir: &Temp) -> (Arc<Endpoint>, String) {
    let phone = endpoint("Redmi", DeviceKind::Phone);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let files = Arc::new(LocalFs::new().root("Docs", &dir.0).root("Missing", dir.0.join("nope")));
    let ep = phone.clone();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let (ep, files) = (ep.clone(), files.clone());
            thread::spawn(move || {
                if let Ok(session) = ep.accept_tcp(tcp.unwrap()) {
                    serve(&session, Some(files));
                }
            });
        }
    });
    (phone, addr)
}

fn paired(dir: &Temp) -> (Arc<Endpoint>, Arc<Endpoint>, String, FsClient) {
    let (phone, addr) = phone(dir);
    let desk = endpoint("Desktop", DeviceKind::Desktop);
    let invite = phone.invite(vec![addr.clone()], Duration::from_secs(60)).unwrap();
    let session = desk.connect_tcp(&*addr, Connect::Pair(&invite)).unwrap();
    assert_eq!(session.peer().hello.name, "Redmi");
    (phone, desk, addr, FsClient::new(session))
}

#[test]
fn pair_then_reconnect() {
    let dir = Temp::new();
    fs::write(dir.0.join("a.txt"), "hello").unwrap();
    fs::create_dir(dir.0.join("sub")).unwrap();
    let (phone, desk, addr, files) = paired(&dir);
    assert!(phone.trust().is_trusted(&desk.public_key()));
    assert!(desk.trust().is_trusted(&phone.public_key()));

    let roots = files.list("/").unwrap();
    assert_eq!(roots.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Docs"]);
    let mut list = files.list("/Docs").unwrap();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!((list[0].name.as_str(), list[0].size, list[0].kind), ("a.txt", 5, EntryKind::File));
    assert_eq!(list[1].kind, EntryKind::Dir);
    assert_eq!(files.read("/Docs/a.txt", 1, 3).unwrap(), (b"ell".to_vec(), false));

    // later, without an invite
    let again = desk.connect_tcp(&*addr, Connect::Known(Some(phone.public_key()))).unwrap();
    assert_eq!(FsClient::new(again).stat("/Docs/a.txt").unwrap().size, 5);
}

#[test]
fn strangers_are_refused() {
    let dir = Temp::new();
    let (phone, addr) = phone(&dir);
    let stranger = endpoint("Stranger", DeviceKind::Desktop);
    assert!(matches!(stranger.connect_tcp(&*addr, Connect::Known(None)), Err(Error::Untrusted(_))));
    // trusting the phone is not enough: the phone must trust the stranger too
    stranger.trust().add(phone.public_key(), "Redmi").unwrap();
    if let Ok(session) = stranger.connect_tcp(&*addr, Connect::Known(None)) {
        assert!(FsClient::new(session).list("/").is_err());
    }
    assert!(phone.trust().devices().is_empty());
}

#[test]
fn invites_work_once_and_need_the_secret() {
    let dir = Temp::new();
    let (phone, addr) = phone(&dir);
    let desk = endpoint("Desktop", DeviceKind::Desktop);

    let mut wrong = phone.invite(vec![], Duration::from_secs(60)).unwrap();
    wrong.secret[0] ^= 1;
    assert!(desk.connect_tcp(&*addr, Connect::Pair(&wrong)).is_err());
    assert!(phone.trust().devices().is_empty());
    assert!(desk.trust().devices().is_empty());

    let good = phone.invite(vec![], Duration::from_secs(60)).unwrap();
    desk.connect_tcp(&*addr, Connect::Pair(&good)).unwrap();
    let other = endpoint("Other", DeviceKind::Desktop);
    assert!(other.connect_tcp(&*addr, Connect::Pair(&good)).is_err());
    assert_eq!(phone.trust().devices().len(), 1);

    let expired = phone.invite(vec![], Duration::ZERO).unwrap();
    assert!(other.connect_tcp(&*addr, Connect::Pair(&expired)).is_err());
}

#[test]
fn the_shared_folder_is_a_wall() {
    let dir = Temp::new();
    let outside = Temp::new();
    fs::write(outside.0.join("secret"), "x").unwrap();
    std::os::unix::fs::symlink(&outside.0, dir.0.join("out")).unwrap();
    let (.., files) = paired(&dir);
    assert!(matches!(files.read("/Docs/../secret", 0, 10), Err(Error::Fs(FsError::Invalid))));
    assert!(matches!(files.read("/Docs/out/secret", 0, 10), Err(Error::Fs(FsError::Denied))));
    assert!(matches!(files.list("/etc"), Err(Error::Fs(FsError::NotFound))));
    assert!(matches!(files.read("/Docs", 0, 10), Err(Error::Fs(FsError::IsDir))));
}

#[test]
fn a_device_without_previews_says_so() {
    let dir = Temp::new();
    fs::write(dir.0.join("a.jpg"), "x").unwrap();
    let (.., files) = paired(&dir);
    assert!(matches!(files.thumb("/Docs/a.jpg", 256), Err(Error::Fs(FsError::Invalid))));
}

struct TwoApps;
impl AppsProvider for TwoApps {
    fn list(&self) -> Vec<App> {
        ["org.example.chat", "../../evil"].map(|p| App { package: p.into(), label: "Chat".into() }).to_vec()
    }
    fn icon(&self, package: &str) -> Option<Vec<u8>> {
        (package == "org.example.chat").then(|| vec![1, 2, 3])
    }
}

#[test]
fn programs_and_their_icons() {
    let phone = endpoint("Redmi", DeviceKind::Phone);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let ep = phone.clone();
    thread::spawn(move || {
        let session = ep.accept_tcp(listener.accept().unwrap().0).unwrap();
        serve_all(&session, Services { apps: Some(Arc::new(TwoApps)), ..Services::default() });
    });
    let invite = phone.invite(vec![], Duration::from_secs(60)).unwrap();
    let session = endpoint("Desktop", DeviceKind::Desktop).connect_tcp(&*addr, Connect::Pair(&invite)).unwrap();
    let list = apps::list(&session).unwrap();
    assert_eq!(list.len(), 1, "a name that is not a package is dropped");
    assert_eq!(apps::icon(&session, "org.example.chat").unwrap(), Some(vec![1, 2, 3]));
    assert_eq!(apps::icon(&session, "org.example.none").unwrap(), None);
    assert!(FsClient::new(session).list("/").is_err());
}

struct OneCall;
impl NoticeProvider for OneCall {
    fn watch(&self, send: &mut dyn FnMut(NoticeEvent) -> bool) {
        let call = Notice { key: "k".into(), package: "p".into(), app: "Phone".into(), title: "Mum".into(), text: "Incoming".into(), call: true, actions: vec![(1, "Decline".into())] };
        for e in [NoticeEvent::Posted(call), NoticeEvent::Alive, NoticeEvent::Removed("k".into())] {
            send(e);
        }
    }
    fn press(&self, key: &str, action: u16) -> bool {
        (key, action) == ("k", 1)
    }
}

#[test]
fn a_call_comes_and_goes() {
    let phone = endpoint("Redmi", DeviceKind::Phone);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let ep = phone.clone();
    thread::spawn(move || {
        let session = ep.accept_tcp(listener.accept().unwrap().0).unwrap();
        serve_all(&session, Services { notices: Some(Arc::new(OneCall)), ..Services::default() });
    });
    let invite = phone.invite(vec![], Duration::from_secs(60)).unwrap();
    let session = endpoint("Desktop", DeviceKind::Desktop).connect_tcp(&*addr, Connect::Pair(&invite)).unwrap();
    assert!(notices::press(&session, "k", 1).unwrap());
    assert!(!notices::press(&session, "k", 2).unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let watched = session.clone();
    thread::spawn(move || notices::watch(&watched, |e| drop(tx.send(e))));
    let got = |_| rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(got(0), NoticeEvent::Posted(n) if n.call && n.title == "Mum"));
    assert_eq!(got(1), NoticeEvent::Removed("k".into()));
    session.close();
}

#[test]
fn big_files_in_parallel() {
    let dir = Temp::new();
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    fs::write(dir.0.join("big"), &data).unwrap();
    let (.., files) = paired(&dir);
    let jobs: Vec<_> = (0..4)
        .map(|_| {
            let files = files.clone();
            thread::spawn(move || {
                let mut out = Vec::new();
                files.download("/Docs/big", &mut out).unwrap();
                out
            })
        })
        .collect();
    for job in jobs {
        assert!(job.join().unwrap() == data);
    }
}

#[test]
fn an_idle_connection_stays_open() {
    let dir = Temp::new();
    let (.., files) = paired(&dir);
    // longer than the handshake's timeout
    thread::sleep(Duration::from_secs(12));
    files.list("/Docs").unwrap();
}

#[test]
fn invite_text_round_trip() {
    let invite = Invite { key: [7; 32], secret: [9; 32], name: "Михайлів ПК & co".into(), addrs: vec!["192.168.0.2:4747".into(), "[::1]:1".into()] };
    assert_eq!(Invite::parse(&invite.to_uri()), Some(invite));
    assert_eq!(Invite::parse("memrium-link://pair?k=zz"), None);
}

fn writable(dir: &Temp) -> FsClient {
    let phone = endpoint("Redmi", DeviceKind::Phone);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (ep, files) = (phone.clone(), Arc::new(LocalFs::new().root("Docs", &dir.0).writable()));
    thread::spawn(move || serve(&ep.accept_tcp(listener.accept().unwrap().0).unwrap(), Some(files)));
    let invite = phone.invite(vec![], Duration::from_secs(60)).unwrap();
    FsClient::new(endpoint("Desktop", DeviceKind::Desktop).connect_tcp(&*addr, Connect::Pair(&invite)).unwrap())
}

fn path(p: &str) -> String {
    p.into()
}

#[test]
fn nothing_changes_unless_allowed() {
    let dir = Temp::new();
    fs::write(dir.0.join("a"), "keep").unwrap();
    let (.., files) = paired(&dir);
    let remove = files.change(FsChange::Remove { path: path("/Docs/a"), dir: false });
    assert!(matches!(remove, Err(Error::Fs(FsError::ReadOnly))));
    assert_eq!(fs::read_to_string(dir.0.join("a")).unwrap(), "keep");
}

#[test]
fn files_are_made_changed_and_removed() {
    let dir = Temp::new();
    let files = writable(&dir);
    files.change(FsChange::Mkdir { path: path("/Docs/new") }).unwrap();
    files.change(FsChange::Create { path: path("/Docs/new/a"), exclusive: true }).unwrap();
    let again = files.change(FsChange::Create { path: path("/Docs/new/a"), exclusive: true });
    assert!(matches!(again, Err(Error::Fs(FsError::Exists))));
    files.change(FsChange::Write { path: path("/Docs/new/a"), offset: 0, bytes: vec![b'x'; 1 << 20] }).unwrap();
    files.change(FsChange::Write { path: path("/Docs/new/a"), offset: 1 << 20, bytes: b"end".to_vec() }).unwrap();
    assert_eq!(fs::metadata(dir.0.join("new/a")).unwrap().len(), (1 << 20) + 3);
    files.change(FsChange::SetLen { path: path("/Docs/new/a"), len: 2 }).unwrap();
    files.change(FsChange::SetMtime { path: path("/Docs/new/a"), mtime: 1_000_000 }).unwrap();
    assert_eq!(files.stat("/Docs/new/a").unwrap().mtime, 1_000_000);
    fs::write(dir.0.join("b"), "other").unwrap();
    let onto = files.change(FsChange::Rename { from: path("/Docs/new/a"), to: path("/Docs/b"), replace: false });
    assert!(matches!(onto, Err(Error::Fs(FsError::Exists))));
    files.change(FsChange::Rename { from: path("/Docs/new/a"), to: path("/Docs/b"), replace: true }).unwrap();
    assert_eq!(fs::read_to_string(dir.0.join("b")).unwrap(), "xx");
    fs::write(dir.0.join("new/c"), "").unwrap();
    let full = files.change(FsChange::Remove { path: path("/Docs/new"), dir: true });
    assert!(matches!(full, Err(Error::Fs(FsError::NotEmpty))));
    files.change(FsChange::Remove { path: path("/Docs/new/c"), dir: false }).unwrap();
    files.change(FsChange::Remove { path: path("/Docs/new"), dir: true }).unwrap();
    assert!(!dir.0.join("new").exists());
}

#[test]
fn writes_stay_inside_the_wall() {
    let dir = Temp::new();
    let outside = Temp::new();
    fs::write(outside.0.join("secret"), "x").unwrap();
    std::os::unix::fs::symlink(&outside.0, dir.0.join("out")).unwrap();
    std::os::unix::fs::symlink(outside.0.join("secret"), dir.0.join("alias")).unwrap();
    std::os::unix::fs::symlink(outside.0.join("not yet"), dir.0.join("dangling")).unwrap();
    let files = writable(&dir);
    let refused = [
        FsChange::Create { path: path("/Docs/out/new"), exclusive: false },
        FsChange::Create { path: path("/Docs/../new"), exclusive: false },
        FsChange::Create { path: path("/Docs/alias"), exclusive: false },
        FsChange::Create { path: path("/Docs/dangling"), exclusive: false },
        FsChange::Write { path: path("/Docs/alias"), offset: 0, bytes: b"gone".to_vec() },
        FsChange::SetLen { path: path("/Docs/alias"), len: 0 },
        FsChange::Remove { path: path("/Docs/out/secret"), dir: false },
        FsChange::Rename { from: path("/Docs/out/secret"), to: path("/Docs/mine"), replace: true },
        FsChange::Rename { from: path("/Docs"), to: path("/Docs/in"), replace: true },
        FsChange::Remove { path: path("/Docs"), dir: true },
        FsChange::Mkdir { path: path("/Elsewhere") },
    ];
    for change in refused {
        let what = format!("{change:?}");
        assert!(files.change(change).is_err(), "{what}");
    }
    assert_eq!(fs::read_to_string(outside.0.join("secret")).unwrap(), "x");
    assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 1);
    // removing a link removes the link, not what it points to
    files.change(FsChange::Remove { path: path("/Docs/alias"), dir: false }).unwrap();
    assert!(outside.0.join("secret").exists());
}
