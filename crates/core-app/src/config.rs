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
            // Two first runs at once (e.g. `clipd devices` while sync starts)
            // must end up with ONE key: create it under the files lock, and
            // only if nobody else did in the meantime.
            let guard = files_lock(dir)?;
            if path.exists() {
                drop(guard);
                return device_key(dir);
            }
            let key = SecretKey::generate();
            let hex = core_crypto::pairing::to_hex(&key.to_bytes());
            write_private(&path, &hex)?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Short lock around read-change-write of the config files. Separate from the
/// device [`lock`]: `clipd forget` must work while sync holds that one.
fn files_lock(dir: &Path) -> anyhow::Result<fs::File> {
    let path = dir.join("files.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("cannot lock {}", path.display()))?;
    Ok(file)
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

/// The devices this one is paired with. File format: one `<code> <name>` per
/// line; a pairing that the other device has not confirmed yet is a
/// `pending:<generation> <code> <name>` line.
///
/// `devices` holds the confirmed pairings only. A pending line is never
/// trusted: it does not count in [`Paired::contains`], it blocks a confirmed
/// entry of the same device in [`Paired::trusts`] (a re-pair in flight), and
/// older versions skip it ("pending" is not a device key). Being on disk, it
/// survives a crash: a pairing cut off before its confirmation stays untrusted
/// after a restart (the engine drops such stale lines when it starts).
///
/// The generation tells pairings of the same device apart across a forget: a
/// save that finds no pending line starts a new generation, and a keep or undo
/// acts only on the generation it saved. A forget drops the line, so an
/// attempt that saved before the forget can never touch (promote or drop) the
/// line of an attempt that saved after it. Read from the file, so a
/// `clipd forget` from another process counts too.
#[derive(Debug, Default)]
pub struct Paired {
    pub devices: Vec<Device>,
    /// Pairings not confirmed by the other device yet (at most one per device).
    pub pending: Vec<Pending>,
}

/// A pairing not confirmed by the other device yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub id: EndpointId,
    pub name: String,
    /// Which run of saves of this device the line belongs to (see [`Paired`]).
    pub generation: u64,
}

/// Marks a pairing not confirmed yet in `paired-devices.txt`.
const PENDING: &str = "pending:";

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
        fn device(line: &str) -> Option<Device> {
            let (id, name) = line.split_once(' ').unwrap_or((line, ""));
            Some(Device {
                id: id.parse().ok()?,
                name: name.trim().to_owned(),
            })
        }
        let mut list = Self::default();
        for line in text.lines().map(str::trim) {
            match line.strip_prefix(PENDING) {
                Some(rest) => {
                    let (generation, rest) = rest.split_once(' ').unwrap_or((rest, ""));
                    if let (Ok(generation), Some(d)) = (generation.parse(), device(rest.trim())) {
                        list.pending.retain(|p| p.id != d.id);
                        list.pending.push(Pending {
                            id: d.id,
                            name: d.name,
                            generation,
                        });
                    }
                }
                None => {
                    if let Some(d) = device(line) {
                        list.devices.push(d);
                    }
                }
            }
        }
        list
    }

    fn render(&self) -> String {
        let confirmed = self
            .devices
            .iter()
            .map(|d| format!("{} {}\n", d.id, d.name));
        let pending = self
            .pending
            .iter()
            .map(|p| format!("{PENDING}{} {} {}\n", p.generation, p.id, p.name));
        confirmed.chain(pending).collect()
    }

    fn save(&self, dir: &Path) -> anyhow::Result<()> {
        write_private(&dir.join(TRUSTED_FILE), &self.render())
    }

    /// Loads, changes and saves the list as one step, so a pairing and a
    /// `clipd forget` at the same moment cannot undo each other (e.g. bring a
    /// forgotten device back). Not saved if `change` returns `false`.
    pub fn update<T>(dir: &Path, change: impl FnOnce(&mut Self) -> (T, bool)) -> anyhow::Result<T> {
        let _guard = files_lock(dir)?;
        let mut list = Self::load(dir)?;
        let (out, save) = change(&mut list);
        if save {
            list.save(dir)?;
        }
        Ok(out)
    }

    /// Adds or renames a device.
    pub fn add(&mut self, id: EndpointId, name: &str) {
        self.devices.retain(|d| d.id != id);
        self.devices.push(Device {
            id,
            name: name.to_owned(),
        });
    }

    /// Removes devices matching a code or a name (case-insensitive), together
    /// with a pairing of them still pending. Returns how many devices.
    pub fn remove(&mut self, code_or_name: &str) -> usize {
        let matches = |d: &Device| {
            d.id.to_string() == code_or_name || d.name.eq_ignore_ascii_case(code_or_name)
        };
        let mut gone: Vec<EndpointId> = Vec::new();
        let pending = self.pending.iter().map(|p| Device {
            id: p.id,
            name: p.name.clone(),
        });
        for d in self.devices.iter().cloned().chain(pending) {
            if matches(&d) && !gone.contains(&d.id) {
                gone.push(d.id);
            }
        }
        self.devices.retain(|d| !gone.contains(&d.id));
        self.pending.retain(|d| !gone.contains(&d.id));
        gone.len()
    }

    /// Paired and confirmed (a pending pairing does not count).
    pub fn contains(&self, id: &EndpointId) -> bool {
        self.devices.iter().any(|d| &d.id == id)
    }

    /// Trusted for sync: paired, confirmed, and no pairing of it in flight.
    pub fn trusts(&self, id: &EndpointId) -> bool {
        self.contains(id) && !self.is_pending(id)
    }

    /// A pairing of `id` waits for the other device's confirmation.
    pub fn is_pending(&self, id: &EndpointId) -> bool {
        self.pending.iter().any(|d| &d.id == id)
    }

    /// The generation of the pending pairing of `id`, if one is in flight.
    pub fn pending_generation(&self, id: &EndpointId) -> Option<u64> {
        self.pending
            .iter()
            .find(|p| &p.id == id)
            .map(|p| p.generation)
    }

    /// Marks a pairing of `id` as in flight and returns its generation: the
    /// one already pending (renamed to `name`), or `fresh` if none is. A
    /// confirmed entry of it stays as it is until [`Paired::confirm`].
    pub fn set_pending(&mut self, id: EndpointId, name: &str, fresh: u64) -> u64 {
        let generation = self.pending_generation(&id).unwrap_or(fresh);
        self.pending.retain(|p| p.id != id);
        self.pending.push(Pending {
            id,
            name: name.to_owned(),
            generation,
        });
        generation
    }

    /// Makes the pending pairing of `id` of `generation` a confirmed one under
    /// `name`; `false` (nothing changed) if none of that generation is
    /// pending, e.g. it was forgotten meanwhile (and maybe saved again since).
    /// `still_open`: another attempt of the same generation is still in
    /// flight, so the pending mark stays (untrusted until that one ends too).
    pub fn confirm(
        &mut self,
        id: EndpointId,
        name: &str,
        generation: u64,
        still_open: bool,
    ) -> bool {
        if self.pending_generation(&id) != Some(generation) {
            return false;
        }
        self.add(id, name);
        if !still_open {
            self.pending.retain(|p| p.id != id);
        }
        true
    }

    /// Ends the pending pairing of `id` of `generation` (taken back); a
    /// confirmed entry from before stays as it is. `false` if none of that
    /// generation was pending.
    pub fn drop_pending(&mut self, id: &EndpointId, generation: u64) -> bool {
        if self.pending_generation(id) != Some(generation) {
            return false;
        }
        self.pending.retain(|p| &p.id != id);
        true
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

/// Held while this device's engine runs: a second `clipd sync`, `clipd pair` or
/// tray app on the same device would fight over the same device key.
pub struct Lock {
    _file: fs::File,
}

/// Takes the device lock, or fails if another clipmesh is running here.
pub fn lock(dir: &Path) -> anyhow::Result<Lock> {
    let path = dir.join("clipmesh.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { _file: file }),
        Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
            "clipmesh is already running on this device (clipd sync, clipd pair or the app) - stop it first"
        ),
        Err(fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot lock {}", path.display()))
        }
    }
}

