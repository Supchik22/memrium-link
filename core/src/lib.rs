//! Memrium Link core: device identity, pairing, an encrypted multiplexed session over any byte stream, and the file
//! service. No UI and no platform calls, so the desktop daemon, the Android app and a future iOS shell share it.

mod endpoint;
mod error;
pub mod apps;
pub mod discover;
pub mod fs;
pub mod hex;
pub mod location;
mod identity;
mod invite;
pub mod notices;
pub mod proto;
mod session;
mod trust;
pub mod web;
pub mod wire;

pub use endpoint::{Connect, Endpoint};
pub use error::{Error, Result};
pub use identity::Identity;
pub use invite::Invite;
pub use session::{Peer, Session, Stream};
pub use trust::{Device, TrustStore};
