use std::{fmt, io};

use crate::proto::FsError;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Noise(snow::Error),
    Codec(postcard::Error),
    Protocol(&'static str),
    /// The other side is not in the trust store (its public key).
    Untrusted([u8; 32]),
    /// The other side is not the device the invite was made for.
    WrongDevice,
    /// A pairing attempt arrived but no invite is open (or it expired).
    NoOffer,
    Closed,
    Fs(FsError),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o: {e}"),
            Error::Noise(e) => write!(f, "handshake: {e}"),
            Error::Codec(e) => write!(f, "codec: {e}"),
            Error::Protocol(s) => write!(f, "protocol: {s}"),
            Error::Untrusted(k) => write!(f, "device {} is not paired", crate::hex::encode(&k[..6])),
            Error::WrongDevice => write!(f, "this is not the device from the invite"),
            Error::NoOffer => write!(f, "no pairing invite is open"),
            Error::Closed => write!(f, "connection closed"),
            Error::Fs(e) => write!(f, "file service: {e:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
impl From<snow::Error> for Error {
    fn from(e: snow::Error) -> Self {
        Error::Noise(e)
    }
}
impl From<postcard::Error> for Error {
    fn from(e: postcard::Error) -> Self {
        Error::Codec(e)
    }
}
impl From<FsError> for Error {
    fn from(e: FsError) -> Self {
        Error::Fs(e)
    }
}
