//! The phone's programs as programs of this desktop: one `.desktop` file each, so every launcher, the dock and search
//! find them. They stay while the phone is away and follow its list each time it connects.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use link_core::{apps, hex, proto::App, Session};

use crate::{
    rules::{self, Rules},
    twins, Result,
};

/// The key of a `.desktop` file that says which device it came from.
const OWNER: &str = "X-Memrium-Device=";
const PREFIX: &str = "memrium_phone.";

/// The programs that have sent a notification (see `rules.rs`).
pub fn seen_path() -> Result<PathBuf> {
    Ok(data_home()?.join("memrium/link/seen.toml"))
}

const HIDDEN: &str = "NoDisplay=true";

/// The entry's text, left out of launchers or not.
fn with_hidden(text: &str, hidden: bool) -> String {
    let mut out: String = text.lines().filter(|l| *l != HIDDEN).map(|l| format!("{l}\n")).collect();
    if hidden {
        out.push_str(HIDDEN);
        out.push('\n');
    }
    out
}

fn hidden(package: &str, rules: &Rules, installed: &[twins::Installed]) -> bool {
    rules.hide_duplicates && rules::pair(package, &rules.of(package), installed).entry.is_some()
}

/// Hides or brings back the phone's entries as the choices say now.
pub fn apply_hidden() -> Result<()> {
    let menu = data_home()?.join("applications");
    let (rules, installed) = (Rules::load(), twins::installed());
    for file in fs::read_dir(&menu)?.flatten().map(|e| e.path()) {
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let Some(package) = name.strip_prefix(PREFIX).and_then(|n| n.strip_suffix(".desktop")) else { continue };
        let text = fs::read_to_string(&file)?;
        if text.lines().any(|l| l.starts_with(OWNER)) {
            put(&file, with_hidden(&text, hidden(package, &rules, &installed)).as_bytes())?;
        }
    }
    Ok(())
}

fn data_home() -> Result<PathBuf> {
    Ok(match std::env::var_os("XDG_DATA_HOME") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?).join(".local/share"),
    })
}

/// The program that opens a phone window.
pub fn command() -> String {
    std::env::var("MEMRIUM_PHONE_CMD").unwrap_or_else(|_| "memrium_phone".into())
}

/// Where a program's icon is kept.
pub fn icon_path(package: &str) -> Result<PathBuf> {
    Ok(data_home()?.join("memrium/link/icons").join(format!("{package}.png")))
}

/// Text of the phone's that goes into a line of a `.desktop` file, and (quoted) into its command line.
fn plain(text: &str) -> String {
    let t: String = text.chars().filter(|c| !c.is_control() && !"\"`$\\%".contains(*c)).take(60).collect();
    t.trim().to_string()
}

pub fn entry(app: &App, device: &str, key: &str, command: &str, icon: Option<&Path>) -> String {
    let label = match plain(&app.label) {
        l if l.is_empty() => app.package.clone(),
        l => l,
    };
    let icon = icon.map_or_else(|| "phone".into(), |p| p.display().to_string());
    format!(
        "[Desktop Entry]\nType=Application\nName={label}\nGenericName=Phone app\nComment=On {device}\n\
         Exec=\"{command}\" {package} \"{label}\"\nIcon={icon}\nTerminal=false\nCategories=X-Memrium-Phone;\n\
         Keywords=phone;{device};\nStartupWMClass={PREFIX}{package}\n{OWNER}{key}\n",
        package = app.package,
        device = plain(device),
    )
}

/// The files this device made, by name.
fn owned(dir: &Path, key: &str) -> Vec<PathBuf> {
    let line = format!("{OWNER}{key}");
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(PREFIX)))
        .filter(|p| fs::read_to_string(p).is_ok_and(|t| t.lines().any(|l| l == line)))
        .collect()
}

/// Writes a file only when it differs, so launchers watching the folder are not stirred for nothing.
fn put(path: &Path, bytes: &[u8]) -> Result<()> {
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    let tmp = path.with_extension("new");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn publish(session: &Session) -> Result<usize> {
    let peer = session.peer();
    let key = hex::encode(&peer.key);
    let data = data_home()?;
    let (menu, icons) = (data.join("applications"), data.join("memrium/link/icons"));
    fs::create_dir_all(&menu)?;
    fs::create_dir_all(&icons)?;
    let list = apps::list(session)?;
    let (rules, installed) = (Rules::load(), twins::installed());
    let mut keep = HashSet::new();
    for app in &list {
        let icon = icons.join(format!("{}.png", app.package));
        if let Some(png) = apps::icon(session, &app.package)? {
            put(&icon, &png)?;
        }
        let file = menu.join(format!("{PREFIX}{}.desktop", app.package));
        let text = entry(app, &peer.hello.name, &key, &command(), icon.exists().then_some(icon.as_path()));
        put(&file, with_hidden(&text, hidden(&app.package, &rules, &installed)).as_bytes())?;
        keep.insert(file);
    }
    // programs removed from the phone
    for old in owned(&menu, &key) {
        if !keep.contains(&old) {
            fs::remove_file(old)?;
        }
    }
    Ok(list.len())
}

/// Takes every program of a forgotten device out of the menus.
pub fn remove(key: &[u8; 32]) -> Result<usize> {
    let files = owned(&data_home()?.join("applications"), &hex::encode(key));
    for f in &files {
        fs::remove_file(f)?;
    }
    Ok(files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_cannot_add_lines_or_commands() {
        let app = App { package: "org.x".into(), label: "A\nExec=rm \"$(x)` %f".into() };
        let e = entry(&app, "P\n[x]", "00", "memrium_phone", None);
        assert_eq!(e.lines().filter(|l| l.starts_with("Exec=")).count(), 1);
        let exec = e.lines().find(|l| l.starts_with("Exec=")).unwrap();
        assert_eq!(exec.matches('"').count(), 4);
        assert!(!exec.contains('$') && !exec.contains('`') && !exec.contains('%'));
    }
}
