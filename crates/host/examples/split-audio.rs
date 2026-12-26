//! The game audio path as the Windows service has it, for measuring what a browser gets out of it:
//! the media side and the network side of [`ws_host::split`] in two processes with a named pipe
//! between them, and a signal from a file in place of captured audio. Driven by
//! `web/test/lib/audio.js`.
//!
//! `split-audio <port> <web root> <signal> <kb/s> <frame ms> <lead ms> auto [video kb/s
//! [ceiling b/s [still ms [ppm:<n>|capture:<device>]]]]`: the same arguments, output and stdin as
//! `crates/transport/examples/audio_path.rs`, which has the same path without the bridge. Only
//! `auto`: the redundancy override does not cross the bridge.
//!
//! Nothing is captured, injected or played, unless `capture:<device>` asks for it. Then the media
//! side plays the signal into that output device and captures it as the host does a game's sound. It
//! must never be heard, nor anything else recorded: it refuses a device that is not known to be
//! virtual, is a default device, is in use or is not silent, and stops when that changes. The
//! settings are the same from the first packet on, as in the host: `lead ms` only says from where
//! packets count. `SOUND after_ms=<n>` is when the signal started, counted from the line on stdin,
//! and `UNDERRUNS <n>` how often the player itself ran dry.
//!
//! Both processes run on the service's runtime, [`ws_host::footprint::multi_thread`], because every
//! packet crosses the bridge on its workers: with one per core, lateness from having few would not
//! show. Unlike the service, both run as this user, unsandboxed. As in the host, signaling
//! listens on every address; media only on 127.0.0.1.

#[cfg(windows)]
#[path = "../../transport/examples/support/audio_source.rs"]
mod audio_source;
// Its features of the `windows` crate come with ws-audio.
#[cfg(windows)]
#[path = "../../audio/examples/support/wasapi.rs"]
mod wasapi;

// What pace.rs in `audio_source` looks for here.
#[cfg(windows)]
use ws_audio::{Result, convert, encode};

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    // As the service logs, listener for the bandwidth probes included: what that costs is heard here.
    ws_host::logging::init(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::io::stderr),
    );
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = ws_host::footprint::multi_thread().build()?;
    match args.as_slice() {
        [half, pipe, args @ ..] if half == split::MEDIA_HALF => {
            runtime.block_on(split::media_half(pipe, args))
        }
        args => runtime.block_on(split::network_half(args)),
    }
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("split-audio needs Windows named pipes")
}

#[cfg(windows)]
mod split {
    use std::ops::Range;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use anyhow::{Context, anyhow};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use tokio::runtime::Handle;
    use tokio::sync::mpsc;
    use ws_audio::{LoopbackCapture, LoopbackConfig};
    use ws_host::options::ServeOptions;
    use ws_host::serve::{Command, Event};
    use ws_proto::AudioPacket;
    use ws_signaling::Notice;
    use ws_transport::Transport;

    use crate::audio_source::{self, Args, Sent};
    use crate::wasapi::{self, AudioThread};

    /// The child's first argument.
    pub const MEDIA_HALF: &str = "media-half";
    /// The service's link has the same (`LINK_BUFFER` in service/launch.rs).
    const PIPE_BUFFER: u32 = 1 << 20;
    /// The host's has the same (media.rs).
    const AUDIO_QUEUE: usize = 32;

    fn parse(args: &[String]) -> anyhow::Result<Args> {
        let args = Args::parse(args).map_err(|e| anyhow!(e))?;
        anyhow::ensure!(
            args.force.is_none(),
            "only auto mode: the redundancy override does not cross the bridge"
        );
        Ok(args)
    }

