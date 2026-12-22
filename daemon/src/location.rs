//! The phone's position for the programs of this session (Maps). While a phone that shares its location is connected,
//! its newest fix is written to `$XDG_RUNTIME_DIR/memrium-link/location.json` (only this user can read it; it lives in
//! memory-backed runtime storage and is removed when the phone goes). Nothing is kept anywhere else.

use link_core::{location, proto::{Fix, Report}, Session};
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::Result;

pub fn path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    Some(dir.join("memrium-link/location.json"))
}

fn fix_json(f: &Option<Fix>) -> String {
    match f {
        Some(f) => format!(r#"{{"lat":{},"lon":{},"acc":{},"at":{}}}"#, f.lat, f.lon, f.acc, f.at),
        None => "null".into(),
    }
}

/// The file Maps reads: each source apart (`gnss`, `network`, `sky`, `skew`), and for older readers the best fix at the
/// top level.
fn text(r: &Report, received: u64) -> Option<String> {
    let best = match (r.gnss, r.network) {
        (Some(g), Some(n)) => Some(if g.acc <= n.acc { g } else { n }),
        (g, n) => g.or(n),
    }?;
    let sky = match r.sky {
        Some(s) => format!(r#"{{"seen":{},"used":{},"cn0":{},"spread":{}}}"#, s.seen, s.used, s.cn0, s.spread),
        None => "null".into(),
    };
    let skew = r.skew.map(|s| s.to_string()).unwrap_or_else(|| "null".into());
    Some(format!(
        r#"{{"lat":{},"lon":{},"acc":{},"at":{},"received":{received},"source":"phone","gnss":{},"network":{},"sky":{sky},"skew":{skew}}}"#,
        best.lat,
        best.lon,
        best.acc,
        best.at,
        fix_json(&r.gnss),
        fix_json(&r.network)
    ))
}

fn write(r: &Report) {
    let Some(p) = path() else { return };
    let received = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let Some(text) = text(r, received) else { return };
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let tmp = p.with_extension("tmp");
    let made = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut file| file.write_all(text.as_bytes()));
    if made.is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn clear() {
    if let Some(p) = path() {
        let _ = std::fs::remove_file(p);
    }
}

/// Follows a connected phone's position until the connection ends.
pub fn follow(session: &Session) -> Result<()> {
    while !session.is_closed() {
        match location::watch(session, |report| {
            write(&report);
            true
        }) {
            // the owner's switch is off: asked again later, in case it is turned on
            Ok(false) => {}
            Ok(true) => {}
            Err(e) => {
                if session.is_closed() {
                    break;
                }
                eprintln!("watching the phone's location: {e}");
            }
        }
        clear();
        std::thread::sleep(std::time::Duration::from_secs(20));
    }
    clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use link_core::proto::Sky;

    #[test]
    fn the_file_carries_each_source_and_the_best_fix() {
        let g = Fix { lat: 50.0, lon: 30.0, acc: 8.0, at: 10 };
        let n = Fix { lat: 50.001, lon: 30.001, acc: 40.0, at: 9 };
        let r = Report { gnss: Some(g), network: Some(n), sky: Some(Sky { seen: 20, used: 12, cn0: 38.5, spread: 5.0 }), skew: Some(0.5) };
        let t = text(&r, 11).unwrap();
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["acc"], 8.0);
        assert_eq!(v["network"]["acc"], 40.0);
        assert_eq!(v["sky"]["used"], 12);
        assert_eq!(v["skew"], 0.5);
        let only_net = Report { gnss: None, network: Some(n), sky: None, skew: None };
        let v: serde_json::Value = serde_json::from_str(&text(&only_net, 11).unwrap()).unwrap();
        assert_eq!(v["acc"], 40.0);
        assert!(v["gnss"].is_null());
        assert!(text(&Report { gnss: None, network: None, sky: None, skew: None }, 1).is_none());
    }
}
