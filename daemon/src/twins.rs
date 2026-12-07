//! Programs that run both on the phone and on this computer. While the computer's own one is running it tells about
//! its messages and calls itself, so the phone's notification of the same program is not shown a second time.

use std::{collections::HashSet, fs};

/// The phone's package, and the names its twin's process goes by here.
const TWINS: &[(&str, &[&str])] = &[
    ("org.telegram.messenger", TELEGRAM),
    ("org.telegram.messenger.web", TELEGRAM),
    ("org.telegram.plus", TELEGRAM),
    ("com.radolyn.ayugram", TELEGRAM),
    ("com.discord", &["discord", "vesktop", "webcord", "discordcanary", "discordptb"]),
    ("org.thoughtcrime.securesms", &["signal-desktop", "signal"]),
    ("com.viber.voip", &["viber"]),
    ("com.slack", &["slack"]),
    ("im.vector.app", &["element-desktop", "element"]),
    ("io.element.android.x", &["element-desktop", "element"]),
];

const TELEGRAM: &[&str] = &["telegram", "telegram-desktop", "ayugram", "ayugram-desktop", "kotatogram", "kotatogram-desktop", "materialgram", "64gram"];

/// A program's name as it is compared: without folders, in lower case, without the dressing of a Nix wrapper.
fn plain(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let name = name.strip_prefix('.').unwrap_or(&name);
    name.strip_suffix("-wrapped").unwrap_or(name).to_string()
}

/// The names one process answers to.
fn names(exe: Option<&str>, command: &[u8]) -> Vec<String> {
    let mut args = command.split(|b| *b == 0).map(String::from_utf8_lossy);
    let mut out: Vec<String> = exe.map(plain).into_iter().collect();
    if let Some(first) = args.next().filter(|a| !a.is_empty()) {
        out.push(plain(&first));
    }
    // a program run by a shared Electron is named by the folder of its archive: .../vesktop/resources/app.asar
    for a in args.filter(|a| a.ends_with("app.asar")) {
        out.extend(a.split('/').map(plain));
    }
    out
}

pub fn running() -> HashSet<String> {
    let mut out = HashSet::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path();
        let exe = fs::read_link(path.join("exe")).ok();
        let command = fs::read(path.join("cmdline")).unwrap_or_default();
        out.extend(names(exe.as_deref().and_then(|p| p.to_str()), &command));
    }
    out
}

/// The names the known twin of a phone program runs as.
pub fn known(package: &str) -> &'static [&'static str] {
    TWINS.iter().find(|(p, _)| *p == package).map_or(&[], |(_, here)| *here)
}

/// A program installed on this computer.
#[derive(Clone, Debug)]
pub struct Installed {
    pub id: String,
    pub exec: String,
    pub processes: Vec<String>,
}

/// The names a program started by this `Exec=` line runs as.
fn started(exec: &str) -> Vec<String> {
    let words: Vec<&str> = exec.split_whitespace().map(|w| w.trim_matches('"')).collect();
    let mut rest = words.iter().skip_while(|w| plain(w) == "env" || (w.contains('=') && !w.starts_with('-')));
    let Some(first) = rest.next() else { return Vec::new() };
    if plain(first) != "flatpak" {
        // an interpreter's name would pair the program with everything that interpreter runs
        let name = plain(first);
        return if ["sh", "bash", "python", "python3", "electron", "java", "wine"].contains(&name.as_str()) { Vec::new() } else { vec![name] };
    }
    let mut out = Vec::new();
    for w in rest {
        if let Some(c) = w.strip_prefix("--command=") {
            out.push(plain(c));
        } else if !w.starts_with(['-', '%', '@']) && w.contains('.') {
            out.push(plain(w.rsplit('.').next().unwrap_or(w)));
        }
    }
    out
}

/// The programs with desktop entries, the user's own folder first. Our phone entries are not among them.
pub fn installed() -> Vec<Installed> {
    let home = std::env::var("HOME").unwrap_or_default();
    let own = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
    let others = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/run/current-system/sw/share:/usr/local/share:/usr/share".into());
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in std::iter::once(own.as_str()).chain(others.split(':')) {
        for file in fs::read_dir(format!("{dir}/applications")).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".desktop") else { continue };
            if id.starts_with("memrium_phone.") || !seen.insert(id.to_string()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(file.path()) else { continue };
            // the first Exec= is the one of [Desktop Entry]
            let Some(exec) = text.lines().find_map(|l| l.strip_prefix("Exec=")) else { continue };
            let processes = started(exec);
            out.push(Installed { id: id.to_string(), exec: exec.to_string(), processes });
        }
    }
    out
}

/// An `Exec=` line as a command for the shell: without the places for files.
pub fn command(exec: &str) -> String {
    exec.split_whitespace().filter(|w| !(w.len() == 2 && w.starts_with('%')) && !w.starts_with("@@")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(exe: &str, command: &[u8]) -> HashSet<String> {
        names(Some(exe), command).into_iter().collect()
    }

    fn matches(package: &str, running: &HashSet<String>) -> bool {
        known(package).iter().any(|n| running.contains(*n))
    }

    #[test]
    fn exec_lines_name_their_programs() {
        assert_eq!(started("env A=1 /usr/bin/Telegram -- %u"), ["telegram"]);
        assert_eq!(started("/run/current-system/sw/bin/flatpak run --branch=stable --command=Discord com.discordapp.Discord @@u %U @@")[0], "discord");
        assert!(started("sh -c something").is_empty());
        assert_eq!(command("Telegram -- %u"), "Telegram --");
    }

    #[test]
    fn wrapped_and_electron_programs_are_known() {
        assert!(matches("org.telegram.messenger", &set("/nix/store/x/bin/.Telegram-wrapped", b"Telegram\0")));
        assert!(matches("com.discord", &set("/nix/store/e/electron", b"electron\0/nix/store/v/opt/Vesktop/resources/app.asar\0")));
        // a file that merely has the name does not count
        assert!(!matches("org.telegram.messenger", &set("/bin/vim", b"vim\0telegram\0")));
        // calls and SMS have no twin
        assert!(!matches("com.android.incallui", &set("/bin/telegram", b"")));
    }
}
