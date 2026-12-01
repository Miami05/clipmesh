//! clipd — the clipmesh command-line tool and (later) background daemon.

mod sensitive;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use core_clip::Clipboard;
use core_clip::sync::{DEFAULT_POLL, run_sync};
use core_net::{LineReceiver, Node};
use iroh::EndpointId;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "usage: clipd --version | clipd listen | clipd send <connection-code> | clipd sync [<connection-code>] | clipd check-clipboard";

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
        ["sync"] => sync_wait().await,
        ["sync", code] => match code.parse::<EndpointId>() {
            Ok(id) => sync_connect(id).await,
            Err(_) => {
                eprintln!("invalid connection code");
                return ExitCode::from(1);
            }
        },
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
}

impl SystemClipboard {
    fn open() -> anyhow::Result<Self> {
        let cb = arboard::Clipboard::new()
            .map_err(|e| anyhow::anyhow!("cannot open the clipboard: {e}"))?;
        Ok(Self {
            cb,
            source: sensitive::SourceTracker::default(),
        })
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
        // Another app (e.g. a Windows clipboard manager) may hold the clipboard
        // for a moment: retry a few times before giving up.
        let mut last_err = None;
        for attempt in 0..5u64 {
            match self.cb.set_text(text.to_owned()) {
                Ok(()) => return Ok(()),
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
}

/// Waits for a peer, then keeps both clipboards in sync. Accepts the next peer
/// after one leaves.
async fn sync_wait() -> anyhow::Result<()> {
    let node = Node::bind(true).await?;
    eprintln!("connecting to the network...");
    node.online().await?;
    writeln!(std::io::stdout(), "connection code: {}", node.id())?;
    eprintln!("waiting for the other computer: run  clipd sync <code>  there");
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = SystemClipboard::open()?;
    while let Some(pending) = node.accept().await {
        match pending.clip_channel().await {
            Ok((tx, rx)) => {
                let peer = tx.peer();
                eprintln!("syncing with {peer} - copy something on either computer");
                match run_sync(&mut clip, tx, rx, DEFAULT_POLL).await {
                    Ok(()) => eprintln!("stopped syncing with {peer}"),
                    Err(e) => eprintln!("sync with {peer} ended: {e:#}"),
                }
            }
            Err(e) => eprintln!("connection failed: {e:#}"),
        }
    }
    Ok(())
}

/// Connects to a waiting peer and keeps both clipboards in sync.
async fn sync_connect(id: EndpointId) -> anyhow::Result<()> {
    let clip = SystemClipboard::open()?;
    let node = Node::bind(true).await?;
    let (tx, rx) = node.connect_clip(id).await?;
    eprintln!("syncing - copy something on either computer (Ctrl+C here to stop)");
    let result = tokio::select! {
        r = run_sync(clip, tx, rx, DEFAULT_POLL) => r,
        // Ctrl+C: close the connection properly so the other side can accept a
        // new connection right away instead of waiting for a timeout.
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    node.close().await;
    result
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
