//! Drives the clips through the converter and encoder, and writes the report.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::GetSystemTimes;
use ws_capture::experiment::{Harness, MultiPass, Overrides, Packet, SpatialAq};
use ws_proto::{VideoCodec, VideoConfig, VideoQuality};

use crate::bdrate::bd_rate;
use crate::clips::{self, Canvas, Scenes};
use crate::metrics::{self, Compare, Loss, Result, Score, Scores, percentile};

/// The code whose change makes a cached measurement stale.
const SOURCES: [&str; 13] = [
    include_str!("run.rs"),
    include_str!("clips.rs"),
    include_str!("metrics.rs"),
    include_str!("../../src/nvenc.rs"),
    include_str!("../../src/tuning.rs"),
    include_str!("../../src/experiment.rs"),
    include_str!("../../src/win/experiment.rs"),
    include_str!("../../src/win/convert.rs"),
    include_str!("../../src/win/encode.rs"),
    include_str!("../../src/win/nvenc.rs"),
    include_str!("../../src/win/mod.rs"),
    include_str!("../../src/encode.rs"),
    include_str!("../../src/layout.rs"),
];
/// Seconds left out of the second set of scores, so that the opening keyframe does not count.
const SETTLE_SECONDS: u32 = 2;
const ALL: &str = "base,saq:off,saq:4,saq:8,saq:12,saq:auto,taq,mp:off,mp:full,\
                   p1,p2,p3,p5,p6,p7,ll,vbv:1.5,vbv:2,ref:1,ref:2,ref:4,clarity,hevc,\
                   vbv:2+ll,vbv:2+p3,vbv:2+p6+ll,hevc+vbv:1.5,hevc+vbv:2";
const RATES_1080: [u32; 5] = [3000, 6000, 12000, 20000, 40000];
const RATES_720: [u32; 3] = [1500, 3000, 5500];
const LATENCY: &str = "base,p3,hevc,hevc+p3,vbv:1.5+kf:2";
const LATENCY_CLIPS: [&str; 2] = ["text", "game"];
const METRIC_WORKERS: usize = 3;
const SIZES: [(u32, u32, u32); 2] = [(1920, 1080, 60), (1280, 720, 30)];

#[derive(Clone)]
struct Variant {
    name: String,
    codec: VideoCodec,
    quality: VideoQuality,
    overrides: Overrides,
}

/// `base`, or `+`-joined changes to it: `saq:8+p6`.
fn variant(name: &str) -> Result<Variant> {
    let mut v = Variant {
        name: name.to_string(),
        codec: VideoCodec::H264,
        quality: VideoQuality::Balanced,
        overrides: Overrides::default(),
    };
    for part in name.split('+') {
        let (key, value) = part.split_once(':').unwrap_or((part, ""));
        let o = &mut v.overrides;
        match key {
            "base" => {}
            "saq" => {
                o.spatial_aq = Some(match value {
                    "off" => SpatialAq::Off,
                    "auto" => SpatialAq::Auto,
                    s => SpatialAq::Strength(s.parse()?),
                })
            }
            "taq" => o.temporal_aq = Some(value != "off"),
            "mp" => {
                o.multi_pass = Some(match value {
                    "off" => MultiPass::Off,
                    "full" => MultiPass::FullResolution,
                    _ => MultiPass::QuarterResolution,
                })
            }
            "p1" | "p2" | "p3" | "p4" | "p5" | "p6" | "p7" => o.preset = Some(key[1..].parse()?),
            "ll" => o.low_latency_tuning = true,
            "vbv" => o.vbv_frames = Some(value.parse()?),
            "kf" => o.keyframe_frames = Some(value.parse()?),
            "ref" => o.ref_l0 = Some(value.parse()?),
            "dpb" => o.dpb_frames = Some(value.parse()?),
            "clarity" => v.quality = VideoQuality::Clarity,
            "hevc" => v.codec = VideoCodec::H265,
            _ => return Err(format!("unknown variant part {part:?}").into()),
        }
    }
    Ok(v)
}

fn config(v: &Variant, width: u32, height: u32, fps: u32, kbps: u32) -> VideoConfig {
    VideoConfig {
        codec: v.codec,
        width,
        height,
        fps,
        bitrate_kbps: kbps,
        quality: v.quality,
        ..Default::default()
    }
}

struct Args {
    out: String,
    work: PathBuf,
    variants: Vec<Variant>,
    clips: Vec<String>,
    seconds: u32,
    rates_1080: Vec<u32>,
    rates_720: Vec<u32>,
    /// Only compare paced encode latency.
    latency: bool,
    rounds: u32,
}