/// Per-device settings (the tray app's checkboxes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// "Also sync passwords".
    pub passwords: bool,
}

impl Settings {
    const FILE: &str = "settings.txt";

    /// Reads the settings; missing file or unknown lines = defaults.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(Self::FILE);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        Ok(Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            if let Some(v) = line.trim().strip_prefix("passwords=") {
                s.passwords = v.trim() == "on";
            }
        }
        s
    }

    /// Writes the settings (owner-only file).
    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let on = if self.passwords { "on" } else { "off" };
        write_private(&dir.join(Self::FILE), &format!("passwords={on}\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_is_refused() {
        let dir = std::env::temp_dir().join(format!("clipmesh-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let first = lock(&dir).unwrap();
        let err = lock(&dir).err().expect("second lock must fail");
        assert!(format!("{err:#}").contains("already running"), "{err:#}");
        drop(first);
        assert!(lock(&dir).is_ok(), "free again once the first one stopped");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip_and_defaults() {
        assert_eq!(Settings::parse(""), Settings::default());
        assert!(Settings::parse("passwords=on\n").passwords);
        assert!(!Settings::parse("passwords=yes\njunk\n").passwords);
        let dir = std::env::temp_dir().join(format!("clipmesh-set-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(Settings::load(&dir).unwrap(), Settings::default());
        Settings { passwords: true }.save(&dir).unwrap();
        assert!(Settings::load(&dir).unwrap().passwords);
        let _ = fs::remove_dir_all(&dir);
    }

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
        let p = Paired::parse(&format!(
            "not-a-key Evil\n\n   \npending\npending junk x\npending:x {} y\npending:1 junk\n",
            id(1)
        ));
        assert!(p.devices.is_empty() && p.pending.is_empty());
    }

    /// Sol, 2d.3 review: a pending pairing is never trusted, survives a round
    /// trip (so an unrelated update keeps it), blocks a confirmed entry of the
    /// same device, goes with a forget, and older versions skip its line.
    #[test]
    fn pending_pairings_are_kept_but_never_trusted() {
        let mut p = Paired::default();
        p.add(id(1), "Mac");
        assert_eq!(p.set_pending(id(1), "New Mac", 7), 7); // re-pair in flight
        assert_eq!(p.set_pending(id(2), "Phone", 8), 8); // first pairing in flight
        assert_eq!(p.set_pending(id(2), "Phone", 9), 8, "joins the pending one");
        let mut back = Paired::parse(&p.render());
        assert!(back.contains(&id(1)) && !back.trusts(&id(1)));
        assert_eq!(back.name(&id(1)), "Mac");
        assert!(!back.contains(&id(2)) && !back.trusts(&id(2)));
        assert!(back.is_pending(&id(2)));
        assert_eq!(back.pending_generation(&id(2)), Some(8));
        // What an older version keeps: the lines that start with a key.
        let old: Vec<String> = p
            .render()
            .lines()
            .filter(|l| l.split(' ').next().unwrap().parse::<EndpointId>().is_ok())
            .map(str::to_owned)
            .collect();
        assert_eq!(old, vec![format!("{} Mac", id(1))]);
        assert!(!back.confirm(id(2), "Phone", 9, false), "other generation");
        assert!(!back.drop_pending(&id(2), 9), "other generation");
        assert!(back.confirm(id(2), "Phone", 8, false));
        assert!(back.trusts(&id(2)));
        assert!(
            !back.confirm(id(2), "Phone", 8, false),
            "nothing pending any more"
        );
        assert_eq!(
            back.remove("new mac"),
            1,
            "a forget ends a pending pairing too"
        );
        assert!(!back.contains(&id(1)) && !back.is_pending(&id(1)));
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
    fn concurrent_updates_are_not_lost() {
        let d = std::env::temp_dir().join(format!("clipmesh-upd-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (1..=8u8)
            .map(|n| {
                let d = d.clone();
                std::thread::spawn(move || {
                    Paired::update(&d, |l| {
                        l.add(id(n), &format!("dev{n}"));
                        ((), true)
                    })
                    .unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(Paired::load(&d).unwrap().devices.len(), 8);
        let gone = Paired::update(&d, |l| (l.remove("dev3"), true)).unwrap();
        assert_eq!(gone, 1);
        assert!(!Paired::load(&d).unwrap().contains(&id(3)));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn concurrent_first_runs_share_one_key() {
        let d = std::env::temp_dir().join(format!("clipmesh-key2-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let d = d.clone();
                std::thread::spawn(move || device_key(&d).unwrap().public())
            })
            .collect();
        let keys: std::collections::HashSet<_> =
            threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(keys.len(), 1, "every first run must get the same key");
        assert_eq!(
            device_key(&d).unwrap().public(),
            *keys.iter().next().unwrap()
        );
        fs::remove_dir_all(&d).unwrap();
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
