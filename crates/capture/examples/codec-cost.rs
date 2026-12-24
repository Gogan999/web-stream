//! What two checks that run beside every stream cost on this PC: looking for an IDR slice in an
//! encoded frame, and picking the codec for a browser.
//!
//! `cargo run -p ws-capture --release --example codec-cost`
//!
//! Prints a time per call and judges nothing: a limit would fail on a slow or busy PC. The IDR
//! scan is given its worst case, a 200 KB P-frame whose first slice comes after another unit.
//! Without `--release` the times are those of an unoptimized build.

use std::hint::black_box;
use std::time::{Duration, Instant};

use ws_capture::caps::{CodecSupport, EncoderBackend, EncoderInfo, choose_codec};
use ws_proto::{DecoderSupport, VideoCodec};

/// Compiled in from the source, so the crate need not export it for a measurement.
#[allow(dead_code)]
#[path = "../src/bitstream.rs"]
mod bitstream;

/// The mean time of `runs` calls of `call`.
fn per_call<T>(runs: u32, mut call: impl FnMut() -> T) -> Duration {
    let start = Instant::now();
    for _ in 0..runs {
        black_box(call());
    }
    start.elapsed() / runs
}

fn encoder(backend: EncoderBackend, codecs: &[(VideoCodec, u32)]) -> EncoderInfo {
    EncoderInfo {
        backend,
        adapter: "GPU".into(),
        codecs: codecs
            .iter()
            .map(|&(codec, max)| CodecSupport {
                codec,
                max_width: max,
                max_height: max,
                repair: false,
            })
            .collect(),
    }
}

fn decoder(codec: VideoCodec, smooth: bool, power_efficient: bool) -> DecoderSupport {
    DecoderSupport {
        codec,
        smooth,
        power_efficient,
    }
}

fn main() {
    use VideoCodec::{Av1, H264, H265};

    let mut frame = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x41];
    frame.extend((0..200_000u32).map(|i| (i % 251) as u8 | 1));
    let scan = per_call(2000, || bitstream::is_idr(H264, black_box(&frame)));
    println!("is_idr on a 200 KB P-frame: {scan:?} per frame");

    let encoders = [
        encoder(
            EncoderBackend::Nvenc,
            &[(H264, 4096), (H265, 8192), (Av1, 8192)],
        ),
        encoder(
            EncoderBackend::MediaFoundation,
            &[(H264, 4096), (H265, 8192)],
        ),
    ];
    let decoders = [
        decoder(H264, true, true),
        decoder(H265, true, false),
        decoder(Av1, false, false),
    ];
    let choice = per_call(100_000, || {
        choose_codec(black_box(&encoders), black_box(&decoders), 3840, 2160)
    });
    println!("choose_codec: {choice:?} per call");
}