fn args() -> Result<Args> {
    let mut a = Args {
        out: "image-baseline".into(),
        work: PathBuf::new(),
        variants: Vec::new(),
        clips: clips::NAMES.map(String::from).to_vec(),
        seconds: 3,
        rates_1080: RATES_1080.to_vec(),
        rates_720: RATES_720.to_vec(),
        latency: false,
        rounds: 5,
    };
    let rates = |list: &str| -> Result<Vec<u32>> {
        Ok(list
            .split(',')
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?)
    };
    let mut names = None;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "--latency" {
            a.latency = true;
            continue;
        }
        let value = it.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--out" => a.out = value,
            "--work" => a.work = value.into(),
            "--variants" => names = Some(value),
            "--clips" => a.clips = value.split(',').map(String::from).collect(),
            "--seconds" => a.seconds = value.parse()?,
            "--rates-1080" => a.rates_1080 = rates(&value)?,
            "--rates-720" => a.rates_720 = rates(&value)?,
            "--rounds" => a.rounds = value.parse()?,
            _ => return Err(format!("unknown flag {flag}").into()),
        }
    }
    let mut names = names.unwrap_or_else(|| if a.latency { LATENCY } else { ALL }.into());
    if !names.split(',').any(|n| n == "base") {
        names = format!("base,{names}");
    }
    a.variants = names.split(',').map(variant).collect::<Result<_>>()?;
    if let Some(unknown) = a.clips.iter().find(|c| !clips::NAMES.contains(&c.as_str())) {
        return Err(format!("unknown clip {unknown}").into());
    }
    if a.work.as_os_str().is_empty() {
        a.work = format!("{}.work", a.out).into();
    }
    Ok(a)
}

