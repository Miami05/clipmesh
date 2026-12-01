//! Where clipd keeps its files: this device's key and the list of paired devices.
//!
//! Folder: `CLIPMESH_HOME` if set, else `%APPDATA%\clipmesh` (Windows),
//! `~/Library/Application Support/clipmesh` (macOS), `$XDG_CONFIG_HOME/clipmesh`
//! or `~/.config/clipmesh` (Linux).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use iroh::{EndpointId, SecretKey};

const KEY_FILE: &str = "device.key";
const TRUSTED_FILE: &str = "paired-devices.txt";

/// The config folder (created if missing).
pub fn dir() -> anyhow::Result<PathBuf> {
    let d = if let Some(home) = std::env::var_os("CLIPMESH_HOME") {
        PathBuf::from(home)
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA").ok_or_else(|| anyhow!("APPDATA is not set"))?)
            .join("clipmesh")
    } else {
        let home =
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/clipmesh")
        } else if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
            PathBuf::from(x).join("clipmesh")
        } else {
            home.join(".config/clipmesh")
        }
    };
    fs::create_dir_all(&d).with_context(|| format!("cannot create {}", d.display()))?;
    // The folder holds the device key: owner only (Unix). On Windows the
    // per-user %APPDATA% already is.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot protect {}", d.display()))?;
    }
    Ok(d)
}

/// This device's key; created on first use. Whoever has this file can act as
/// this device, so it is readable by the owner only (Unix).
pub fn device_key(dir: &Path) -> anyhow::Result<SecretKey> {
    let path = dir.join(KEY_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let bytes = core_crypto::pairing::from_hex(text.trim())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| anyhow!("{} is damaged", path.display()))?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            let hex = core_crypto::pairing::to_hex(&key.to_bytes());
            write_private(&path, &hex)?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Writes a file only the owner can read, via a temp file + rename.
fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    // Fresh temp file per process: an old or planted file is never reused, so the
    // owner-only mode always applies.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

/// A paired device.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: EndpointId,
    pub name: String,
}

/// The devices this one is paired with. File format: one `<code> <name>` per line.
#[derive(Debug, Default)]
pub struct Paired {
    pub devices: Vec<Device>,
}

impl Paired {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(TRUSTED_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        Ok(Self::parse(&text))
    }

    /// Lines that do not parse are skipped (never trusted).
    fn parse(text: &str) -> Self {
        let devices = text
            .lines()
            .filter_map(|line| {
                let (id, name) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
                Some(Device {
                    id: id.parse().ok()?,
                    name: name.trim().to_owned(),
                })
            })
            .collect();
        Self { devices }
    }

    fn render(&self) -> String {
        self.devices
            .iter()
            .map(|d| format!("{} {}\n", d.id, d.name))
            .collect()
    }

    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        write_private(&dir.join(TRUSTED_FILE), &self.render())
    }

    /// Adds or renames a device.
    pub fn add(&mut self, id: EndpointId, name: &str) {
        self.devices.retain(|d| d.id != id);
        self.devices.push(Device {
            id,
            name: name.to_owned(),
        });
    }

    /// Removes devices matching a code or a name (case-insensitive). Returns how many.
    pub fn remove(&mut self, code_or_name: &str) -> usize {
        let before = self.devices.len();
        self.devices.retain(|d| {
            d.id.to_string() != code_or_name && !d.name.eq_ignore_ascii_case(code_or_name)
        });
        before - self.devices.len()
    }

    pub fn contains(&self, id: &EndpointId) -> bool {
        self.devices.iter().any(|d| &d.id == id)
    }

    pub fn name(&self, id: &EndpointId) -> String {
        self.devices
            .iter()
            .find(|d| &d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| id.to_string())
    }
}

/// This device's name as shown to others: the computer name.
pub fn device_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim_end_matches(".local")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn paired_list_round_trips() {
        let mut p = Paired::default();
        p.add(id(1), "MacBook Pro");
        p.add(id(2), "Windows PC");
        p.add(id(1), "MacBook"); // rename, no duplicate
        let back = Paired::parse(&p.render());
        assert_eq!(back.devices.len(), 2);
        assert!(back.contains(&id(1)));
        assert_eq!(back.name(&id(1)), "MacBook");
        assert!(!back.contains(&id(3)));
    }

    #[test]
    fn broken_lines_are_never_trusted() {
        let p = Paired::parse("not-a-key Evil\n\n   \n");
        assert!(p.devices.is_empty());
    }

    #[test]
    fn remove_by_name_or_code() {
        let mut p = Paired::default();
        p.add(id(1), "MacBook");
        p.add(id(2), "Phone");
        assert_eq!(p.remove("macbook"), 1);
        assert_eq!(p.remove(&id(2).to_string()), 1);
        assert_eq!(p.remove("nothing"), 0);
    }

    #[test]
    fn device_key_is_created_once_and_reused() {
        let d = std::env::temp_dir().join(format!("clipmesh-test-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let k1 = device_key(&d).unwrap();
        let k2 = device_key(&d).unwrap();
        assert_eq!(k1.public(), k2.public());
        fs::write(d.join(KEY_FILE), "garbage").unwrap();
        assert!(
            device_key(&d).is_err(),
            "a damaged key must not be replaced silently"
        );
        fs::remove_dir_all(&d).unwrap();
    }
}
