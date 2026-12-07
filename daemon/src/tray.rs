//! The phone in the system tray (`org.kde.StatusNotifierItem` with a `com.canonical.dbusmenu` menu, which the Memrium
//! shell, KDE and others show): its files, its photos, its screen, and its sound on this computer.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use zbus::{
    blocking::{connection::Builder, Connection},
    object_server::SignalEmitter,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Structure, Value},
};

use crate::{hands::Hands, mic::Mic, screen::Screen, sound, Result};

const ITEM: &str = "/StatusNotifierItem";
const MENU: &str = "/MenuBar";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const LOOK: Duration = Duration::from_secs(4);

const OPEN_FILES: i32 = 1;
const OPEN_PHOTOS: i32 = 2;
const OPEN_SCREEN: i32 = 3;
const SOUND: i32 = 4;
const SOUND_NOW: i32 = 5;
const MIC: i32 = 6;
const SECOND: i32 = 7;
const MOUSE: i32 = 20;
const MOUSE_LEFT: i32 = 21;

/// What the service knows about the phone, asked for again and again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Phone {
    pub name: String,
    /// where its files are, while it is connected
    pub files: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: i32,
    label: String,
    enabled: bool,
    /// a check box and whether it is on
    check: Option<bool>,
}

impl Row {
    fn new(id: i32, label: impl Into<String>) -> Row {
        Row { id, label: label.into(), enabled: true, check: None }
    }

    fn line(id: i32) -> Row {
        Row::new(id, "")
    }

    fn off_unless(mut self, on: bool) -> Row {
        self.enabled = on;
        self
    }
}

/// What the menu is made of.
#[derive(Clone, Debug, Default, PartialEq)]
struct View {
    /// the shell offers a monitor for the phone, and it is switched on
    second: bool,
    second_on: bool,
    phone: Option<Phone>,
    wanted: bool,
    radio: sound::Radio,
    connecting: bool,
    /// scrcpy is at hand: the screen, and the microphone
    screen: bool,
    mic: bool,
    /// the switch that takes the mouse onto the phone, and the side the phone lies on (true: left)
    hands: Option<bool>,
}

impl View {
    fn status_line(&self) -> String {
        let Some(p) = &self.phone else { return "No phone paired".into() };
        format!("{}: {}", p.name, if p.files.is_some() { "connected" } else { "away" })
    }

    fn sound_line(&self) -> (String, bool) {
        let Some(d) = &self.radio.phone else { return ("Pair the phone over Bluetooth first".into(), false) };
        if self.connecting {
            ("Connecting the sound…".into(), false)
        } else if d.connected {
            ("Disconnect the sound".into(), true)
        } else {
            ("Connect the sound now".into(), true)
        }
    }

    fn rows(&self) -> Vec<Row> {
        let here = self.phone.as_ref().is_some_and(|p| p.files.is_some());
        let (sound_line, sound_ok) = self.sound_line();
        let mut sound = Row::new(SOUND, "Play the phone's sound here").off_unless(self.radio.adapter.is_some());
        sound.check = Some(self.wanted);
        let mut rows = vec![Row::new(100, self.status_line()).off_unless(false), Row::line(101)];
        rows.push(Row::new(OPEN_FILES, "Files").off_unless(here));
        rows.push(Row::new(OPEN_PHOTOS, "Photos").off_unless(here));
        if self.screen {
            rows.push(Row::new(OPEN_SCREEN, "Phone screen").off_unless(here));
        }
        if self.second {
            let mut second = Row::new(SECOND, "Use the phone as a second screen").off_unless(here || self.second_on);
            second.check = Some(self.second_on);
            rows.push(second);
        }
        rows.push(Row::line(102));
        rows.push(sound);
        rows.push(Row::new(SOUND_NOW, sound_line).off_unless(sound_ok));
        if self.screen {
            let mut mic = Row::new(MIC, "Use the phone's microphone here").off_unless(here || self.mic);
            mic.check = Some(self.mic);
            rows.push(Row::line(103));
            rows.push(mic);
            let mut mouse = Row::new(MOUSE, "Move this mouse onto the phone").off_unless(here || self.hands.is_some());
            mouse.check = Some(self.hands.is_some());
            rows.push(Row::line(120));
            rows.push(mouse);
            if let Some(left) = self.hands {
                let mut side = Row::new(MOUSE_LEFT, "The phone lies to the left of the screen");
                side.check = Some(left);
                rows.push(side);
            }
        }
        rows
    }
}

fn is_line(id: i32) -> bool {
    (101..=103).contains(&id) || id == 120
}

fn value(v: impl Into<Value<'static>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("no file descriptors")
}