/// A folder of this run's own inside `parent`, the only thing that is deleted afterwards.
fn create_run_dir(parent: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(parent)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = parent.join(format!("quality-run-{}-{nanos}", std::process::id()));
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

/// One clip at one stream size, as the NV12 the encoder is given, in a file.
struct Clip {
    name: String,
    width: u32,
    height: u32,
    fps: u32,
    path: PathBuf,
    frames: usize,
}

impl Clip {
    fn size(&self) -> String {
        format!("{}x{}@{}", self.width, self.height, self.fps)
    }

    /// Calls `each` with every frame in order.
    fn read(&self, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut file = std::io::BufReader::new(File::open(&self.path)?);
        let mut frame = vec![0; self.width as usize * self.height as usize * 3 / 2];
        for _ in 0..self.frames {
            file.read_exact(&mut frame)?;
            each(&frame)?;
        }
        Ok(())
    }
}

/// Draws and converts a scene into `dir`; for same-size clips also measures what the conversion
/// lost.
fn load(
    harness: &Harness,
    scenes: &Scenes,
    name: &str,
    (width, height, fps): (u32, u32, u32),
    seconds: u32,
    dir: &Path,
) -> Result<(Clip, Option<Loss>)> {
    let full = (clips::WIDTH as u32, clips::HEIGHT as u32);
    let mut converter = harness.converter(full, (width, height), fps)?;
    let mut loss = (full == (width, height)).then(Loss::default);
    let ticks: Vec<u32> = (0..seconds * fps).map(|i| i * 60 / fps).collect();
    let path = dir.join(format!("ref_{name}_{height}.nv12"));
    let mut file = std::io::BufWriter::new(File::create(&path)?);
    let mut frames = 0;
    for batch in ticks.chunks(16) {
        let canvases: Vec<Canvas> = std::thread::scope(|s| {
            let drawing: Vec<_> = batch
                .iter()
                .map(|&tick| {
                    s.spawn(move || {
                        let mut canvas = Canvas::new();
                        scenes.draw(name, tick, &mut canvas);
                        canvas
                    })
                })
                .collect();
            drawing
                .into_iter()
                .map(|t| t.join().expect("drawing thread"))
                .collect()
        });
        for canvas in canvases {
            let converted = converter.convert(&canvas.bgra)?;
            if let Some(loss) = loss.as_mut().filter(|_| frames % 20 == 0) {
                loss.add(&canvas.bgra, &converted, clips::WIDTH, clips::HEIGHT);
            }
            file.write_all(&converted)?;
            frames += 1;
        }
    }
    file.flush()?;
    let clip = Clip {
        name: name.to_string(),
        width,
        height,
        fps,
        path,
        frames,
    };
    Ok((clip, loss))
}

#[derive(Clone)]
struct Point {
    variant: String,
    clip: String,
    size: String,
    target: u32,
    frames: usize,
    /// Of everything that decides the result: code, driver, ffmpeg and encoder config.
    fingerprint: u64,
    kbps: f64,
    /// Past the first [`SETTLE_SECONDS`].
    kbps_settled: f64,
    whole: Scores,
    settled: Scores,
    /// P frame sizes in frame times at the target bitrate: 99th percentile and largest.
    p99: f64,
    largest: f64,
    /// The opening IDR, likewise.
    idr: f64,
    /// Of the bitstream, to tell whether two runs encoded the same thing.
    hash: u64,
}

impl Point {
    fn key(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{:016x}",
            self.variant, self.clip, self.size, self.target, self.frames, self.fingerprint
        )
    }

    fn line(&self) -> String {
        let s = |s: Scores| {
            [s.vmaf, s.psnr, s.ssim]
                .map(|s| format!("{:.5}\t{:.5}", s.mean, s.p5))
                .join("\t")
        };
        format!(
            "{}\t{:.1}\t{:.1}\t{}\t{}\t{:.4}\t{:.4}\t{:.4}\t{:016x}",
            self.key(),
            self.kbps,
            self.kbps_settled,
            s(self.whole),
            s(self.settled),
            self.p99,
            self.largest,
            self.idr,
            self.hash
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 24 {
            return None;
        }
        let n = |i: usize| f[i].parse::<f64>().ok();
        let s = |i: usize| {
            Some(Score {
                mean: n(i)?,
                p5: n(i + 1)?,
            })
        };
        let scores = |i: usize| {
            Some(Scores {
                vmaf: s(i)?,
                psnr: s(i + 2)?,
                ssim: s(i + 4)?,
            })
        };
        Some(Self {
            variant: f[0].into(),
            clip: f[1].into(),
            size: f[2].into(),
            target: f[3].parse().ok()?,
            frames: f[4].parse().ok()?,
            fingerprint: u64::from_str_radix(f[5], 16).ok()?,
            kbps: n(6)?,
            kbps_settled: n(7)?,
            whole: scores(8)?,
            settled: scores(14)?,
            p99: n(20)?,
            largest: n(21)?,
            idr: n(22)?,
            hash: u64::from_str_radix(f[23], 16).ok()?,
        })
    }
}

fn fingerprint(tools: &str, v: &Variant, clip: &Clip, kbps: u32) -> u64 {
    let cfg = config(v, clip.width, clip.height, clip.fps, kbps);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    SOURCES.hash(&mut hasher);
    tools.hash(&mut hasher);
    format!("{cfg:?}{:?}", v.overrides).hash(&mut hasher);
    hasher.finish()
}

fn append(file: &Mutex<File>, line: &str) -> Result<()> {
    let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
    writeln!(file, "{line}")?;
    Ok(())
}

fn open_append(path: &str) -> Result<File> {
    Ok(OpenOptions::new().create(true).append(true).open(path)?)
}

/// An encoded stream waiting for its metrics.
struct Job {
    point: Point,
    stream: String,
    reference: Arc<String>,
    size: (u32, u32),
    fps: u32,
    hevc: bool,
}

fn score_job(dir: &Path, job: Job, threads: usize, file: &Mutex<File>) -> Result<Point> {
    let scored = metrics::compare(&Compare {
        dir,
        stream: &job.stream,
        hevc: job.hevc,
        reference: &job.reference,
        size: job.size,
        fps: job.fps,
        frames: job.point.frames,
        skip: (SETTLE_SECONDS * job.fps) as usize,
        threads,
    });
    let _ = std::fs::remove_file(dir.join(&job.stream));
    let mut point = job.point;
    [point.whole, point.settled] = scored?;
    append(file, &point.line())?;
    Ok(point)
}

/// Encodes `clip` into `stream` and returns the point, not yet scored.
fn encode(
    harness: &Harness,
    v: &Variant,
    clip: &Clip,
    target: u32,
    fingerprint: u64,
    stream: &Path,
) -> Result<Point> {
    let cfg = config(v, clip.width, clip.height, clip.fps, target);
    let mut session = harness.session(&cfg, v.overrides)?;
    clip.read(|frame| Ok(session.submit(frame)?))?;
    let packets: Vec<Packet> = session.finish()?;
    let mut out = File::create(stream)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for p in &packets {
        out.write_all(&p.data)?;
        p.data.hash(&mut hasher);
    }
    let sizes: Vec<f64> = packets.iter().map(|p| p.data.len() as f64).collect();
    let kbps = |sizes: &[f64]| {
        sizes.iter().sum::<f64>() * 8.0 * f64::from(clip.fps) / sizes.len() as f64 / 1000.0
    };
    let frame_time = f64::from(target) * 1000.0 / 8.0 / f64::from(clip.fps);
    let mut inter: Vec<f64> = sizes[1..].iter().map(|s| s / frame_time).collect();
    let settled = (SETTLE_SECONDS * clip.fps) as usize;
    Ok(Point {
        variant: v.name.clone(),
        clip: clip.name.clone(),
        size: clip.size(),
        target,
        frames: clip.frames,
        fingerprint,
        kbps: kbps(&sizes),
        kbps_settled: kbps(&sizes[settled.min(sizes.len() - 1)..]),
        whole: Scores::default(),
        settled: Scores::default(),
        p99: percentile(&mut inter, 99.0),
        largest: percentile(&mut inter, 100.0),
        idr: sizes[0] / frame_time,
        hash: hasher.finish(),
    })
}

/// Encodes every missing point of `clip` here, and scores them on worker threads.
fn quality(
    harness: &Harness,
    missing: &[(&Variant, u32, u64)],
    clip: &Clip,
    dir: &Path,
    points: &mut BTreeMap<String, Point>,
    file: &Mutex<File>,
    failures: &mut BTreeMap<String, String>,
) -> Result<()> {
    let reference = clip.path.file_name().ok_or("no reference name")?;
    let reference = Arc::new(reference.to_string_lossy().into_owned());
    let (jobs, queue) = mpsc::sync_channel::<Job>(METRIC_WORKERS);
    let queue = Mutex::new(queue);
    let threads = std::thread::available_parallelism().map_or(8, |n| n.get()) / METRIC_WORKERS;
    let done = Mutex::new(Vec::new());
    std::thread::scope(|s| -> Result<()> {
        let workers: Vec<_> = (0..METRIC_WORKERS)
            .map(|_| {
                s.spawn(|| -> Result<()> {
                    // A failure is kept for the end: a worker that left would block the sender.
                    let mut failed = None;
                    loop {
                        let job = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(job) = job else { break };
                        match score_job(dir, job, threads, file) {
                            Ok(p) => done.lock().unwrap_or_else(|e| e.into_inner()).push(p),
                            Err(e) => failed = Some(e),
                        }
                    }
                    failed.map_or(Ok(()), Err)
                })
            })
            .collect();
        for (index, &(v, target, fingerprint)) in missing.iter().enumerate() {
            if failures.contains_key(&v.name) {
                continue;
            }
            let stream = format!("s{index}.bit");
            let point = match encode(harness, v, clip, target, fingerprint, &dir.join(&stream)) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{} {} {target}: {e}", v.name, clip.name);
                    failures.insert(v.name.clone(), e.to_string());
                    continue;
                }
            };
            let job = Job {
                point,
                stream,
                reference: reference.clone(),
                size: (clip.width, clip.height),
                fps: clip.fps,
                hevc: v.codec == VideoCodec::H265,
            };
            if jobs.send(job).is_err() {
                return Err("the metric workers stopped".into());
            }
        }
        drop(jobs);
        for w in workers {
            w.join().map_err(|_| "a metric worker panicked")??;
        }
        Ok(())
    })?;
    for p in done.into_inner().unwrap_or_else(|e| e.into_inner()) {
        points.insert(p.key(), p);
    }
    Ok(())
}

