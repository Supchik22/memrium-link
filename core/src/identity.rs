//! The key a device makes once; its public half is the device's name in everybody's trust store.

use std::{fs, io::Write, path::Path};

use crate::{endpoint::NOISE_KNOWN, Error, Result};

#[derive(Clone)]
pub struct Identity {
    pub(crate) private: [u8; 32],
    public: [u8; 32],
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let pair = snow::Builder::new(NOISE_KNOWN.parse()?).generate_keypair()?;
        let key = |v: Vec<u8>| v.try_into().map_err(|_| Error::Protocol("bad key length"));
        Ok(Identity { private: key(pair.private)?, public: key(pair.public)? })
    }

    /// Reads the key file, or makes a new identity and saves it (mode 0600).
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(b) => {
                let b: [u8; 64] = b.try_into().map_err(|_| Error::Protocol("damaged identity file"))?;
                Ok(Identity { private: b[..32].try_into().unwrap(), public: b[32..].try_into().unwrap() })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = Self::generate()?;
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let mut opts = fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                let mut f = opts.open(path)?;
                f.write_all(&id.private)?;
                f.write_all(&id.public)?;
                Ok(id)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }
}
