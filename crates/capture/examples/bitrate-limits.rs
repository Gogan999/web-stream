//! The bitrates this PC's NVENC takes for each codec, opened exactly as the product opens it: at
//! once, and as a change while it runs. What it prints for the codecs' fixed levels is what
//! `ws_capture::caps::max_kbps` has to agree with.
//!
//! `cargo run -p ws-capture --release --example bitrate-limits`
//!
//! Encodes a few flat frames from memory: captures nothing and changes no setting of the PC.

#[cfg(windows)]
fn main() -> ws_capture::Result<()> {
    use std::time::Instant;

    use ws_capture::caps::max_kbps;
    use ws_capture::experiment::Harness;
    use ws_proto::{VideoCodec, VideoConfig, VideoQuality};

    const ASK_KBPS: [u32; 9] = [
        39_000, 40_000, 41_000, 45_000, 60_000, 100_000, 150_000, 200_000, 400_000,
    ];
    /// The rate a running encoder is changed from: well under every limit.
    const FROM_KBPS: u32 = 10_000;

    let harness = Harness::new()?;
    println!("{}", harness.adapter);
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        for quality in [
            VideoQuality::Speed,
            VideoQuality::Balanced,
            VideoQuality::Clarity,
            VideoQuality::Source,
        ] {
            let config = |bitrate_kbps| VideoConfig {
                codec,
                quality,
                bitrate_kbps,
                ..Default::default()
            };
            let mut running = match harness.session(&config(FROM_KBPS), Default::default()) {
                Ok(s) => s,
                Err(e) => {
                    println!("{codec:?}: not on this card ({e})");
                    break;
                }
            };
            let opens = |kbps| {
                harness
                    .session(&config(kbps), Default::default())
                    .err()
                    .map(|e| e.to_string())
            };
            // A keyframe asks for a larger buffer too, so both ways of changing are tried.
            let mut changes = |kbps, idr| -> ws_capture::Result<bool> {
                running.change_bitrate(FROM_KBPS, false)?;
                Ok(running.change_bitrate(kbps, idr)? == kbps)
            };
            let limit = max_kbps(codec);
            println!("{codec:?} {quality:?}: the host stops at {limit} kb/s");
            for kbps in ASK_KBPS {
                let opened = opens(kbps);
                println!(
                    "  {kbps:>6} kb/s: open={} change={} change_with_keyframe={}{}",
                    opened.is_none(),
                    changes(kbps, false)?,
                    changes(kbps, true)?,
                    opened.map_or(String::new(), |e| format!("  ({e})")),
                );
            }
            // The highest rate taken, to the kb/s.
            let (mut taken, mut refused) = (FROM_KBPS, 1_000_000);
            while refused - taken > 1 {
                let middle = taken.midpoint(refused);
                if changes(middle, false)? {
                    taken = middle;
                } else {
                    refused = middle;
                }
            }
            println!(
                "  highest taken by a change: {taken} kb/s (open there: {}, one more: {})",
                opens(taken).is_none(),
                opens(taken + 1).is_none()
            );
            // A collapsed estimate that comes back above the limit: where the encoder ends up.
            running.change_bitrate(500, false)?;
            let started = Instant::now();
            let kbps = running.change_bitrate(refused * 2, false)?;
            println!(
                "  from 500 to {} kb/s: runs at {kbps} after {:?}, with the frame",
                refused * 2,
                started.elapsed()
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    println!("only on Windows");
}