fn nvidia_smi(query: &str) -> String {
    Command::new("nvidia-smi")
        .args([
            &format!("--query-gpu={query}"),
            "--format=csv,noheader,nounits",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().replace(' ', ""))
        .unwrap_or_default()
}

/// Idle and total processor time so far, over all cores.
fn cpu_times() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: three valid out pointers.
    let _ = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) };
    let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    // Kernel time includes idle time.
    (ticks(idle), ticks(kernel) + ticks(user))
}

/// Percent of all cores busy since `from`.
fn cpu_since(from: (u64, u64)) -> f64 {
    let (idle, total) = cpu_times();
    100.0 * (1.0 - (idle - from.0) as f64 / (total - from.1).max(1) as f64)
}

#[derive(Default)]
struct Latency {
    millis: Vec<f64>,
    cpu_before: Vec<f64>,
    cpu_during: Vec<f64>,
    gpu_before: Vec<f64>,
}

/// Submits `frames` at `fps`; returns latencies in milliseconds past the first few frames.
fn paced(harness: &Harness, v: &Variant, clip: &Clip, frames: &[Vec<u8>]) -> Result<Vec<f64>> {
    let kbps = if clip.height > 720 { 20_000 } else { 3000 };
    let cfg = config(v, clip.width, clip.height, clip.fps, kbps);
    let mut session = harness.session(&cfg, v.overrides)?;
    let start = Instant::now();
    for (i, frame) in frames.iter().enumerate() {
        let due = start + Duration::from_secs_f64(i as f64 / f64::from(clip.fps));
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        session.submit(frame)?;
    }
    Ok(session
        .finish()?
        .iter()
        .skip(5)
        .map(|p| p.latency.as_secs_f64() * 1000.0)
        .collect())
}

