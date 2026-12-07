//! The listening history between this computer and a connected phone (see `MUSIC.md`): the journals of both meet in
//! each other's journal folder, so Endorphin's statistics here and the phone's player there see every play.
//!
//! Every file of the journal has one writer: the phone writes its own, this computer's recorder and player write theirs
//! (named in `<music>/device*`). A file only grows, so what moves is its new end, in whole lines:
//! - a file the phone has more of is brought here (never one of ours);
//! - a file of ours the phone has less of is sent there (never one we did not write).
//!
//! Nothing moves unless both sides keep a history: the phone shows its folder `Listening` only when its switch is on,
//! and this computer has a journal folder only when one of its programs wrote down a play.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use link_core::{
    fs::{FsClient, MAX_READ, MAX_WRITE},
    proto::{EntryKind, FsChange},
    Session,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The phone's journal folder, as `android/src/link.rs` names it.
const REMOTE: &str = "/Listening";
const EVERY: Duration = Duration::from_secs(60);

pub fn music_dir() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?).join(".local/share"),
    };
    Ok(data.join("memrium/music"))
}

/// What the sync needs of the other side's journal folder.
pub trait Remote {
    /// `(name, length)` of every file.
    fn files(&self) -> Result<Vec<(String, u64)>>;
    /// The file from `offset` to its end.
    fn tail(&self, name: &str, offset: u64) -> Result<Vec<u8>>;
    /// `bytes` written at `offset` (the file's end), creating the file when `offset` is 0 and it is missing.
    fn append(&self, name: &str, offset: u64, bytes: &[u8], create: bool) -> Result<()>;
}

impl Remote for FsClient {
    fn files(&self) -> Result<Vec<(String, u64)>> {
        Ok(self.list(REMOTE)?.into_iter().filter(|e| e.kind == EntryKind::File).map(|e| (e.name, e.size)).collect())
    }

    fn tail(&self, name: &str, mut offset: u64) -> Result<Vec<u8>> {
        let path = format!("{REMOTE}/{name}");
        let mut out = Vec::new();
        loop {
            let (bytes, eof) = self.read(&path, offset, MAX_READ)?;
            offset += bytes.len() as u64;
            out.extend_from_slice(&bytes);
            if eof || bytes.is_empty() {
                return Ok(out);
            }
        }
    }

    fn append(&self, name: &str, offset: u64, bytes: &[u8], create: bool) -> Result<()> {
        let path = format!("{REMOTE}/{name}");
        if create {
            self.change(FsChange::Create { path: path.clone(), exclusive: true })?;
        }
        let mut at = offset;
        for part in bytes.chunks(MAX_WRITE as usize) {
            self.change(FsChange::Write { path: path.clone(), offset: at, bytes: part.to_vec() })?;
            at += part.len() as u64;
        }
        Ok(())
    }
}

/// The names of the journals this computer writes: every `device*` file of the music folder holds one.
fn own(music: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for f in fs::read_dir(music).into_iter().flatten().flatten() {
        if f.file_name().to_str().is_some_and(|n| n.starts_with("device")) {
            if let Ok(id) = fs::read_to_string(f.path()) {
                out.push(format!("{}.jsonl", id.trim()));
            }
        }
    }
    out
}

fn journal_name(name: &str) -> bool {
    name.strip_suffix(".jsonl").is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Up to the last whole line.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    match bytes.iter().rposition(|&b| b == b'\n') {
        Some(i) => &bytes[..=i],
        None => &[],
    }
}

/// One exchange. Returns how many files came and how many went.
pub fn sync(music: &Path, remote: &dyn Remote) -> Result<(usize, usize)> {
    let journal = music.join("journal");
    if !journal.is_dir() {
        return Ok((0, 0));
    }
    let theirs = remote.files()?;
    let mine = own(music);
    let (mut came, mut went) = (0, 0);
    for (name, len) in &theirs {
        if !journal_name(name) || mine.contains(name) {
            continue;
        }
        let here = journal.join(name);
        let have = fs::metadata(&here).map_or(0, |m| m.len());
        if *len <= have {
            continue;
        }
        let new = remote.tail(name, have)?;
        let new = whole_lines(&new);
        if new.is_empty() {
            continue;
        }
        // the whole file again, then in its place: a reader never sees half a line
        let mut all = fs::read(&here).unwrap_or_default();
        all.truncate(have as usize);
        all.extend_from_slice(new);
        let part = here.with_extension("part");
        fs::File::create(&part)?.write_all(&all)?;
        fs::rename(&part, &here)?;
        came += 1;
    }
    for name in &mine {
        let Ok(bytes) = fs::read(journal.join(name)) else { continue };
        let bytes = whole_lines(&bytes);
        let there = theirs.iter().find(|(n, _)| n == name).map(|(_, l)| *l);
        let at = there.unwrap_or(0);
        if (bytes.len() as u64) <= at {
            continue;
        }
        remote.append(name, at, &bytes[at as usize..], there.is_none())?;
        went += 1;
    }
    Ok((came, went))
}

