//! The paired devices: this list is the whole trust model. A text file, one `<hex key>\t<name>` per line.

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{hex, Result};

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub key: [u8; 32],
    pub name: String,
}

#[derive(Default)]
pub struct TrustStore {
    path: Option<PathBuf>,
    devices: Vec<Device>,
}

impl TrustStore {
    /// A store that lives only in memory (tests).
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let devices = text
            .lines()
            .filter_map(|l| {
                let (key, name) = l.split_once('\t')?;
                Some(Device { key: hex::decode32(key)?, name: name.into() })
            })
            .collect();
        Ok(TrustStore { path: Some(path.into()), devices })
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub fn is_trusted(&self, key: &[u8; 32]) -> bool {
        self.devices.iter().any(|d| &d.key == key)
    }

    pub fn add(&mut self, key: [u8; 32], name: &str) -> Result<()> {
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        self.devices.retain(|d| d.key != key);
        self.devices.push(Device { key, name });
        self.save()
    }

    pub fn forget(&mut self, key: &[u8; 32]) -> Result<()> {
        self.devices.retain(|d| &d.key != key);
        self.save()
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text: String = self.devices.iter().map(|d| format!("{}\t{}\n", hex::encode(&d.key), d.name)).collect();
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, path)?;
        Ok(())
    }
}