/// Compares paced encode latency, one variant after another within a round so that drift spreads
/// over all of them. Meaningful only on a quiet PC, so the load is printed with it.
fn latency(harness: &Harness, args: &Args, scenes: &Scenes, dir: &Path) -> Result<()> {
    let mut clips = Vec::new();
    for size in SIZES {
        for name in LATENCY_CLIPS {
            let clip = load(harness, scenes, name, size, args.seconds, dir)?.0;
            let mut frames = Vec::new();
            clip.read(|f| {
                frames.push(f.to_vec());
                Ok(())
            })?;
            clips.push((clip, frames));
        }
    }
    let mut all = BTreeMap::<(usize, String), Latency>::new();
    for round in 0..args.rounds {
        eprintln!("latency round {} of {}", round + 1, args.rounds);
        for (index, v) in args.variants.iter().enumerate() {
            for (clip, frames) in &clips {
                let idle = cpu_times();
                // Also lets the previous run's load leave the GPU counter.
                std::thread::sleep(Duration::from_millis(500));
                let before = cpu_since(idle);
                let gpu = nvidia_smi("utilization.gpu");
                let from = cpu_times();
                let millis = paced(harness, v, clip, frames)?;
                let l = all.entry((index, clip.size())).or_default();
                l.cpu_during.push(cpu_since(from));
                l.cpu_before.push(before);
                l.gpu_before.extend(gpu.parse::<f64>().ok());
                l.millis.extend(millis);
            }
        }
    }
    let mut text = format!(
        "Paced encode latency in ms: clips {LATENCY_CLIPS:?}, {} rounds, 20 Mb/s at 1080p, 3 Mb/s at 720p.\n\
         CPU and GPU are percent busy, mean/max: `before` without this program's load.\n\
         {:<20} {:<13} {:>7} {:>7} {:>7} {:>7} {:>12} {:>12} {:>12}\n",
        args.rounds,
        "variant",
        "size",
        "frames",
        "p50",
        "p95",
        "p99",
        "CPU before",
        "CPU during",
        "GPU before"
    );
    let load = |v: &[f64]| {
        format!(
            "{:.0}/{:.0}",
            mean(v).unwrap_or(f64::NAN),
            v.iter().copied().fold(0.0, f64::max)
        )
    };
    for ((index, size), l) in &mut all {
        let [p50, p95, p99] = [50.0, 95.0, 99.0].map(|p| percentile(&mut l.millis, p));
        writeln!(
            text,
            "{:<20} {size:<13} {:>7} {p50:>7.2} {p95:>7.2} {p99:>7.2} {:>12} {:>12} {:>12}",
            args.variants[*index].name,
            l.millis.len(),
            load(&l.cpu_before),
            load(&l.cpu_during),
            load(&l.gpu_before)
        )?;
    }
    print!("{text}");
    std::fs::write(format!("{}.latency.txt", args.out), text)?;
    Ok(())
}

/// Capabilities, what each preset returns, and what each variant was initialized with.
fn describe(harness: &Harness, args: &Args) -> Result<String> {
    let mut out = String::new();
    for (name, codec) in [("H.264", "base"), ("HEVC", "hevc")] {
        let v = variant(codec)?;
        let session = harness.session(&config(&v, 1920, 1080, 60, 20_000), v.overrides)?;
        writeln!(out, "{name} {:?}", session.caps()?)?;
    }
    writeln!(out, "\nWhat the preset config returns (1080p60, 20 Mb/s):")?;
    for codec in ["base", "hevc"] {
        for tuning in ["", "+ll"] {
            for preset in 1..=7 {
                let v = variant(&format!("{codec}+p{preset}{tuning}"))?;
                let session = harness.session(&config(&v, 1920, 1080, 60, 20_000), v.overrides)?;
                writeln!(out, "  {:<12} {:?}", v.name, session.settings().0)?;
            }
        }
    }
    writeln!(out, "\nWhat each variant ran with (1080p60, 20 Mb/s):")?;
    for v in &args.variants {
        match harness.session(&config(v, 1920, 1080, 60, 20_000), v.overrides) {
            Ok(session) => writeln!(out, "  {:<28} {:?}", v.name, session.settings().1)?,
            Err(e) => writeln!(out, "  {:<28} refused: {e}", v.name)?,
        }
    }
    Ok(out)
}

const METRICS: [&str; 4] = ["VMAF", "VMAFp5", "PSNR-Y", "SSIM"];

fn metric(p: &Point, m: usize, settled: bool) -> (f64, f64) {
    let (kbps, s) = if settled {
        (p.kbps_settled, p.settled)
    } else {
        (p.kbps, p.whole)
    };
    let quality = match m {
        0 => s.vmaf.mean,
        1 => s.vmaf.p5,
        2 => s.psnr.mean,
        // In dB, where the curve is not squashed against 1.
        _ => -10.0 * (1.0 - s.ssim.mean).max(1e-6).log10(),
    };
    (kbps, quality)
}

const MIN_SPAN: [f64; 4] = [2.0, 2.0, 1.0, 1.0];

/// What a variant is compared with: the current settings of its own codec, except for HEVC
/// itself.
fn anchor(variant: &str) -> &'static str {
    if variant.starts_with("hevc+") {
        "hevc"
    } else {
        "base"
    }
}

/// BD-rate of `variant` against its anchor for one clip and size.
fn delta(
    points: &[&Point],
    variant: &str,
    (clip, size): &(String, String),
    m: usize,
    settled: bool,
) -> Option<f64> {
    let curve = |name: &str| -> Vec<(f64, f64)> {
        points
            .iter()
            .filter(|p| p.variant == name && &p.clip == clip && &p.size == size)
            .map(|p| metric(p, m, settled))
            .collect()
    };
    bd_rate(&curve(anchor(variant)), &curve(variant), MIN_SPAN[m])
}

fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn cell(v: Option<f64>) -> String {
    v.map_or("-".into(), |v| format!("{v:+.1}"))
}

fn json_number(v: Option<f64>) -> String {
    v.filter(|v| v.is_finite())
        .map_or("null".into(), |v| format!("{v:.4}"))
}

fn json_string(s: &str) -> String {
    let escaped: String = s
        .chars()
        .flat_map(|c| match c {
            '"' | '\\' => vec!['\\', c],
            c if c < ' ' => vec![' '],
            c => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

fn report(
    args: &Args,
    header: &str,
    losses: &[(String, [f64; 4])],
    points: &[&Point],
    failures: &BTreeMap<String, String>,
) -> Result<()> {
    let mut text = header.to_string();
    let mut json = String::from("{\n");
    writeln!(json, "\"environment\": {},", json_string(header))?;

    writeln!(
        text,
        "\nRGB to NV12 conversion loss (1080p, converter output against the source image):\n\
         {:<10} {:>12} {:>12} {:>10} {:>14}",
        "clip", "RGB via NV12", "RGB via 444", "luma PSNR", "pixels off>32"
    )?;
    let mut rows = Vec::new();
    for (clip, [nv12, full, luma, visible]) in losses {
        writeln!(
            text,
            "{clip:<10} {nv12:>12.2} {full:>12.2} {luma:>10.2} {visible:>13.3}%"
        )?;
        rows.push(format!(
            "{{\"clip\": {}, \"rgb_psnr_nv12\": {nv12:.3}, \"rgb_psnr_444\": {full:.3}, \
             \"luma_psnr\": {luma:.3}, \"percent_off\": {visible:.4}}}",
            json_string(clip)
        ));
    }
    writeln!(json, "\"conversion_loss\": [{}],", rows.join(",\n"))?;

    let mut pairs: Vec<(String, String)> = points
        .iter()
        .map(|p| (p.clip.clone(), p.size.clone()))
        .collect();
    pairs.sort();
    pairs.dedup();
    let mut sizes: Vec<String> = pairs.iter().map(|p| p.1.clone()).collect();
    sizes.sort();
    sizes.dedup();
    let others: Vec<&Variant> = args.variants.iter().filter(|v| v.name != "base").collect();

    let mut rows = Vec::new();
    for settled in [false, true] {
        let part = if settled {
            format!("past the first {SETTLE_SECONDS} s")
        } else {
            "whole clip".into()
        };
        writeln!(
            text,
            "\nBD-rate, {part}: percent bitrate at equal quality (negative is better), against base, or\n\
             against hevc for hevc+ variants. Mean over the clips whose curves overlap; count in brackets.\n\
             {:<20} {:>12} {:>12} {:>12} {:>12}  {}",
            "variant",
            METRICS[0],
            METRICS[1],
            METRICS[2],
            METRICS[3],
            sizes
                .iter()
                .map(|s| format!("VMAF {s}"))
                .collect::<Vec<_>>()
                .join("  ")
        )?;
        for v in &others {
            let over = |m: usize, size: Option<&str>| -> Vec<f64> {
                pairs
                    .iter()
                    .filter(|p| size.is_none_or(|s| p.1 == s))
                    .filter_map(|p| delta(points, &v.name, p, m, settled))
                    .collect()
            };
            let mut line = format!("{:<20}", v.name);
            for m in 0..4 {
                let all = over(m, None);
                write!(line, " {:>7} [{:>2}]", cell(mean(&all)), all.len())?;
            }
            for size in &sizes {
                let value = cell(mean(&over(0, Some(size))));
                write!(line, "  {value:>width$}", width = size.len() + 5)?;
            }
            writeln!(text, "{line}")?;
            let per_clip: Vec<String> = pairs
                .iter()
                .map(|p| {
                    let values: Vec<String> = (0..4)
                        .map(|m| json_number(delta(points, &v.name, p, m, settled)))
                        .collect();
                    let name = json_string(&format!("{} {}", p.0, p.1));
                    format!("{name}: [{}]", values.join(", "))
                })
                .collect();
            let overall: Vec<String> = (0..4).map(|m| json_number(mean(&over(m, None)))).collect();
            rows.push(format!(
                "{{\"variant\": {}, \"anchor\": \"{}\", \"settled\": {settled}, \"overall\": [{}], \
                 \"clips\": {{{}}}}}",
                json_string(&v.name),
                anchor(&v.name),
                overall.join(", "),
                per_clip.join(", ")
            ));
        }
    }
    writeln!(
        json,
        "\"bd_rate_columns\": [\"vmaf\", \"vmaf_p5\", \"psnr_y\", \"ssim_db\"],\n\"bd_rate\": [{}],",
        rows.join(",\n")
    )?;

    let column = |(clip, size): &(String, String)| {
        let height = size.split(['x', '@']).nth(1).unwrap_or("");
        format!("{clip}/{height}")
    };
    for (m, settled) in [(0, false), (0, true), (2, false), (2, true)] {
        let part = if settled { "settled" } else { "whole" };
        writeln!(text, "\nPer clip {} BD-rate, {part}:", METRICS[m])?;
        write!(text, "{:<20}", "variant")?;
        for p in &pairs {
            write!(text, " {:>12}", column(p))?;
        }
        writeln!(text)?;
        for v in &others {
            write!(text, "{:<20}", v.name)?;
            for p in &pairs {
                write!(text, " {:>12}", cell(delta(points, &v.name, p, m, settled)))?;
            }
            writeln!(text)?;
        }
    }

    writeln!(
        text,
        "\nFrame sizes in frame times at the target bitrate, over all clips and targets of a size.\n\
         {:<20} {:<13} {:>9} {:>9} {:>9} {:>9} {:>9} {:>13}",
        "variant", "size", "P p99", "P max", "worst P", "IDR", "max IDR", "actual/target"
    )?;
    for v in &args.variants {
        for size in &sizes {
            let of: Vec<&&Point> = points
                .iter()
                .filter(|p| p.variant == v.name && &p.size == size)
                .collect();
            if of.is_empty() {
                continue;
            }
            let all = |f: &dyn Fn(&Point) -> f64| -> Vec<f64> { of.iter().map(|p| f(p)).collect() };
            let avg = |f: &dyn Fn(&Point) -> f64| mean(&all(f)).unwrap_or(f64::NAN);
            let max = |f: &dyn Fn(&Point) -> f64| all(f).into_iter().fold(0.0, f64::max);
            writeln!(
                text,
                "{:<20} {size:<13} {:>9.3} {:>9.3} {:>9.3} {:>9.2} {:>9.2} {:>13.3}",
                v.name,
                avg(&|p| p.p99),
                avg(&|p| p.largest),
                max(&|p| p.largest),
                avg(&|p| p.idr),
                max(&|p| p.idr),
                avg(&|p| p.kbps / f64::from(p.target))
            )?;
        }
    }
    writeln!(
        text,
        "\nLargest P frame per clip over all targets, in frame times:"
    )?;
    write!(text, "{:<20}", "variant")?;
    for p in &pairs {
        write!(text, " {:>12}", column(p))?;
    }
    writeln!(text)?;
    for v in &args.variants {
        write!(text, "{:<20}", v.name)?;
        for (clip, size) in &pairs {
            let largest = points
                .iter()
                .filter(|p| p.variant == v.name && &p.clip == clip && &p.size == size)
                .map(|p| p.largest)
                .fold(0.0, f64::max);
            write!(text, " {largest:>12.2}")?;
        }
        writeln!(text)?;
    }

    writeln!(
        text,
        "\nBaseline (base):\n{:<10} {:<13} {:>7} {:>8} {:>7} {:>7} {:>7} {:>7} {:>8} {:>6} {:>6}",
        "clip", "size", "target", "actual", "VMAF", "p5", "PSNR", "p5", "SSIM", "P max", "IDR"
    )?;
    let mut base: Vec<&&Point> = points.iter().filter(|p| p.variant == "base").collect();
    base.sort_by_key(|p| (p.clip.clone(), p.size.clone(), p.target));
    for p in base {
        let s = p.whole;
        writeln!(
            text,
            "{:<10} {:<13} {:>7} {:>8.0} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>8.4} {:>6.2} {:>6.2}",
            p.clip,
            p.size,
            p.target,
            p.kbps,
            s.vmaf.mean,
            s.vmaf.p5,
            s.psnr.mean,
            s.psnr.p5,
            s.ssim.mean,
            p.largest,
            p.idr
        )?;
    }

    for (v, e) in failures {
        writeln!(text, "\n{v} was not measured: {e}")?;
    }

    let scores = |s: Scores| {
        format!(
            "[{:.4}, {:.4}, {:.4}, {:.4}, {:.6}, {:.6}]",
            s.vmaf.mean, s.vmaf.p5, s.psnr.mean, s.psnr.p5, s.ssim.mean, s.ssim.p5
        )
    };
    let rows: Vec<String> = points
        .iter()
        .map(|p| {
            format!(
                "{{\"variant\": {}, \"clip\": {}, \"size\": {}, \"target_kbps\": {}, \
                 \"frames\": {}, \"kbps\": {:.1}, \"kbps_settled\": {:.1}, \"whole\": {}, \
                 \"settled\": {}, \"p_p99\": {:.4}, \"p_max\": {:.4}, \"idr\": {:.4}, \
                 \"stream_hash\": \"{:016x}\"}}",
                json_string(&p.variant),
                json_string(&p.clip),
                json_string(&p.size),
                p.target,
                p.frames,
                p.kbps,
                p.kbps_settled,
                scores(p.whole),
                scores(p.settled),
                p.p99,
                p.largest,
                p.idr,
                p.hash
            )
        })
        .collect();
    writeln!(
        json,
        "\"score_columns\": [\"vmaf\", \"vmaf_p5\", \"psnr_y\", \"psnr_y_p5\", \"ssim\", \"ssim_p5\"],\n\
         \"points\": [{}]\n}}",
        rows.join(",\n")
    )?;

    std::fs::write(format!("{}.txt", args.out), text)?;
    std::fs::write(format!("{}.json", args.out), json)?;
    Ok(())
}

fn run(args: &Args, dir: &Path) -> Result<()> {
    let harness = Harness::new()?;
    let scenes = Scenes::new();
    if args.latency {
        return latency(&harness, args, &scenes, dir);
    }
    if !metrics::has_vmaf()? {
        return Err("this ffmpeg has no libvmaf filter".into());
    }
    let ffmpeg = Command::new("ffmpeg").arg("-version").output()?;
    let ffmpeg = String::from_utf8_lossy(&ffmpeg.stdout);
    let tools = format!(
        "Adapter: {}, driver {}\n{}",
        harness.adapter,
        nvidia_smi("driver_version"),
        ffmpeg.lines().next().unwrap_or_default()
    );
    let header = format!(
        "{tools}\nBase: H.264, Balanced quality, VideoConfig defaults. Clips of {} s.\n\n{}",
        args.seconds,
        describe(&harness, args)?
    );

    let path = format!("{}.points.tsv", args.out);
    let file = Mutex::new(open_append(&path)?);
    let mut points: BTreeMap<String, Point> = std::fs::read_to_string(&path)?
        .lines()
        .filter_map(Point::parse)
        .map(|p| (p.key(), p))
        .collect();
    let mut failures = BTreeMap::new();
    let mut losses = Vec::new();
    let mut wanted = Vec::new();
    for size in SIZES {
        let (width, height, fps) = size;
        let rates = if height > 720 {
            &args.rates_1080
        } else {
            &args.rates_720
        };
        for name in &args.clips {
            let started = Instant::now();
            let (clip, loss) = load(&harness, &scenes, name, size, args.seconds, dir)?;
            if let Some(loss) = loss {
                losses.push((name.clone(), loss.summary()));
            }
            let mut missing = Vec::new();
            for v in &args.variants {
                for &target in rates {
                    let fingerprint = fingerprint(&tools, v, &clip, target);
                    let key = format!(
                        "{}\t{name}\t{width}x{height}@{fps}\t{target}\t{}\t{fingerprint:016x}",
                        v.name, clip.frames
                    );
                    if !points.contains_key(&key) {
                        missing.push((v, target, fingerprint));
                    }
                    wanted.push(key);
                }
            }
            if !missing.is_empty() {
                quality(
                    &harness,
                    &missing,
                    &clip,
                    dir,
                    &mut points,
                    &file,
                    &mut failures,
                )?;
            }
            std::fs::remove_file(&clip.path)?;
            eprintln!(
                "{name} {} done in {:.0} s",
                clip.size(),
                started.elapsed().as_secs_f64()
            );
            let selected: Vec<&Point> = wanted.iter().filter_map(|k| points.get(k)).collect();
            report(args, &header, &losses, &selected, &failures)?;
        }
    }
    Ok(())
}

pub fn main() -> Result<()> {
    let args = args()?;
    if let Some(parent) = Path::new(&args.out).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let created = !args.work.exists();
    let dir = create_run_dir(&args.work)?;
    let result = run(&args, &dir);
    std::fs::remove_dir_all(&dir)?;
    if created {
        // Only if nothing else is in it.
        let _ = std::fs::remove_dir(&args.work);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_of_the_runs_own_is_created_for_deleting() {
        let parent = std::env::temp_dir().join(format!("quality-test-{}", std::process::id()));
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("keep"), "x").unwrap();
        let dir = create_run_dir(&parent).unwrap();
        assert_eq!(dir.parent(), Some(parent.as_path()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(parent.join("keep").exists());
        std::fs::remove_file(parent.join("keep")).unwrap();
        std::fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn a_point_survives_the_cache() {
        let score = |v| Score {
            mean: v,
            p5: v - 1.0,
        };
        let scores = |v| Scores {
            vmaf: score(v),
            psnr: score(v + 1.0),
            ssim: score(0.5),
        };
        let point = Point {
            variant: "vbv:2+kf:2".into(),
            clip: "game".into(),
            size: "1280x720@30".into(),
            target: 3000,
            frames: 450,
            fingerprint: 0xabc,
            kbps: 2900.5,
            kbps_settled: 2800.0,
            whole: scores(90.0),
            settled: scores(91.0),
            p99: 1.25,
            largest: 1.5,
            idr: 2.0,
            hash: 7,
        };
        let parsed = Point::parse(&point.line()).unwrap();
        assert_eq!(parsed.line(), point.line());
        assert_eq!(parsed.key(), point.key());
    }
}
