//! What the computer does with each phone program's notifications, and its pair here.
//!
//! The choices are `~/.config/memrium/phone.toml`, written by System Settings (or by hand) and read again for every
//! notification, so a change counts at once:
//!
//! ```toml
//! hide_duplicates = true          # a phone program with a pair here is left out of the launchers
//! [apps."org.telegram.messenger"]
//! show = "unpaired"               # messages: "always", "unpaired" (only while the pair is closed) or "never"
//! calls = true                    # calls: shown, or not at all
//! twin = "org.telegram.desktop"   # the pair's desktop id; "" for none; absent: found by itself
//! ```
//!
//! The daemon in turn keeps `seen.toml`: the programs that have sent something, for Settings to list.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{twins, Result};

#[derive(Deserialize, Clone, Copy, PartialEq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Show {
    Always,
    #[default]
    Unpaired,
    Never,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Rule {
    pub show: Show,
    pub calls: bool,
    pub twin: Option<String>,
}

impl Default for Rule {
    fn default() -> Self {
        Rule { show: Show::default(), calls: true, twin: None }
    }
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct Rules {
    pub hide_duplicates: bool,
    pub apps: BTreeMap<String, Rule>,
}

impl Rules {
    pub fn path() -> Option<PathBuf> {
        let config = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(d) => PathBuf::from(d),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        };
        Some(config.join("memrium/phone.toml"))
    }

    /// A file that cannot be read means the defaults.
    pub fn load() -> Rules {
        let Some(text) = Self::path().and_then(|p| fs::read_to_string(p).ok()) else { return Rules::default() };
        toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("phone.toml is not understood: {e}");
            Rules::default()
        })
    }

    pub fn of(&self, package: &str) -> Rule {
        self.apps.get(package).cloned().unwrap_or_default()
    }
}

/// Is a notification shown? `twin_runs` is asked only when it matters.
pub fn shown(rule: &Rule, call: bool, twin_runs: impl FnOnce() -> bool) -> bool {
    if call && !rule.calls {
        return false;
    }
    match rule.show {
        Show::Always => true,
        Show::Unpaired => !twin_runs(),
        Show::Never => call,
    }
}

/// The pair of a phone program: its desktop entry here (if installed) and the process names it runs as.
pub struct Pair {
    pub entry: Option<twins::Installed>,
    pub processes: HashSet<String>,
}

pub fn pair(package: &str, rule: &Rule, installed: &[twins::Installed]) -> Pair {
    match rule.twin.as_deref() {
        Some("") => Pair { entry: None, processes: HashSet::new() },
        Some(id) => {
            let entry = installed.iter().find(|i| i.id == id).cloned();
            let processes = entry.iter().flat_map(|e| e.processes.iter().cloned()).collect();
            Pair { entry, processes }
        }
        None => {
            let known = twins::known(package);
            let entry = installed.iter().find(|i| i.processes.iter().any(|p| known.contains(&p.as_str()))).cloned();
            let mut processes: HashSet<String> = known.iter().map(|s| s.to_string()).collect();
            processes.extend(entry.iter().flat_map(|e| e.processes.iter().cloned()));
            Pair { entry, processes }
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Seen {
    #[serde(default)]
    apps: BTreeMap<String, SeenApp>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct SeenApp {
    label: String,
    /// the pair found by itself, as a desktop id
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto: Option<String>,
}

/// Adds a program to the list Settings shows.
pub fn remember(list: &Path, package: &str, label: &str) -> Result<()> {
    let mut seen: Seen = fs::read_to_string(list).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default();
    if seen.apps.get(package).is_some_and(|a| a.label == label) {
        return Ok(());
    }
    let auto = pair(package, &Rule::default(), &twins::installed()).entry.map(|e| e.id);
    seen.apps.insert(package.into(), SeenApp { label: label.into(), auto });
    if let Some(dir) = list.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = list.with_extension("new");
    fs::write(&tmp, toml::to_string(&seen)?)?;
    fs::rename(tmp, list)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_shown() {
        let rules: Rules = toml::from_str("[apps.\"a\"]\nshow = \"never\"\n[apps.\"b\"]\ncalls = false\nshow = \"always\"\ntwin = \"\"").unwrap();
        let (a, b, new) = (rules.of("a"), rules.of("b"), rules.of("c"));
        assert!(!shown(&a, false, || false) && shown(&a, true, || true));
        assert!(shown(&b, false, || true) && !shown(&b, true, || false));
        assert!(!shown(&new, false, || true) && shown(&new, true, || false));
        assert_eq!(b.twin.as_deref(), Some(""));
    }

    #[test]
    fn pairs_are_chosen_or_found() {
        let installed = [twins::Installed { id: "org.telegram.desktop".into(), exec: "Telegram -- %u".into(), processes: vec!["telegram".into()] }];
        let auto = pair("org.telegram.messenger", &Rule::default(), &installed);
        assert_eq!(auto.entry.unwrap().id, "org.telegram.desktop");
        let none = pair("org.telegram.messenger", &Rule { twin: Some(String::new()), ..Rule::default() }, &installed);
        assert!(none.entry.is_none() && none.processes.is_empty());
        let chosen = pair("com.other", &Rule { twin: Some("org.telegram.desktop".into()), ..Rule::default() }, &installed);
        assert!(chosen.processes.contains("telegram"));
    }
}
