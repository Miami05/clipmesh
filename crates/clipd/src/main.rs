//! clipd — the clipmesh command-line tool and (later) background daemon.

mod config;
mod pair;
mod sensitive;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use core_clip::Clipboard;
use core_clip::sync::{DEFAULT_POLL, SyncOptions, run_sync_with};
use core_net::{ClipRx, ClipTx, LineReceiver, Node};
use iroh::EndpointId;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "usage: clipd pair | clipd pair [<connection-code>] <6-digit-code> | clipd sync [--with-passwords] | clipd devices | clipd forget <name-or-code> | clipd check-clipboard | clipd listen | clipd send <connection-code> | clipd --version";

#[tokio::main]
async fn main() -> ExitCode {
    // args_os: never panic on arguments that are not valid Unicode.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let result = match args.as_slice() {
        ["--version"] => {
            println!("clipd {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        ["listen"] => listen().await,
        ["send", code] => match code.parse::<EndpointId>() {
            Ok(id) => send(id).await,
            Err(_) => {
                eprintln!("invalid connection code");
                return ExitCode::from(1);
            }
        },
        ["check-clipboard"] => check_clipboard().await,
        ["pair"] => pair::host().await,
        ["pair", pin] => pair::join(None, pin).await,
        ["pair", code, pin] => match code.parse::<EndpointId>() {
            Ok(id) => pair::join(Some(id), pin).await,
            Err(_) => {
                eprintln!("invalid connection code");
                return ExitCode::from(1);
            }
        },
        ["sync"] => sync(false).await,
        ["sync", "--with-passwords"] => sync(true).await,
        ["devices"] => devices(),
        ["forget", who] => forget(who),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

/// Makes peer text safe to print: control characters (including terminal escape
/// sequences) are shown escaped instead of being executed by the terminal.
fn printable(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Prints a connection code, then prints every line any sender sends.
async fn listen() -> anyhow::Result<()> {
    let node = Node::bind(true).await?;
    eprintln!("connecting to the network...");
    node.online().await?;
    writeln!(std::io::stdout(), "connection code: {}", node.id())?;
    // Each sender gets its own task, so one slow or silent peer cannot block others.
    while let Some(pending) = node.accept().await {
        tokio::spawn(async move {
            match pending.receiver().await {
                Ok(rx) => {
                    if let Err(e) = print_lines(rx).await {
                        eprintln!("receive error: {e:#}");
                    }
                }
                Err(e) => eprintln!("connection failed: {e:#}"),
            }
        });
    }
    Ok(())
}

async fn print_lines(mut rx: LineReceiver) -> anyhow::Result<()> {
    let peer = rx.peer();
    eprintln!("connected: {peer}");
    while let Some(line) = rx.next().await? {
        // Fallible write: a closed stdout pipe ends this peer instead of panicking.
        writeln!(std::io::stdout().lock(), "{}", printable(&line))?;
    }
    eprintln!("disconnected: {peer}");
    Ok(())
}

/// Connects to `id` and sends each line typed on stdin.
async fn send(id: EndpointId) -> anyhow::Result<()> {
    let node = Node::bind(true).await?;
    let mut tx = node.connect(id).await?;
    eprintln!("connected - type lines, end with Ctrl+Z (Windows) or Ctrl+D (Mac/Linux)");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        tx.send(&line).await?;
    }
    tx.finish().await?;
    node.close().await;
    Ok(())
}

/// Diagnostic: waits for the next copy and says whether sync would send it.
async fn check_clipboard() -> anyhow::Result<()> {
    let mut clip = SystemClipboard::open()?;
    let start = clip.change_token();
    // Remember the app in front now, so only the next copy is attributed.
    let now_sensitive = clip.is_sensitive();
    if start.is_some() {
        eprintln!("copy something now (waiting up to 60 s)...");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        while clip.change_token() == start {
            if tokio::time::Instant::now() > deadline {
                anyhow::bail!("nothing was copied within 60 s");
            }
            // Same pace as sync, so the verdict matches what sync would do.
            tokio::time::sleep(DEFAULT_POLL).await;
        }
    }
    let sensitive = if start.is_some() {
        clip.is_sensitive()
    } else {
        now_sensitive
    };
    if let Some(app) = clip.source.app() {
        writeln!(std::io::stdout(), "copied in: {app}")?;
    }
    let verdict = if sensitive {
        "sensitive - would NOT be sent"
    } else {
        "normal - would be sent"
    };
    writeln!(std::io::stdout(), "current clip: {verdict}")?;
    Ok(())
}

/// The real system clipboard (text only).
struct SystemClipboard {
    cb: arboard::Clipboard,
    /// Which app the current clip was copied in (Apple Passwords adds no marker).
    source: sensitive::SourceTracker,
    /// Hash of the last password received from a peer, so it can be cleared when
    /// sync stops even if the 30 s timer did not run out yet.
    secret: Option<blake3::Hash>,
}

impl SystemClipboard {
    fn open() -> anyhow::Result<Self> {
        let cb = arboard::Clipboard::new()
            .map_err(|e| anyhow::anyhow!("cannot open the clipboard: {e}"))?;
        Ok(Self {
            cb,
            source: sensitive::SourceTracker::default(),
            secret: None,
        })
    }

    /// Writes `text`, retrying while another app (e.g. a Windows clipboard
    /// manager) holds the clipboard for a moment. `secret` marks it so clipboard
    /// history, cloud clipboard and clipboard managers skip it.
    fn write(&mut self, text: &str, secret: bool) -> anyhow::Result<()> {
        let mut last_err = None;
        for attempt in 0..5u64 {
            match set_marked(self.cb.set(), secret).text(text.to_owned()) {
                Ok(()) => {
                    // Hash what the clipboard really holds (Windows cuts at NUL),
                    // so the clean-up on exit recognises it.
                    self.secret = secret.then(|| {
                        let now = self.cb.get_text().unwrap_or_else(|_| text.to_owned());
                        blake3::hash(now.as_bytes())
                    });
                    return Ok(());
                }
                Err(arboard::Error::ClipboardOccupied) => {
                    last_err = Some(arboard::Error::ClipboardOccupied);
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                }
                Err(e) => return Err(anyhow::anyhow!("cannot write the clipboard: {e}")),
            }
        }
        Err(anyhow::anyhow!(
            "cannot write the clipboard: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    /// Clears a received password that is still on the clipboard (sync stopping).
    /// Retries a few times while another app holds the clipboard.
    fn wipe_secret(&mut self) {
        let Some(h) = self.secret else { return };
        for attempt in 0..5u64 {
            let token = sensitive::change_token();
            match self.cb.get_text() {
                Ok(t) if blake3::hash(t.as_bytes()) == h => {}
                Ok(_) | Err(arboard::Error::ContentNotAvailable) => {
                    self.secret = None; // replaced or emptied
                    return;
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                    continue;
                }
            }
            if sensitive::change_token() != token {
                continue; // a new copy arrived: look again
            }
            if self.cb.clear().is_ok() {
                self.secret = None;
                eprintln!("cleared the received password from the clipboard");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
        }
        eprintln!("could not clear the received password - clear the clipboard yourself");
    }
}

/// Adds the platform's "do not keep this" markers to a clipboard write.
fn set_marked(set: arboard::Set<'_>, secret: bool) -> arboard::Set<'_> {
    if !secret {
        return set;
    }
    #[cfg(windows)]
    {
        use arboard::SetExtWindows;
        set.exclude_from_history()
            .exclude_from_cloud()
            .exclude_from_monitoring()
    }
    #[cfg(target_os = "macos")]
    {
        use arboard::SetExtApple;
        set.exclude_from_history()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use arboard::SetExtLinux;
        set.exclude_from_history()
    }
}

impl Clipboard for SystemClipboard {
    fn is_sensitive(&mut self) -> bool {
        // Both checks always run, so the tracker sees every change.
        let marked = sensitive::current_clip_is_sensitive();
        let from_password_app = self
            .source
            .update(sensitive::change_token(), sensitive::frontmost_app);
        marked || from_password_app
    }

    fn change_token(&mut self) -> Option<u64> {
        sensitive::change_token()
    }

    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        match self.cb.get_text() {
            Ok(t) => Ok(Some(t)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("cannot read the clipboard: {e}")),
        }
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, false)
    }

    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, true)
    }

    fn clear(&mut self) -> anyhow::Result<()> {
        // Forget the password only once it is really gone, so the exit wipe can
        // still try if this fails.
        self.cb
            .clear()
            .map_err(|e| anyhow::anyhow!("cannot clear the clipboard: {e}"))?;
        self.secret = None;
        Ok(())
    }
}

/// Lists the paired devices.
fn devices() -> anyhow::Result<()> {
    let list = config::Paired::load(&config::dir()?)?;
    let mut out = std::io::stdout().lock();
    if list.devices.is_empty() {
        writeln!(out, "no paired devices - run  clipd pair")?;
    }
    for d in &list.devices {
        writeln!(out, "{}  {}", printable(&d.name), d.id)?;
    }
    Ok(())
}

/// Removes a paired device (e.g. a lost phone): it can no longer connect.
fn forget(who: &str) -> anyhow::Result<()> {
    let dir = config::dir()?;
    let mut list = config::Paired::load(&dir)?;
    match list.remove(who) {
        0 => anyhow::bail!("no paired device called {who} - see  clipd devices"),
        n => {
            list.save(&dir)?;
            writeln!(std::io::stdout(), "forgot {n} device(s)")?;
            Ok(())
        }
    }
}

/// Keeps the clipboard in sync with paired devices, one at a time; unknown
/// devices are refused. Runs until Ctrl+C.
async fn sync(passwords: bool) -> anyhow::Result<()> {
    let dir = config::dir()?;
    let paired = config::Paired::load(&dir)?;
    if paired.devices.is_empty() {
        anyhow::bail!(
            "no paired devices yet - run  clipd pair  on one device and  clipd pair <code>  on the other"
        );
    }
    let node = Node::bind_with(Some(config::device_key(&dir)?), true).await?;
    eprintln!("connecting to the network...");
    node.online().await?;
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = SystemClipboard::open()?;
    let names: Vec<String> = paired.devices.iter().map(|d| printable(&d.name)).collect();
    if passwords {
        eprintln!(
            "passwords: ON - copied passwords are sent too (only to devices that also use  \
             --with-passwords ) and cleared there after 30 s"
        );
    }
    eprintln!("waiting for {} (Ctrl+C to stop)", names.join(", "));
    let opts = SyncOptions {
        poll: DEFAULT_POLL,
        passwords,
        ..SyncOptions::default()
    };
    let result = tokio::select! {
        r = serve(&node, &dir, &mut clip, opts) => r,
        // Ctrl+C: close connections properly so the other side notices at once.
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    // Stopping (even by Ctrl+C) must not leave a received password behind.
    clip.wipe_secret();
    node.close().await;
    result
}

/// Pause before dialling the paired devices again.
const REDIAL: std::time::Duration = std::time::Duration::from_secs(5);

async fn serve(
    node: &Node,
    dir: &std::path::Path,
    clip: &mut SystemClipboard,
    opts: SyncOptions,
) -> anyhow::Result<()> {
    let me = node.endpoint_id();
    let mut round = 0usize;
    loop {
        // Re-read the list every time: a device removed with  clipd forget  (or
        // newly paired) counts at once, without restarting sync.
        let paired = config::Paired::load(dir)?;
        // Of two paired devices, the one with the smaller key dials and the other
        // waits, so they never open two connections to each other.
        let dial: Vec<EndpointId> = paired
            .devices
            .iter()
            .map(|d| d.id)
            .filter(|id| me.as_bytes() < id.as_bytes())
            .collect();
        round = round.wrapping_add(1);
        let (tx, rx) = {
            // Pinned outside the accept loop, so incoming attempts (even refused
            // ones) do not restart the dialling; dropped before the session starts.
            let mut dialing = std::pin::pin!(dial_any(node, &dial, round));
            loop {
                tokio::select! {
                    pending = node.accept() => {
                        let Some(pending) = pending else { return Ok(()) };
                        let fresh = config::Paired::load(dir)?;
                        match pending.clip_channel_from(|id| fresh.contains(id)).await {
                            Ok(ch) => break ch,
                            Err(e) => eprintln!("{}", printable(&format!("{e:#}"))),
                        }
                    }
                    ch = &mut dialing => break ch,
                }
            }
        };
        let peer_id = tx.peer_id();
        // Check again right before syncing: the device may have been forgotten
        // while we were dialling it.
        let now = config::Paired::load(dir)?;
        if !now.contains(&peer_id) {
            tx.close();
            continue;
        }
        let peer = printable(&now.name(&peer_id));
        let link = tx.link();
        eprintln!("syncing with {peer} - copy something on either device");
        let result = tokio::select! {
            r = run_sync_with(&mut *clip, tx, rx, opts) => r,
            _ = forgotten(dir, peer_id) => {
                eprintln!("{peer} was removed from the paired devices - stopped syncing with it");
                Ok(())
            }
        };
        // The forgotten branch drops the session before it can clean up.
        clip.wipe_secret();
        match result {
            Ok(()) => eprintln!("stopped syncing with {peer}"),
            Err(_) if link.was_refused() => {
                eprintln!("{peer} does not know this device any more - pair again with  clipd pair")
            }
            Err(e) => eprintln!("lost {peer}: {}", printable(&format!("{e:#}"))),
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Resolves once `id` is no longer in the paired list (checked every 2 s).
async fn forgotten(dir: &std::path::Path, id: EndpointId) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if config::Paired::load(dir).is_ok_and(|p| !p.contains(&id)) {
            return;
        }
    }
}

/// Tries the devices this one should dial until one answers, starting with a
/// different device each round so one that keeps hanging up cannot starve the
/// others. Never returns if there is nobody to dial (the other side dials us).
async fn dial_any(node: &Node, dial: &[EndpointId], round: usize) -> (ClipTx, ClipRx) {
    if dial.is_empty() {
        return std::future::pending().await;
    }
    let mut next = round % dial.len();
    loop {
        for _ in 0..dial.len() {
            let id = dial[next];
            next = (next + 1) % dial.len();
            if let Ok(ch) = node.connect_clip(id).await {
                return ch;
            }
        }
        tokio::time::sleep(REDIAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::printable;

    #[test]
    fn control_chars_are_escaped() {
        assert_eq!(printable("hi\u{1b}[2Jx"), "hi\\u{1b}[2Jx");
        assert_eq!(printable("tab\there"), "tab\\there");
        assert_eq!(printable("wörld 🌍"), "wörld 🌍");
    }
}
