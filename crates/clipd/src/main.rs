//! clipd — the clipmesh command-line tool and (later) background daemon.

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use core_net::{LineReceiver, Node};
use iroh::EndpointId;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "usage: clipd --version | clipd listen | clipd send <connection-code>";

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
