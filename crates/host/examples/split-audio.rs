//! The game audio path as the Windows service has it, for measuring what a browser gets out of it:
//! the media side and the network side of [`ws_host::split`] in two processes with a named pipe
//! between them, and a signal from a file in place of captured audio. Nothing is captured, injected
//! or played. Driven by `web/test/lib/audio.js`.
//!
//! `split-audio <port> <web root> <signal> <kb/s> <frame ms> <lead ms> auto [video kb/s
//! [ceiling b/s [still ms]]]`: the same arguments, output and stdin as
//! `crates/transport/examples/audio_path.rs`, which has the same path without the bridge. Only
//! `auto`: the redundancy override does not cross the bridge.
//!
//! Unlike the service, both processes run as this user, unsandboxed. As in the host, signaling
//! listens on every address; media only on 127.0.0.1.

#[cfg(windows)]
#[path = "../../transport/examples/support/audio_source.rs"]
mod audio_source;

#[cfg(windows)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [half, pipe, args @ ..] if half == split::MEDIA_HALF => split::media_half(pipe, args).await,
        args => split::network_half(args).await,
    }
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("split-audio needs Windows named pipes")
}

#[cfg(windows)]
mod split {
    use std::process::Stdio;
    use std::time::Duration;

    use anyhow::{Context, anyhow};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use tokio::sync::mpsc;
    use ws_host::options::ServeOptions;
    use ws_host::serve::{Command, Event};
    use ws_signaling::Notice;

    use crate::audio_source::{self, Args};

    /// The child's first argument.
    pub const MEDIA_HALF: &str = "media-half";
    /// The service's link has the same (`LINK_BUFFER` in service/launch.rs).
    const PIPE_BUFFER: u32 = 1 << 20;

    fn parse(args: &[String]) -> anyhow::Result<Args> {
        let args = Args::parse(args).map_err(|e| anyhow!(e))?;
        anyhow::ensure!(
            args.force.is_none(),
            "only auto mode: the redundancy override does not cross the bridge"
        );
        Ok(args)
    }

    pub async fn network_half(args: &[String]) -> anyhow::Result<()> {
        let parsed = parse(args)?;
        let data_dir = std::env::temp_dir().join(format!("ws-split-audio-{}", std::process::id()));
        let path = |p: &std::path::Path| p.to_str().map(String::from).context("path not UTF-8");
        let opts = ServeOptions::parse(&[
            "--port".into(),
            parsed.port.to_string(),
            "--ip".into(),
            "127.0.0.1".into(),
            "--no-ice-tcp".into(),
            "--pair".into(),
            "--data-dir".into(),
            path(&data_dir)?,
            "--web-root".into(),
            path(&parsed.web_root)?,
        ])?;

        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| anyhow!("random pipe name: {e}"))?;
        let pipe = format!(r"\\.\pipe\ws-split-audio-{:032x}", u128::from_le_bytes(id));
        let link = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .in_buffer_size(PIPE_BUFFER)
            .out_buffer_size(PIPE_BUFFER)
            .create(&pipe)
            .context("create the link pipe")?;
        // It inherits stdin and stdout: the child is the end that is driven.
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .arg(MEDIA_HALF)
            .arg(&pipe)
            .args(args)
            .stdin(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("start the media half")?;
        tokio::select! {
            r = link.connect() => r.context("connect the link pipe")?,
            status = child.wait() => anyhow::bail!("the media half ended early: {}", status?),
        }
        let result = ws_host::split::serve_network(opts, link).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        // The certificate and pairing are only good for this run. Failing to remove them must not hide
        // why the host stopped.
        let removed = std::fs::remove_dir_all(&data_dir)
            .with_context(|| format!("remove {}", data_dir.display()));
        result.and(removed)
    }

    pub async fn media_half(pipe: &str, args: &[String]) -> anyhow::Result<()> {
        let args = parse(args)?;
        let link = ClientOptions::new()
            .open(pipe)
            .context("open the link pipe")?;
        let (commands, commands_rx) = mpsc::channel(8);
        let (events_tx, mut events) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                match e {
                    Event::Started { port, .. } => {
                        println!("LISTENING https://127.0.0.1:{port}")
                    }
                    Event::Notice(Notice::PairingCode { code, .. }) => {
                        println!("PAIRING_CODE {code}")
                    }
                    Event::Error(e) => println!("FAILED {e}"),
                    _ => {}
                }
            }
        });
        ws_host::split::serve_source(link, commands_rx, events_tx, |transport, events| {
            // The network half starts at the transport's default, as the service's does.
            if let Some(bps) = args.max_bitrate() {
                transport.set_max_bitrate(bps);
            }
            let quit = move || {
                let _ = commands.blocking_send(Command::Quit);
            };
            audio_source::run(args, transport, events, quit)
        })
        .await
    }
}
