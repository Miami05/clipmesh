//! clipd — the clipmesh command-line tool and (later) background daemon.

use std::ffi::OsString;
use std::process::ExitCode;

use core_net::Node;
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

/// Prints a connection code, then prints every line any sender sends.
async fn listen() -> anyhow::Result<()> {
    let node = Node::bind(true).await?;
    eprintln!("connecting to the network…");
    node.online().await;
    println!("connection code: {}", node.id());
    loop {
        let mut rx = match node.accept().await {
            Ok(rx) => rx,
            Err(e) => {
                eprintln!("connection failed: {e:#}");
                continue;
            }
        };
        let peer = rx.peer();
        eprintln!("connected: {peer}");
        loop {
            match rx.next().await {
                Ok(Some(line)) => println!("{line}"),
                Ok(None) => break,
                Err(e) => {
                    eprintln!("receive error: {e:#}");
                    break;
                }
            }
        }
        eprintln!("disconnected: {peer}");
    }
}

/// Connects to `id` and sends each line typed on stdin.
async fn send(id: EndpointId) -> anyhow::Result<()> {
    let node = Node::bind(true).await?;
    let mut tx = node.connect(id).await?;
    eprintln!("connected — type lines, end with Ctrl+Z (Windows) or Ctrl+D (Mac/Linux)");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        tx.send(&line).await?;
    }
    tx.finish().await?;
    node.close().await;
    Ok(())
}
