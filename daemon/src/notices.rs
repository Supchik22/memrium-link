//! The phone's calls and messages as notifications of this desktop, through `org.freedesktop.Notifications`. A call
//! stays until the phone's own notification goes, and has the phone's buttons (the sound of a call stays on the phone).
//! Nothing of them is written to disk or to the log here.

use crate::codes;
use std::{
    collections::HashMap,
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
};

use link_core::{
    apps, notices,
    proto::{Notice, NoticeEvent},
    Session,
};
use zbus::{blocking::Connection, blocking::Proxy, zvariant::Value};

use crate::{
    appmenu,
    rules::{self, Rules},
    twins, Result,
};

#[derive(Clone)]
struct Shown {
    session: Session,
    key: String,
    package: String,
    title: String,
}

#[derive(Default)]
struct Table {
    by_id: HashMap<u32, Shown>,
}

impl Table {
    fn id_of(&self, key: &str) -> Option<u32> {
        self.by_id.iter().find(|(_, s)| s.key == key).map(|(id, _)| *id)
    }
}

struct Desktop {
    bus: Connection,
    markup: bool,
    table: Arc<Mutex<Table>>,
}

fn proxy(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    Proxy::new(bus, "org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications")
}

/// One connection to the session bus for the daemon's life, with one thread listening for pressed buttons.
fn desktop() -> Option<&'static Desktop> {
    static DESKTOP: OnceLock<Option<Desktop>> = OnceLock::new();
    DESKTOP
        .get_or_init(|| {
            let made = (|| -> zbus::Result<Desktop> {
                let bus = Connection::session()?;
                let p = proxy(&bus)?;
                let capabilities: Vec<String> = p.call("GetCapabilities", &()).unwrap_or_default();
                let table = Arc::new(Mutex::new(Table::default()));
                let signals = p.receive_signal("ActionInvoked")?;
                let seen = table.clone();
                thread::spawn(move || {
                    for message in signals {
                        let Ok((id, action)) = message.body().deserialize::<(u32, String)>() else { continue };
                        let Some(shown) = seen.lock().unwrap().by_id.get(&id).cloned() else { continue };
                        pressed(&shown, &action);
                    }
                });
                Ok(Desktop { bus, markup: capabilities.iter().any(|c| c == "body-markup"), table })
            })();
            made.map_err(|e| eprintln!("no desktop notifications: {e}")).ok()
        })
        .as_ref()
}

/// "default" is a click on the notification itself: the program's pair here opens, or else the phone's program in a
/// window; numbers are the notification's buttons.
fn pressed(shown: &Shown, action: &str) {
    if let Ok(index) = action.parse::<u16>() {
        let shown = shown.clone();
        thread::spawn(move || match notices::press(&shown.session, &shown.key, index) {
            Ok(true) => {}
            _ => eprintln!("the phone did not take the button"),
        });
    } else if action == "default" && apps::is_package(&shown.package) {
        let pair = rules::pair(&shown.package, &Rules::load().of(&shown.package), &twins::installed()).entry;
        let child = match pair {
            // the computer's own desktop entry, run as a launcher would
            Some(entry) => Command::new("sh").arg("-c").arg(twins::command(&entry.exec)).stdin(Stdio::null()).spawn(),
            None => Command::new(appmenu::command()).arg(&shown.package).arg(&shown.title).stdin(Stdio::null()).spawn(),
        };
        if let Ok(mut child) = child {
            thread::spawn(move || child.wait());
        }
    }
}

/// Text of the phone's, safe for a server that reads markup.
fn escape(text: &str, markup: bool) -> String {
    let text: String = text.chars().filter(|c| *c == '\n' || !c.is_control()).take(600).collect();
    if markup {
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    } else {
        text
    }
}