/// Exchanges now and every minute until the connection ends.
pub fn follow(session: &Session) {
    let phone = FsClient::new(session.clone());
    let Ok(music) = music_dir() else { return };
    let mut said = false;
    while !session.is_closed() {
        match sync(&music, &phone) {
            Ok((0, 0)) => {}
            Ok((came, went)) => eprintln!("listening history: {came} journal(s) from the phone, {went} to it"),
            Err(e) if !said && !session.is_closed() => {
                // no folder there: the phone keeps no history; said once
                eprintln!("listening history: {e}");
                said = true;
            }
            Err(_) => {}
        }
        let mut slept = Duration::ZERO;
        while slept < EVERY && !session.is_closed() {
            thread::sleep(Duration::from_secs(1));
            slept += Duration::from_secs(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The phone's folder as a folder of this machine, counting what is done to it.
    struct Folder(PathBuf, Mutex<Vec<String>>);

    impl Remote for Folder {
        fn files(&self) -> Result<Vec<(String, u64)>> {
            Ok(fs::read_dir(&self.0)?.flatten().map(|f| (f.file_name().to_string_lossy().into_owned(), f.metadata().unwrap().len())).collect())
        }
        fn tail(&self, name: &str, offset: u64) -> Result<Vec<u8>> {
            Ok(fs::read(self.0.join(name))?[offset as usize..].to_vec())
        }
        fn append(&self, name: &str, offset: u64, bytes: &[u8], create: bool) -> Result<()> {
            self.1.lock().unwrap().push(format!("{name}@{offset}{}", if create { "+" } else { "" }));
            let p = self.0.join(name);
            assert_eq!(fs::metadata(&p).map_or(0, |m| m.len()), offset, "written at the end only");
            assert_eq!(create, !p.exists());
            fs::OpenOptions::new().create(true).append(true).open(p)?.write_all(bytes)?;
            Ok(())
        }
    }

    #[test]
    fn each_side_gets_the_new_end_of_the_others_journals_and_nothing_of_its_own() {
        let root = std::env::temp_dir().join(format!("memrium-link-music-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (music, phone) = (root.join("music"), root.join("phone"));
        fs::create_dir_all(music.join("journal")).unwrap();
        fs::create_dir_all(&phone).unwrap();
        fs::write(music.join("device-player"), "aaaa\n").unwrap();
        fs::write(music.join("journal/aaaa.jsonl"), "a1\na2\na3-half").unwrap();
        // a journal we have only a copy of: never sent back
        fs::write(music.join("journal/cccc.jsonl"), "c1\nc2\n").unwrap();
        fs::write(phone.join("cccc.jsonl"), "c1\n").unwrap();
        fs::write(phone.join("bbbb.jsonl"), "b1\nb2\nb3-half").unwrap();
        fs::write(phone.join("players"), "x\ton\tX\n").unwrap();
        let remote = Folder(phone.clone(), Mutex::default());

        assert_eq!(sync(&music, &remote).unwrap(), (1, 1));
        assert_eq!(fs::read_to_string(music.join("journal/bbbb.jsonl")).unwrap(), "b1\nb2\n");
        assert_eq!(fs::read_to_string(phone.join("aaaa.jsonl")).unwrap(), "a1\na2\n");
        assert!(!music.join("journal/players").exists());
        assert_eq!(fs::read_to_string(phone.join("cccc.jsonl")).unwrap(), "c1\n");

        // both grow: only the ends move
        fs::write(music.join("journal/aaaa.jsonl"), "a1\na2\na3\n").unwrap();
        fs::write(phone.join("bbbb.jsonl"), "b1\nb2\nb3\n").unwrap();
        assert_eq!(sync(&music, &remote).unwrap(), (1, 1));
        assert_eq!(fs::read_to_string(music.join("journal/bbbb.jsonl")).unwrap(), "b1\nb2\nb3\n");
        assert_eq!(fs::read_to_string(phone.join("aaaa.jsonl")).unwrap(), "a1\na2\na3\n");
        assert_eq!(*remote.1.lock().unwrap(), ["aaaa.jsonl@0+", "aaaa.jsonl@6"]);
        assert_eq!(sync(&music, &remote).unwrap(), (0, 0));

        // no journal here: nothing at all
        fs::remove_dir_all(music.join("journal")).unwrap();
        assert_eq!(sync(&music, &remote).unwrap(), (0, 0));
        let _ = fs::remove_dir_all(&root);
    }
}
