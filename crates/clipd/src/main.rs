//! clipd — the clipmesh command-line tool and (later) background daemon.

mod pair;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use core_app::clipboard::SystemClipboard;
use core_app::{config, engine, printable};
use core_clip::Clipboard;
use core_clip::sync::DEFAULT_POLL;
use core_net::{LineReceiver, Node};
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
        ["devices"] => devices().await,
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
    if let Some(app) = clip.source_app() {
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

/// Lists the paired devices and the clipmesh devices on this network. Looks for
/// a few seconds without announcing itself, so it also works while sync runs.
async fn devices() -> anyhow::Result<()> {
    let dir = config::dir()?;
    let list = config::Paired::load(&dir)?;
    // Sync on this same computer announces this device: not a neighbour.
    let me = config::device_key(&dir)?.public();
    eprintln!("looking for devices on this network (3 s)...");
    let node = Node::bind(false).await?;
    let seen = match node.nearby(false) {
        Ok(nearby) => {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let mut seen = nearby.watch().borrow().clone();
            seen.remove(&me);
            drop(nearby);
            seen
        }
        Err(e) => {
            eprintln!("{e:#}");
            Default::default()
        }
    };
    node.close().await;
    let mut out = std::io::stdout().lock();
    if list.devices.is_empty() {
        writeln!(out, "no paired devices - run  clipd pair")?;
    }
    for d in engine::device_states(&list, None, None, &seen) {
        let state = match d.state {
            engine::DeviceState::Connected => "connected",
            engine::DeviceState::Nearby => "nearby",
            engine::DeviceState::NotNearby => "not nearby",
            engine::DeviceState::NearbyUnpaired => "nearby, not paired",
        };
        writeln!(out, "{:<24} {:<20} {}", printable(&d.name), state, d.id)?;
    }
    Ok(())
}

/// Removes a paired device (e.g. a lost phone): it can no longer connect.
fn forget(who: &str) -> anyhow::Result<()> {
    let dir = config::dir()?;
    let n = config::Paired::update(&dir, |list| {
        let n = list.remove(who);
        (n, n > 0)
    })?;
    if n == 0 {
        anyhow::bail!("no paired device called {who} - see  clipd devices");
    }
    writeln!(std::io::stdout(), "forgot {n} device(s)")?;
    Ok(())
}

/// Keeps the clipboard in sync with paired devices until Ctrl+C.
async fn sync(passwords: bool) -> anyhow::Result<()> {
    let dir = config::dir()?;
    let paired = config::Paired::load(&dir)?;
    if paired.devices.is_empty() {
        anyhow::bail!(
            "no paired devices yet - run  clipd pair  on one device and  clipd pair <code>  on the other"
        );
    }
    if passwords {
        eprintln!(
            "passwords: ON - copied passwords are sent too (only to devices that also use  \
             --with-passwords ) and cleared there after 30 s"
        );
    }
    let names: Vec<String> = paired.devices.iter().map(|d| printable(&d.name)).collect();
    eprintln!("waiting for {} (Ctrl+C to stop)", names.join(", "));
    // A fixed password setting: the app's saved choice is neither read nor
    // changed by the CLI.
    let (handle, status_rx) = engine::start(dir, engine::Options::sync_cli(passwords))?;
    let report = tokio::spawn(report_devices(status_rx));
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = handle.stopped() => {}
    }
    let result = handle.stop().await;
    report.abort();
    result.map_err(|e| anyhow::anyhow!("{e}"))
}

/// Prints the device list whenever someone appears, leaves, connects or
/// disconnects.
async fn report_devices(mut status: tokio::sync::watch::Receiver<engine::Status>) {
    let mut last = String::new();
    while status.changed().await.is_ok() {
        let line = status
            .borrow_and_update()
            .devices
            .iter()
            .map(|d| {
                let state = match d.state {
                    engine::DeviceState::Connected => "connected",
                    engine::DeviceState::Nearby => "nearby",
                    engine::DeviceState::NotNearby => "not nearby",
                    engine::DeviceState::NearbyUnpaired => "nearby, not paired",
                };
                format!("{} ({state})", printable(&d.name))
            })
            .collect::<Vec<_>>()
            .join(", ");
        if line != last && !line.is_empty() {
            eprintln!("devices: {line}");
            last = line;
        }
    }
}
