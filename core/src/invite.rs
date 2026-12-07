//! What the QR code carries: who to connect to, where, and a one-time secret that is mixed into the handshake.

use crate::hex;

#[derive(Clone, Debug, PartialEq)]
pub struct Invite {
    pub key: [u8; 32],
    pub secret: [u8; 32],
    pub name: String,
    /// "host:port" candidates, tried in order.
    pub addrs: Vec<String>,
}

const PREFIX: &str = "memrium-link://pair?";

impl Invite {
    pub fn to_uri(&self) -> String {
        let addrs: Vec<String> = self.addrs.iter().map(|a| hex::pct_encode(a)).collect();
        format!(
            "{PREFIX}k={}&s={}&n={}&a={}",
            hex::encode(&self.key),
            hex::encode(&self.secret),
            hex::pct_encode(&self.name),
            addrs.join(",")
        )
    }

    pub fn parse(uri: &str) -> Option<Invite> {
        let (mut key, mut secret, mut name, mut addrs) = (None, None, String::new(), Vec::new());
        for part in uri.trim().strip_prefix(PREFIX)?.split('&') {
            let (k, v) = part.split_once('=')?;
            match k {
                "k" => key = hex::decode32(v),
                "s" => secret = hex::decode32(v),
                "n" => name = hex::pct_decode(v)?,
                "a" => addrs = v.split(',').filter(|a| !a.is_empty()).map(hex::pct_decode).collect::<Option<_>>()?,
                _ => {}
            }
        }
        Some(Invite { key: key?, secret: secret?, name, addrs })
    }
}
