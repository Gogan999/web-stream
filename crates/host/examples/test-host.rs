//! A headless host for tests and development: the host with commands typed on stdin and its events
//! printed on stdout.
//!
//! `--synthetic[=N]` (feature `synthetic`): N fake displays of stamped, software-encoded frames in
//! place of screen capture, with a beep for game audio and a level meter for the mic.

use std::io::{BufRead, IsTerminal};

use tokio::sync::mpsc;
use ws_host::console::{CONSOLE_HELP, Line, describe, pairing_link_line, parse_line};
use ws_host::options::{self, ServeOptions};
use ws_host::serve::{self, Command, Event};

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|a| a == ws_host::clipboard::HELPER_ARG)
    {
        std::process::exit(ws_host::clipboard::helper_main());
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|a| a == ws_host::display_mode::HELPER_ARG)
    {
        std::process::exit(ws_host::display_mode::helper_main());
    }
    ws_host::logging::init(
        tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal()),
    );
    // Accepted for old scripts: `test-host serve [options]`.
    if args.first().is_some_and(|a| a == "serve") {
        args.remove(0);
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", options::USAGE);
        return Ok(());
    }
    let network_half = args.first().is_some_and(|a| a == NETWORK_HALF);
    if network_half {
        args.remove(0);
    }
    if let Some(i) = args.iter().position(|a| a.starts_with("--synthetic")) {
        let flag = args.remove(i);
        let displays = match flag.strip_prefix("--synthetic=") {
            Some(n) => n.parse()?,
            None if flag == "--synthetic" => 2,
            None => anyhow::bail!("unknown option {flag}"),
        };
        enable_synthetic(displays)?;
    }
    let split = args.iter().any(|a| a == "--split");
    args.retain(|a| a != "--split");
    let mut opts = ServeOptions::parse(&args)?;
    // A host whose media is for this PC alone keeps the page there too, so a test never listens on
    // the network and Windows never asks about the firewall. The network half comes by here as well.
    if !opts.ips.is_empty() && opts.ips.iter().all(|ip| ip.is_loopback()) {
        opts.bind_ip = std::net::Ipv4Addr::LOCALHOST.into();
    }
    let runtime = ws_host::footprint::multi_thread().build()?;
    if network_half {
        return runtime.block_on(split::network_half(opts));
    }
    runtime.block_on(run(opts, split.then_some(args)))
}

#[cfg(feature = "synthetic")]
fn enable_synthetic(displays: usize) -> anyhow::Result<()> {
    ws_capture::synthetic::enable(displays);
    #[cfg(not(windows))]
    ws_host::use_synthetic_audio();
    Ok(())
}

#[cfg(not(feature = "synthetic"))]
fn enable_synthetic(_: usize) -> anyhow::Result<()> {
    anyhow::bail!("--synthetic needs a test host built with --features synthetic")
}

/// The child's first argument under `--split`.
const NETWORK_HALF: &str = "network-half";

/// Runs the host, or with `split` (the serve arguments) its media side, with the network side in a
/// child process.
async fn run(opts: ServeOptions, split: Option<Vec<String>>) -> anyhow::Result<()> {
    let (commands, commands_rx) = mpsc::channel(8);
    let (events_tx, events) = mpsc::unbounded_channel();
    tokio::spawn(print_events(events));
    console(commands.clone());
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = commands.send(Command::Quit).await;
        }
    });
    match split {
        None => serve::serve(opts, commands_rx, events_tx).await,
        Some(args) => split::media_half(opts, &args, commands_rx, events_tx).await,
    }
}

#[cfg(unix)]
mod split {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use tokio::sync::mpsc;
    use ws_host::options::ServeOptions;
    use ws_host::serve::{Command, Event};

    /// Starts the network side as a child, its stdin one end of a socket pair, and serves the media
    /// side on the other.
    pub async fn media_half(
        opts: ServeOptions,
        args: &[String],
        commands: mpsc::Receiver<Command>,
        events: mpsc::UnboundedSender<Event>,
    ) -> anyhow::Result<()> {
        let (ours, theirs) = UnixStream::pair()?;
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .arg(super::NETWORK_HALF)
            .args(args)
            .stdin(OwnedFd::from(theirs))
            .kill_on_drop(true)
            .spawn()?;
        ours.set_nonblocking(true)?;
        let link = tokio::net::UnixStream::from_std(ours)?;
        let result = ws_host::split::serve_media(opts, link, commands, events).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        result
    }

    pub async fn network_half(opts: ServeOptions) -> anyhow::Result<()> {
        // SAFETY: stdin is the socket the parent handed over, and nothing else in this process uses
        // it.
        let link = unsafe { UnixStream::from_raw_fd(0) };
        link.set_nonblocking(true)?;
        let link = tokio::net::UnixStream::from_std(link)?;
        ws_host::split::serve_network(opts, link).await
    }
}

#[cfg(not(unix))]
mod split {
    use tokio::sync::mpsc;
    use ws_host::options::ServeOptions;
    use ws_host::serve::{Command, Event};

    pub async fn media_half(
        _: ServeOptions,
        _: &[String],
        _: mpsc::Receiver<Command>,
        _: mpsc::UnboundedSender<Event>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("--split needs Unix; the Windows service splits the host itself")
    }

    pub async fn network_half(_: ServeOptions) -> anyhow::Result<()> {
        anyhow::bail!("--split needs Unix")
    }
}

async fn print_events(mut events: mpsc::UnboundedReceiver<Event>) {
    while let Some(e) = events.recv().await {
        if let Some(line) = pairing_link_line(&e) {
            println!("{line}");
        }
        if let Some(text) = describe(e) {
            println!("{text}");
        }
    }
}

/// Reads commands typed on stdin.
fn console(commands: mpsc::Sender<Command>) {
    std::thread::Builder::new()
        .name("ws-console".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let cmd = match parse_line(&line) {
                    Line::Command(cmd) => cmd,
                    Line::Empty => continue,
                    Line::Help => {
                        println!("{CONSOLE_HELP}");
                        continue;
                    }
                };
                if commands.blocking_send(cmd).is_err() {
                    break;
                }
            }
        })
        .expect("spawn console thread");
}
