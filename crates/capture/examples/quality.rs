//! Picture quality of the NVENC path: draws test clips, encodes them with the pipeline's converter
//! and encoder under one setting at a time, decodes with ffmpeg, and reports VMAF, PSNR, SSIM,
//! BD-rate against the production settings, frame sizes and encode latency. No screen capture.
//!
//! `cargo run -p ws-capture --release --example quality -- --out <prefix>` writes `<prefix>.txt`
//! and `<prefix>.json`. Also: `--work <dir>` (where a folder for intermediates is made and
//! deleted), `--variants base,saq:8+p6,...` (instead of the built-in matrix), `--clips text,game`,
//! `--seconds <n>`, `--rates-1080 <kbps,...>`, `--rates-720 <kbps,...>`.
//!
//! Finished points are kept in `<prefix>.points.tsv` and reused while the code, driver, ffmpeg and
//! encoder config are unchanged, so an interrupted run resumes.
//!
//! `--latency` instead compares paced encode latency, with `--variants` and `--rounds <n>`, and
//! prints CPU and GPU load. Run it on a quiet PC.
//!
//! Needs Windows, an NVIDIA GPU and `ffmpeg` on PATH.

#![cfg_attr(not(windows), allow(dead_code))]

#[path = "quality/bdrate.rs"]
mod bdrate;
#[path = "quality/clips.rs"]
mod clips;
#[path = "quality/metrics.rs"]
mod metrics;
#[cfg(windows)]
#[path = "quality/run.rs"]
mod run;

#[cfg(windows)]
fn main() -> metrics::Result<()> {
    run::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("the quality measurement needs Windows and NVENC");
}