fn properties(row: &Row) -> HashMap<String, OwnedValue> {
    let mut p = HashMap::new();
    if is_line(row.id) {
        p.insert("type".into(), value("separator"));
        return p;
    }
    // (an underscore marks a mnemonic)
    p.insert("label".into(), value(row.label.replace('_', "__")));
    p.insert("enabled".into(), value(row.enabled));
    if let Some(on) = row.check {
        p.insert("toggle-type".into(), value("checkmark"));
        p.insert("toggle-state".into(), value(i32::from(on)));
    }
    p
}

type Node = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

struct Menu {
    view: Arc<Mutex<View>>,
    revision: Arc<Mutex<u32>>,
    clicks: Mutex<Sender<i32>>,
}

impl Menu {
    fn row(&self, id: i32) -> Option<Row> {
        self.view.lock().unwrap().rows().into_iter().find(|r| r.id == id)
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn get_layout(&self, parent: i32, _depth: i32, _names: Vec<String>) -> (u32, Node) {
        let revision = *self.revision.lock().unwrap();
        if parent != 0 {
            return (revision, (parent, self.row(parent).map(|r| properties(&r)).unwrap_or_default(), Vec::new()));
        }
        let children = self
            .view
            .lock()
            .unwrap()
            .rows()
            .iter()
            .map(|r| {
                let node: Node = (r.id, properties(r), Vec::new());
                OwnedValue::try_from(Value::from(Structure::from(node))).expect("no file descriptors")
            })
            .collect();
        (revision, (0, HashMap::from([("children-display".to_string(), value("submenu"))]), children))
    }

    fn get_group_properties(&self, ids: Vec<i32>, _names: Vec<String>) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        self.view.lock().unwrap().rows().iter().filter(|r| ids.is_empty() || ids.contains(&r.id)).map(|r| (r.id, properties(r))).collect()
    }

    fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        self.row(id).and_then(|r| properties(&r).remove(&name)).ok_or_else(|| zbus::fdo::Error::InvalidArgs("no such property".into()))
    }

    fn event(&self, id: i32, event: String, _data: OwnedValue, _time: u32) {
        if event == "clicked" && self.row(id).is_some_and(|r| r.enabled) {
            let _ = self.clicks.lock().unwrap().send(id);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, event, data, time) in events {
            self.event(id, event, data, time);
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(signal)]
    async fn layout_updated(emitter: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

struct Item {
    view: Arc<Mutex<View>>,
}

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    fn activate(&self, _x: i32, _y: i32) {}
    fn secondary_activate(&self, _x: i32, _y: i32) {}
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn scroll(&self, _delta: i32, _orientation: String) {}

    #[zbus(property)]
    fn category(&self) -> &str {
        "Hardware"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "memrium-phone"
    }
    #[zbus(property)]
    fn title(&self) -> String {
        self.view.lock().unwrap().phone.as_ref().map_or_else(|| "Phone".into(), |p| p.name.clone())
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        // hidden away while there is no paired phone to speak of
        if self.view.lock().unwrap().phone.is_some() { "Active" } else { "Passive" }
    }
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        // a microphone that is listening is always to be seen
        if self.view.lock().unwrap().mic { "audio-input-microphone" } else { "smartphone" }
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Pixmaps {
        Vec::new()
    }
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Pixmaps, String, String) {
        let v = self.view.lock().unwrap();
        let mut doing = Vec::new();
        if v.radio.phone.as_ref().is_some_and(|d| d.connected) {
            doing.push("Its sound plays here");
        }
        if v.mic {
            doing.push("Its microphone is on");
        }
        ("smartphone".into(), Vec::new(), v.status_line(), doing.join(" · "))
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU)
    }

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// ---------------------------------------------------------------- what the rows do

fn quiet(mut command: Command) {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    match command.spawn() {
        // reaped when it ends, so that no dead entry stays in the process table
        Ok(mut child) => drop(thread::spawn(move || child.wait())),
        Err(e) => eprintln!("tray: {:?}: {e}", command.get_program()),
    }
}

/// A program of this checkout or installation: next to the service, in the shell's build, or on the PATH.
pub fn program(name: &str) -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let near = [dir.join(name), dir.join("../../../target/release").join(name)];
    near.into_iter().find(|p| p.exists()).or_else(|| std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.exists())))
}

fn open_folder(path: &Path) {
    let memrium = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("Memrium"));
    let files = if memrium { program("memrium_files") } else { None };
    let mut c = Command::new(files.unwrap_or_else(|| "xdg-open".into()));
    c.arg(path);
    quiet(c);
}

fn open_screen(name: &str) {
    let mut c = Command::new("scrcpy");
    c.arg("--window-title").arg(name).env("ADB", crate::adb());
    quiet(c);
}