    pub async fn network_half(args: &[String]) -> anyhow::Result<()> {
        // Without the signal, which only the other half sends: ten minutes of it are 230 MB.
        let Args { port, web_root, .. } = parse(args)?;
        let data_dir = std::env::temp_dir().join(format!("ws-split-audio-{}", std::process::id()));
        let path = |p: &std::path::Path| p.to_str().map(String::from).context("path not UTF-8");
        let opts = ServeOptions::parse(&[
            "--port".into(),
            port.to_string(),
            "--ip".into(),
            "127.0.0.1".into(),
            "--no-ice-tcp".into(),
            "--pair".into(),
            "--data-dir".into(),
            path(&data_dir)?,
            "--web-root".into(),
            path(&web_root)?,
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
        if let Some(device) = &args.device {
            // It takes 2 s, so not while the browser waits.
            let _thread = AudioThread::enter()?;
            wasapi::silent_device(device).map_err(|e| anyhow!(e))?;
        }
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
            let runtime = Handle::current();
            let send = move |transport: &Transport, args: &Args, redundant| match &args.device {
                Some(device) => send_captured(&runtime, device, transport, args, redundant),
                None => audio_source::send(transport, args, redundant),
            };
            audio_source::run(args, transport, events, send, quit)
        })
        .await
    }

    /// Plays the signal into `device` and sends what the capture makes of it, wired as in media.rs.
    fn send_captured(
        runtime: &Handle,
        device: &str,
        transport: &Transport,
        args: &Args,
        redundant: Arc<AtomicBool>,
    ) -> Result<(), audio_source::Error> {
        let asked = Instant::now();
        let _thread = AudioThread::enter()?;
        // Again: the browser took a while to connect.
        let id = wasapi::quiet_device(device)?.id;
        let (packets, mut captured) = mpsc::channel::<AudioPacket>(AUDIO_QUEUE);
        let config = LoopbackConfig {
            device: Some(device.into()),
            bitrate: args.bitrate,
            frame_ms: args.frame_ms,
            redundant,
        };
        let lead = args.lead as u64 / (48 * u64::from(args.frame_ms));
        let mut sent = Sent::new(args);
        // Now, as it takes a moment: the signal's time starts with the player.
        let sounds = wasapi::sounds(&args.samples);
        let forward = runtime.spawn({
            let transport = transport.clone();
            async move {
                while let Some(packet) = captured.recv().await {
                    sent.add(&packet, packet.sequence < lead);
                    transport.send_audio(packet);
                }
                sent
            }
        });
        let capture = LoopbackCapture::start(config, packets)?;
        let stop = AtomicBool::new(false);
        println!("SOUND after_ms={}", asked.elapsed().as_millis());
        let (played, guarded) = std::thread::scope(|s| {
            let player = s.spawn(|| play(&id, &args.samples, &sounds, &stop));
            let guarded = wasapi::guard(device, &stop, || player.is_finished());
            // At once, before the player is done: whatever else plays there is not ours to record.
            let capture = guarded.is_ok().then_some(capture);
            let played = player.join().unwrap();
            // The last of it is still on its way.
            std::thread::sleep(Duration::from_millis(300));
            drop(capture);
            (played, guarded)
        });
        guarded?;
        println!("UNDERRUNS {}", played?);
        // Its channel closed with the capture.
        runtime.block_on(forward)?.finish()
    }

    /// Plays the `sounds` in `samples`, each at its time, as a game does that stops its stream when it
    /// goes quiet: the pauses are real ones, in which Windows may put the device to sleep. Returns how
    /// often it ran dry.
    fn play(
        device_id: &str,
        samples: &[f32],
        sounds: &[Range<usize>],
        stop: &AtomicBool,
    ) -> windows::core::Result<usize> {
        let start = Instant::now();
        let mut dry = 0;
        for sound in sounds {
            let at = start + Duration::from_secs_f64(sound.start as f64 / 48_000.0);
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(dry);
                }
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
            let signal = |i: usize| {
                let i = 2 * (sound.start + i);
                [samples[i], samples[i + 1]]
            };
            let played = wasapi::play(device_id, sound.len(), signal, stop)?;
            dry += played.underruns.len();
        }
        Ok(dry)
    }
}