fn show(desktop: &Desktop, session: &Session, n: Notice) -> Result<()> {
    let replaces = desktop.table.lock().unwrap().id_of(&n.key).unwrap_or(0);
    let icon = apps::is_package(&n.package).then(|| appmenu::icon_path(&n.package).ok()).flatten().filter(|p| p.exists());
    let icon = icon.map_or_else(|| "phone".to_string(), |p| p.display().to_string());
    let mut actions = vec!["default".to_string(), "Open".to_string()];
    for (index, label) in n.actions.iter().take(3) {
        actions.push(index.to_string());
        actions.push(escape(label, false));
    }
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::U8(if n.call { 2 } else { 1 }));
    hints.insert("image-path", Value::from(icon.as_str()));
    let app = format!("{} · phone", escape(&n.app, false));
    let title = escape(&n.title, false);
    let summary = if n.call { format!("📞 {title}") } else { title };
    let body = escape(&n.text, desktop.markup);
    let expire: i32 = if n.call { 0 } else { -1 };
    let id: u32 = proxy(&desktop.bus)?.call("Notify", &(app.as_str(), replaces, icon.as_str(), summary.as_str(), body.as_str(), actions, hints, expire))?;
    let mut table = desktop.table.lock().unwrap();
    // an old table entry only costs memory; it is not kept for ever
    if table.by_id.len() > 200 {
        table.by_id.clear();
    }
    table.by_id.insert(id, Shown { session: session.clone(), key: n.key, package: n.package, title: n.app });
    Ok(())
}

fn close(desktop: &Desktop, key: &str) {
    let mut table = desktop.table.lock().unwrap();
    if let Some(id) = table.id_of(key) {
        table.by_id.remove(&id);
        drop(table);
        let _ = proxy(&desktop.bus).and_then(|p| p.call::<_, _, ()>("CloseNotification", &(id,)));
    }
}

/// By the owner's choices, is this one for the screen?
fn wanted(n: &Notice) -> bool {
    if !apps::is_package(&n.package) {
        return true;
    }
    if let Err(e) = appmenu::seen_path().and_then(|p| rules::remember(&p, &n.package, &n.app)) {
        eprintln!("the list of the phone's programs: {e}");
    }
    let rule = Rules::load().of(&n.package);
    rules::shown(&rule, n.call, || {
        let pair = rules::pair(&n.package, &rule, &twins::installed());
        !pair.processes.is_empty() && !pair.processes.is_disjoint(&twins::running())
    })
}

/// Follows a connected phone until the connection ends.
pub fn follow(session: &Session) -> Result<()> {
    let Some(desktop) = desktop() else { return Ok(()) };
    let mut calls: Vec<String> = Vec::new();
    // a notification is posted again as it changes: a code is handed on once
    let mut handed = String::new();
    let ended = notices::watch(session, |event| match event {
        // switched off, or the same program on this computer is already telling about it
        NoticeEvent::Posted(n) if !wanted(&n) => {
            calls.retain(|k| *k != n.key);
            close(desktop, &n.key);
        }
        NoticeEvent::Posted(n) => {
            if let Some(code) = codes::find(&format!("{}\n{}", n.title, n.text)).filter(|c| *c != handed) {
                codes::hand_over(&code, if n.title.is_empty() { &n.app } else { &n.title });
                handed = code;
            }
            if n.call && !calls.contains(&n.key) {
                calls.push(n.key.clone());
            }
            if let Err(e) = show(desktop, session, n) {
                eprintln!("a notification of the phone was not shown: {e}");
            }
        }
        NoticeEvent::Removed(key) => {
            calls.retain(|k| *k != key);
            close(desktop, &key);
        }
        NoticeEvent::Alive => {}
    });
    // a call must not ring on the screen after the phone is gone
    for key in calls {
        close(desktop, &key);
    }
    Ok(ended?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_not_passed_through() {
        assert_eq!(escape("<a href=x>&\u{7}\nb", true), "&lt;a href=x&gt;&amp;\nb");
        assert_eq!(escape("<b>", false), "<b>");
    }
}