fn notify(bus: &Connection, title: &str, body: &str) {
    let actions: [&str; 0] = [];
    let hints: HashMap<&str, Value> = HashMap::new();
    let sent = bus.call_method(Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications", Some("org.freedesktop.Notifications"), "Notify", &("Phone", 0u32, "smartphone", title, body, &actions[..], hints, 5000i32));
    if let Err(e) = sent {
        eprintln!("tray: no notification: {e}");
    }
}

/// The switch is a file: it outlives the service.
fn wanted(state: &Path) -> bool {
    state.join("sound").exists()
}

fn set_wanted(state: &Path, on: bool) {
    let file = state.join("sound");
    let done = if on { std::fs::write(&file, "on\n") } else { std::fs::remove_file(&file) };
    if let Err(e) = done {
        eprintln!("tray: the sound switch is not kept: {e}");
    }
}

// ---------------------------------------------------------------- running

/// Puts the phone into the tray and looks after its sound. `phone` says which phone is paired and where its files are.
pub fn start(state: PathBuf, phone: impl Fn() -> Option<Phone> + Send + 'static) {
    thread::spawn(move || {
        if let Err(e) = run(&state, phone) {
            eprintln!("tray: the phone is not shown: {e}");
        }
    });
}

fn run(state: &Path, phone: impl Fn() -> Option<Phone>) -> Result<()> {
    let view = Arc::new(Mutex::new(View::default()));
    let revision = Arc::new(Mutex::new(1));
    let (tx, clicks): (Sender<i32>, Receiver<i32>) = channel();
    let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let bus = Builder::session()?
        .name(name.as_str())?
        .serve_at(ITEM, Item { view: view.clone() })?
        .serve_at(MENU, Menu { view: view.clone(), revision: revision.clone(), clicks: Mutex::new(tx) })?
        .build()?;
    let system = Connection::system().map_err(|e| eprintln!("tray: no Bluetooth: {e}")).ok();
    let screen = program("scrcpy").is_some();
    let mut auto = sound::Auto::default();
    auto.ask(Instant::now());
    let (done_tx, done) = channel::<std::result::Result<(), String>>();
    let mut connecting = false;
    let mut watcher: Option<String> = None;
    let mut seen = SystemTime::now();
    let mut mic: Option<Mic> = None;
    let mut second: Option<Screen> = None;
    // the mouse's switch: not kept over a restart, like the microphone's
    let mut hands: Option<Hands> = None;
    loop {
        // the host of the tray may start after us, or start again
        let owner: Option<String> = bus.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetNameOwner", &(WATCHER,)).ok().and_then(|r| r.body().deserialize().ok());
        if owner != watcher {
            watcher = owner;
            if watcher.is_some() {
                if let Err(e) = bus.call_method(Some(WATCHER), "/StatusNotifierWatcher", Some(WATCHER), "RegisterStatusNotifierItem", &(name.as_str(),)) {
                    eprintln!("tray: {e}");
                    watcher = None;
                }
            }
        }
        // the clock jumped: the machine slept
        if seen.elapsed().unwrap_or_default() > Duration::from_secs(30) {
            auto.ask(Instant::now());
        }
        seen = SystemTime::now();
        while let Ok(result) = done.try_recv() {
            connecting = false;
            match result {
                Ok(()) => notify(&bus, "Phone sound", "The phone's sound now plays on this computer."),
                Err(e) => eprintln!("tray: the phone's sound did not connect: {e}"),
            }
        }
        if let Some(Err(why)) = mic.as_mut().map(Mic::check) {
            mic = None;
            notify(&bus, "Phone microphone", why);
        }
        if let Some(why) = hands.as_mut().and_then(Hands::ended) {
            hands = None;
            eprintln!("tray: the mouse on the phone: {why}");
            notify(&bus, "Phone mouse", "The phone no longer answers: switched off.");
        }
        if let Some(Err(why)) = second.as_ref().map(Screen::check) {
            second = None;
            notify(&bus, "Second screen", why);
        }
        let who = phone();
        let radio = match (&system, &who) {
            (Some(s), Some(p)) => sound::look(s, &p.name),
            _ => sound::Radio::default(),
        };
        let on = wanted(state);
        let linked = who.as_ref().is_some_and(|p| p.files.is_some());
        if !connecting && auto.step(Instant::now(), on, linked, &radio) {
            if let (Some(s), Some(d)) = (&system, &radio.phone) {
                connecting = true;
                let (s, path, tx) = (s.clone(), d.path.clone(), done_tx.clone());
                thread::spawn(move || tx.send(sound::connect(&s, &path).map_err(|e| e.to_string())));
            }
        }
        let now = View { phone: who, wanted: on, radio, connecting, screen, mic: mic.is_some(), second: crate::screen::socket().is_some(), second_on: second.is_some(), hands: hands.as_ref().map(|h| h.left) };
        let changed = *view.lock().unwrap() != now;
        if changed {
            *view.lock().unwrap() = now.clone();
            let n = {
                let mut r = revision.lock().unwrap();
                *r += 1;
                *r
            };
            let menu = bus.object_server().interface::<_, Menu>(MENU)?;
            let item = bus.object_server().interface::<_, Item>(ITEM)?;
            zbus::block_on(async {
                Menu::layout_updated(menu.signal_emitter(), n, 0).await?;
                let status = if now.phone.is_some() { "Active" } else { "Passive" };
                Item::new_status(item.signal_emitter(), status).await?;
                Item::new_title(item.signal_emitter()).await?;
                Item::new_icon(item.signal_emitter()).await?;
                Item::new_tool_tip(item.signal_emitter()).await
            })?;
        }
        let id = match clicks.recv_timeout(if connecting { Duration::from_millis(700) } else { LOOK }) {
            Ok(id) => id,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let files = now.phone.as_ref().and_then(|p| p.files.clone());
        match id {
            OPEN_FILES => {
                if let Some(f) = &files {
                    open_folder(f);
                }
            }
            OPEN_PHOTOS => {
                if let Some(f) = &files {
                    open_folder(&f.join("Photos"));
                }
            }
            OPEN_SCREEN => open_screen(now.phone.as_ref().map_or("Phone", |p| &p.name)),
            SECOND => {
                if second.take().is_none() {
                    // the phone is a screen or takes the mouse, not both: they share the screen's edge
                    hands = None;
                    match Screen::start(crate::adb()) {
                        Ok(s) => second = Some(s),
                        Err(why) => notify(&bus, "Second screen", why),
                    }
                }
            }
            MIC => {
                if mic.take().is_none() {
                    match Mic::start() {
                        Ok(m) => mic = Some(m),
                        Err(e) => {
                            eprintln!("tray: the phone's microphone: {e}");
                            notify(&bus, "Phone microphone", "It could not be switched on.");
                        }
                    }
                }
            }
            MOUSE => {
                if hands.take().is_none() {
                    second = None;
                    hands = Some(Hands::start(state.join("mouse-left").exists()));
                    notify(&bus, "Phone mouse", "Push the pointer past the edge of the screen. Ctrl+Alt+Esc brings it back.");
                }
            }
            MOUSE_LEFT => {
                if let Some(left) = hands.take().map(|h| h.left) {
                    let file = state.join("mouse-left");
                    let _ = if left { std::fs::remove_file(&file) } else { std::fs::write(&file, "left\n") };
                    hands = Some(Hands::start(!left));
                }
            }
            SOUND | SOUND_NOW => {
                let connected = now.radio.phone.as_ref().is_some_and(|d| d.connected);
                let enable = if id == SOUND { !now.wanted } else { !connected };
                if id == SOUND {
                    set_wanted(state, enable);
                }
                let Some(s) = &system else { continue };
                if enable {
                    // asked for by hand: Bluetooth may be switched on for it
                    if let Some(a) = now.radio.adapter.as_ref().filter(|_| !now.radio.powered) {
                        if let Err(e) = sound::power_on(s, a) {
                            notify(&bus, "Phone sound", "Bluetooth could not be switched on.");
                            eprintln!("tray: {e}");
                        }
                    }
                    auto.ask(Instant::now());
                    // "connect now" works with the switch off too
                    if id == SOUND_NOW && !now.wanted {
                        if let Some(d) = &now.radio.phone {
                            connecting = true;
                            let (s, path, tx): (Connection, OwnedObjectPath, _) = (s.clone(), d.path.clone(), done_tx.clone());
                            thread::spawn(move || tx.send(sound::connect(&s, &path).map_err(|e| e.to_string())));
                        }
                    }
                } else {
                    auto.leave();
                    if let Some(d) = now.radio.phone.as_ref().filter(|d| d.connected) {
                        if let Err(e) = sound::disconnect(s, &d.path) {
                            eprintln!("tray: {e}");
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_follow_the_phone() {
        let mut v = View::default();
        assert!(v.rows().iter().filter(|r| r.enabled && !is_line(r.id)).count() == 0);
        v.phone = Some(Phone { name: "P".into(), files: Some("/x".into()) });
        let rows = v.rows();
        let row = |id| rows.iter().find(|r| r.id == id).cloned();
        assert!(row(OPEN_FILES).unwrap().enabled);
        assert!(row(OPEN_SCREEN).is_none());
        assert_eq!(row(SOUND).unwrap().check, Some(false));
        assert!(!row(SOUND_NOW).unwrap().enabled);
    }
}
