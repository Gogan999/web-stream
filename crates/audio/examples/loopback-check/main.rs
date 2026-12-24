//! Does the host's sound capture add faults of its own? Plays a known signal into a virtual output
//! device, captures that device with [`ws_audio::LoopbackCapture`], and scores what comes out.
//!
//! `cargo run --release -p ws-audio --example loopback-check -- list` shows the devices.
//! `... -- run --device "<name>" [--seconds 120] [--load <processes>] [--level 0.5]` measures one.
//!
//! Two recorders of its own run beside the capture. `engine` has a long buffer, so it shows what
//! Windows delivered. `twin` has the host's buffer and its once-a-second query of the default
//! device, which the host skips for a device given by name. Both keep the flags and positions of
//! every buffer. `--twin-ms <ms>` gives the twin another buffer, and `--alone` leaves both out, to
//! check that they do not cause what they see. `--awake` keeps the device running with a silent
//! stream, as when some other program has it open before a sound starts.
//! `--bursts <n> --off <s>` plays the signal that many times with a pause between, long enough by
//! default for Windows to stop the device.
//!
//! It must never be heard: it refuses a device that is not known to be virtual, is a default device
//! or is in use, and stops when that changes.

#[cfg(any(windows, test))]
// Elsewhere only its tests run, and they do not read everything the report prints.
#[cfg_attr(not(windows), allow(dead_code))]
mod score;
#[cfg(windows)]
mod wasapi;

#[cfg(not(windows))]
fn main() {
    eprintln!("loopback-check measures WASAPI and only runs on Windows");
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    windows_main::main()
}

#[cfg(windows)]
mod windows_main {
    use std::process::{Child, Command};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
    };
    use ws_audio::encode::OpusFrameEncoder;
    use ws_audio::{FRAME_SAMPLES, LoopbackCapture, LoopbackConfig};
    use ws_proto::AudioPacket;

    use crate::score::{Score, score};
    use crate::wasapi::{self, AudioThread, Device, Played, Recording};

    type Error = Box<dyn std::error::Error>;

    /// Outputs with no speakers behind them.
    const VIRTUAL: [&str; 3] = ["Steam Streaming Speakers", "CABLE Input", "CABLE In 16ch"];
    /// Not a whole second, so it cannot be mistaken for the query under test.
    const GUARD_EVERY: Duration = Duration::from_millis(700);
    /// What a fault and a flag may be apart and still count as together.
    const NEAR: f64 = 0.05;
    /// High, so the codec hides as little as possible.
    const BITRATE: u32 = 510_000;

    pub fn main() -> Result<(), Error> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let option = |name: &str| {
            let at = args.iter().position(|a| a == name)?;
            args.get(at + 1).cloned()
        };
        match args.first().map(String::as_str) {
            Some("list") => list(),
            Some("burn") => {
                burn(args.get(1).ok_or("burn needs seconds")?.parse()?);
                Ok(())
            }
            Some("run") => run(&Options {
                device: option("--device").ok_or("run needs --device")?,
                seconds: option("--seconds").map_or(Ok(120), |v| v.parse())?,
                load: option("--load").map_or(Ok(0), |v| v.parse())?,
                level: option("--level").map_or(Ok(0.5), |v| v.parse())?,
                twin_ms: option("--twin-ms").map_or(Ok(100), |v| v.parse())?,
                bursts: option("--bursts").map_or(Ok(1), |v| v.parse())?,
                off: option("--off").map_or(Ok(5.0), |v| v.parse())?,
                awake: args.iter().any(|a| a == "--awake"),
                alone: args.iter().any(|a| a == "--alone"),
            }),
            _ => Err("use `list` or `run --device <name>`".into()),
        }
    }

    struct Options {
        device: String,
        seconds: usize,
        load: usize,
        level: f64,
        bursts: usize,
        off: f64,
        twin_ms: u64,
        alone: bool,
        awake: bool,
    }

    fn list() -> Result<(), Error> {
        let _thread = AudioThread::enter()?;
        for d in wasapi::devices()? {
            println!(
                "{} {:?} [{}] default for {:?}, used by pids {:?}",
                if d.capture { "input " } else { "output" },
                d.name,
                d.mix,
                d.default_for,
                d.users
            );
        }
        Ok(())
    }

    /// The device to play into, or why playing there could be heard or disturb something.
    fn quiet_device(name: &str) -> Result<Device, Error> {
        let mut devices = wasapi::devices()?;
        if name.contains("CABLE") {
            let heard = devices
                .iter()
                .find(|d| d.capture && d.name.contains("VB-Audio") && !d.users.is_empty());
            if let Some(d) = heard {
                return Err(format!("{:?} is recorded by pids {:?}", d.name, d.users).into());
            }
        }
        // The capture takes the first name that contains the one asked for.
        let at = devices
            .iter()
            .position(|d| !d.capture && d.name.to_lowercase().contains(&name.to_lowercase()))
            .ok_or("no such output device")?;
        let device = devices.swap_remove(at);
        if device.name != name {
            return Err(format!("give the whole name, {:?}", device.name).into());
        }
        if !VIRTUAL.iter().any(|v| name.contains(v)) {
            return Err("not known to be a virtual device, so it could be heard".into());
        }
        if !device.default_for.is_empty() {
            return Err("it is a default device, so other programs play there".into());
        }
        if !device.users.is_empty() {
            return Err(format!("pids {:?} are playing into it", device.users).into());
        }
        Ok(device)
    }

    fn burn(seconds: u64) {
        let start = Instant::now();
        let mut x = 1.000_1f64;
        while start.elapsed() < Duration::from_secs(seconds) {
            for _ in 0..1_000_000 {
                x = std::hint::black_box(x * 1.000_001 % 3.0);
            }
        }
    }

    /// Processes that keep a core busy each, stopped with it. They also end by themselves.
    struct Load(Vec<Child>);

    impl Load {
        fn start(processes: usize, seconds: usize) -> Result<Self, Error> {
            let mut load = Self(vec![]);
            for _ in 0..processes {
                let child = Command::new(std::env::current_exe()?)
                    .args(["burn", &seconds.to_string()])
                    .spawn()?;
                load.0.push(child);
            }
            Ok(load)
        }
    }

    impl Drop for Load {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    struct Received {
        at: Instant,
        packet: AudioPacket,
    }

    fn run(options: &Options) -> Result<(), Error> {
        let _thread = AudioThread::enter()?;
        let device = quiet_device(&options.device)?;
        let before = wasapi::record_for(&device.id, Duration::from_secs(2))?;
        if before.peak > 0.0 {
            return Err(format!("something plays there already (peak {})", before.peak).into());
        }
        tracing::subscriber::set_global_default(log::Printer)?;
        println!(
            "{:?} [{}], {} x {} s at {}, {} busy processes",
            device.name, device.mix, options.bursts, options.seconds, options.level, options.load
        );

        let load = Load::start(
            options.load,
            options.bursts * (options.seconds + options.off.ceil() as usize) + 30,
        )?;
        std::thread::sleep(Duration::from_secs(if options.load > 0 { 3 } else { 0 }));
        let start = Instant::now();
        let stop_playing = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let total = options.seconds * 48_000;

        let (packets_in, mut packets_out) = tokio::sync::mpsc::channel::<AudioPacket>(4_096);
        let config = LoopbackConfig {
            device: Some(device.name.clone()),
            bitrate: BITRATE,
            frame_ms: 10,
            redundant: Arc::default(),
        };
        let (played, engine, twin, received) = std::thread::scope(|s| {
            let record = |buffer_ms, ask_default| {
                let (id, stop) = (&device.id, &stop);
                let buffer = Duration::from_millis(buffer_ms);
                (!options.alone)
                    .then(|| s.spawn(move || wasapi::record(id, buffer, ask_default, stop)))
            };
            let engine = record(1_000, false);
            let twin = record(options.twin_ms, true);
            let received = s.spawn(move || {
                let mut all = Vec::with_capacity(100 * 200);
                while let Some(packet) = packets_out.blocking_recv() {
                    let at = Instant::now();
                    all.push(Received { at, packet });
                }
                all
            });
            let silence = options
                .awake
                .then(|| s.spawn(|| wasapi::play(&device.id, usize::MAX, 0.0, &stop)));
            let capture = LoopbackCapture::start(config, packets_in);
            std::thread::sleep(Duration::from_millis(500));
            let player = s.spawn(|| {
                let mut bursts = vec![];
                for i in 0..options.bursts {
                    if i > 0 {
                        std::thread::sleep(Duration::from_secs_f64(options.off));
                    }
                    if stop_playing.load(Ordering::Relaxed) {
                        break;
                    }
                    bursts.push(wasapi::play(
                        &device.id,
                        total,
                        options.level,
                        &stop_playing,
                    )?);
                }
                Ok::<_, windows::core::Error>(bursts)
            });
            let mut guarded = Instant::now();
            while !player.is_finished() {
                std::thread::sleep(Duration::from_millis(20));
                if guarded.elapsed() >= GUARD_EVERY {
                    guarded = Instant::now();
                    if let Err(e) = quiet_device(&options.device) {
                        println!("STOPPED EARLY: {e}");
                        stop_playing.store(true, Ordering::Relaxed);
                    }
                }
            }
            let played = player.join().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
            // Dropping it closes the channel, which ends the receiver.
            let capture = capture.map(drop);
            let received = received.join().unwrap();
            let [engine, twin] = [engine, twin].map(|r| r.map(|r| r.join().unwrap()));
            capture?;
            silence.map(|p| p.join().unwrap()).transpose()?;
            Ok::<_, Error>((played?, engine.transpose()?, twin.transpose()?, received))
        })?;
        drop(load);

        let seconds = |at: Instant| (at - start).as_secs_f64();
        println!(
            "played {} samples, player ran dry {:?}",
            played.iter().map(|p| p.samples).sum::<usize>(),
            played
                .iter()
                .flat_map(|p| &p.underruns)
                .map(|t| seconds(*t))
                .collect::<Vec<_>>()
        );
        let run = Run {
            level: options.level,
            played,
            start,
        };
        let (mut flags, mut queries) = (vec![], vec![]);
        let mut scored = vec![];
        for (name, recording) in [("engine", &engine), ("twin", &twin)] {
            if let Some(r) = recording {
                let (flagged, scores) = run.recording(name, r);
                flags.extend(flagged);
                queries.extend(r.queries.iter().map(|q| seconds(q.0)));
                scored.push(scores);
            }
        }
        let engine = engine.as_ref().zip(scored.first().map(Vec::as_slice));
        run.app(&received, &flags, &queries, engine)
    }

    struct Run {
        level: f64,
        played: Vec<Played>,
        start: Instant,
    }

    /// A burst that was scored, and where its recording starts.
    struct Scored<'a> {
        burst: &'a Played,
        first: usize,
        score: Score,
    }

    impl Run {
        fn seconds(&self, at: Instant) -> f64 {
            (at - self.start).as_secs_f64()
        }

        /// Scores each burst by itself: where one starts in the recording depends on the silence
        /// before it. `at` is when a sample arrived, `index` the first to arrive at a time.
        fn score(
            &self,
            name: &str,
            x: &[f32],
            at: impl Fn(usize) -> f64,
            index: impl Fn(Instant) -> usize,
        ) -> Vec<Scored<'_>> {
            let mut out = vec![];
            for (i, burst) in self.played.iter().enumerate() {
                let first = index(burst.start);
                let end = self.played.get(i + 1).map_or(x.len(), |b| index(b.start));
                match score(&x[first..end], self.level, burst.samples) {
                    Ok(score) => {
                        self.print(name, first, &score, &at);
                        out.push(Scored {
                            burst,
                            first,
                            score,
                        });
                    }
                    Err(e) => println!("{name}: NOT SCORED, {e}"),
                }
            }
            if self.played.len() > 1 {
                println!(
                    "{name}: {} faults in all, {} of {} bursts have some",
                    out.iter().map(|s| s.score.faults.len()).sum::<usize>(),
                    out.iter().filter(|s| !s.score.faults.is_empty()).count(),
                    self.played.len()
                );
            }
            out
        }

        fn print(&self, name: &str, first: usize, s: &Score, at: impl Fn(usize) -> f64) {
            println!(
                "{name}: {} faults in {:.2} s; level {:+.4} dB; usual error {:.1e}, fault above {:.1e}",
                s.faults.len(),
                s.scored as f64 / 48_000.0,
                20.0 * s.gain.log10(),
                s.noise,
                s.threshold
            );
            for f in s.faults.iter().take(40) {
                println!(
                    "  {:9.3} s  {}: {} samples long, {:+} samples lost, {} zeros, error {:.3}",
                    at(first + f.start),
                    f.kind(),
                    f.end - f.start,
                    f.shift,
                    f.zeros,
                    f.error
                );
            }
        }

        /// Prints how long a packet comes out after its last sample was played by the device, and
        /// after Windows handed that sample to the `engine` recorder. The first is below zero when
        /// Windows captures ahead of playing; how far ahead changes each time the device starts.
        /// Packets before the last fault of a burst are left out: which sample is in them is not
        /// certain.
        fn delay(
            &self,
            received: &[Received],
            scored: &[Scored<'_>],
            engine: Option<(&Recording, &[Scored<'_>])>,
        ) -> Result<(), Error> {
            // What the encoder's delay adds before a sample is in the decoded signal.
            let lookahead = OpusFrameEncoder::new(BITRATE)?
                .codec_mut()
                .get_lookahead()?;
            let clocks = (Instant::now(), wasapi::qpc_seconds());
            let mono = ws_proto::mono_now() as f64 / 1e3;
            let (mut played, mut delivered) = (vec![], vec![]);
            let (mut errors, mut leads) = (vec![], vec![]);
            let mut in_front = vec![];
            for s in scored {
                let (mut error, mut lead) = (vec![], vec![]);
                // Silent packets sent together with the first one that has sound in it.
                let start = -s.score.offset - f64::from(lookahead);
                let sound = (s.first + start.max(0.0) as usize) / FRAME_SAMPLES;
                let silent = received[..sound]
                    .iter()
                    .rev()
                    .take_while(|r| received[sound].at - r.at < Duration::from_millis(3))
                    .count();
                in_front.push(silent * FRAME_SAMPLES / 48);
                let clean = s.score.faults.last().map_or(0, |f| f.end) + 2 * FRAME_SAMPLES;
                let recorded = engine.and_then(|(r, scored)| {
                    let e = scored.iter().find(|e| std::ptr::eq(e.burst, s.burst))?;
                    // After a fault the numbers of the samples before it are not known.
                    e.score.faults.is_empty().then_some((r, e))
                });
                for (i, r) in received[s.first / FRAME_SAMPLES..].iter().enumerate() {
                    let last = i * FRAME_SAMPLES + FRAME_SAMPLES - 1;
                    let sample = last as f64 + s.score.offset + f64::from(lookahead);
                    if last < clean || sample < 0.0 {
                        continue;
                    }
                    if sample >= s.burst.samples as f64 {
                        break;
                    }
                    let into = sample / 48_000.0;
                    let positions = &s.burst.positions;
                    let near = positions.partition_point(|p| p.0 < into);
                    if let Some((position, at)) = positions.get(near).or(positions.last()) {
                        let heard = at + into - position;
                        let out = clocks.1 - (clocks.0 - r.at).as_secs_f64();
                        played.push((out - heard) * 1e3);
                    }
                    if let Some((recording, e)) = recorded {
                        let index = e.first + (sample - e.score.offset) as usize;
                        let from = recording.arrival(index);
                        delivered.push((self.seconds(r.at) - self.seconds(from)) * 1e3);
                        lead.push(
                            r.packet.capture_time as f64 / 1e3 + 10.0 - mono
                                + (clocks.0 - from).as_secs_f64() * 1e3,
                        );
                        let captured =
                            recording.captured(index) - (FRAME_SAMPLES - 1) as f64 / 48_000.0;
                        let stamp = r.packet.capture_time as f64 / 1e3 - mono;
                        error.push(stamp - (captured - clocks.1) * 1e3);
                    }
                }
                for (mut ms, all) in [(error, &mut errors), (lead, &mut leads)] {
                    ms.sort_by(f64::total_cmp);
                    if !ms.is_empty() {
                        all.push([0, ms.len() / 2, ms.len() - 1].map(|i| ms[i]));
                    }
                }
            }
            println!("  silence sent in front of each returning sound (ms): {in_front:?}");
            // Two ideas of when a sample was captured: when Windows had it ready, and the time it
            // gives itself, which is when the sample is to be heard.
            for (name, all) in [("got", &leads), ("dates", &errors)] {
                if all.is_empty() {
                    continue;
                }
                println!(
                    "  capture_time ahead of when Windows {name} the sound (ms): {:.1} to {:.1}; \
                     median per burst {}",
                    all.iter().map(|e| e[0]).fold(f64::MAX, f64::min),
                    all.iter().map(|e| e[2]).fold(f64::MIN, f64::max),
                    all.iter()
                        .map(|e| format!("{:.1}", e[1]))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
            for (name, mut ms) in [
                ("the device played", played),
                ("the engine recorder got", delivered),
            ] {
                ms.sort_by(f64::total_cmp);
                if ms.is_empty() {
                    continue;
                }
                let part = |p: f64| ms[((ms.len() - 1) as f64 * p) as usize];
                println!(
                    "  packets came out this long after {name} their last sample (ms): \
                     median {:.2}, 5% {:.2}, 95% {:.2}, 99% {:.2}, longest {:.2}",
                    part(0.5),
                    part(0.05),
                    part(0.95),
                    part(0.99),
                    part(1.0)
                );
            }
            Ok(())
        }

        /// Prints what one of the recorders saw. Returns when Windows flagged a discontinuity, and
        /// the scores.
        fn recording(&self, name: &str, r: &Recording) -> (Vec<f64>, Vec<Scored<'_>>) {
            let count = |flag: i32| {
                r.buffers
                    .iter()
                    .filter(|b| b.flags & flag as u32 != 0)
                    .count()
            };
            println!(
                "{name}: buffer {} frames, {} packets; flags: discontinuity {}, timestamp error {}, \
                 silent {}; longest wait {:.1} ms; peak {:.4}, {} over 1.0",
                r.buffer_size,
                r.buffers.len(),
                count(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0),
                count(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0),
                count(AUDCLNT_BUFFERFLAGS_SILENT.0),
                r.longest_wait.as_secs_f64() * 1e3,
                r.peak,
                r.over
            );
            let mut flagged = vec![];
            for (i, b) in r.buffers.iter().enumerate() {
                let discontinuity = b.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                let step = i.checked_sub(1).map(|p| {
                    let p = &r.buffers[p];
                    (
                        b.device_position as i64 - p.device_position as i64 - i64::from(p.frames),
                        (b.qpc as f64 - p.qpc as f64) / 1e4,
                        (b.at - p.at).as_secs_f64() * 1e3,
                    )
                });
                if discontinuity {
                    flagged.push(self.seconds(b.at));
                }
                let jumped = step.is_some_and(|(position, _, _)| position != 0);
                if (discontinuity || jumped) && flagged.len() <= 40 {
                    println!(
                        "  {:9.3} s  buffer {i}: flags {}, position jump, QPC step and wait (ms) {step:?}",
                        self.seconds(b.at),
                        b.flags
                    );
                }
            }
            self.backlog(r);
            let gaps = r.buffers.windows(2).map(|w| w[1].at - w[0].at);
            let late = gaps.clone().filter(|g| g.as_millis() >= 30).count();
            println!(
                "  longest time between packets {:.1} ms, {late} of 30 ms or more",
                gaps.max().unwrap_or_default().as_secs_f64() * 1e3
            );
            if !r.queries.is_empty() {
                let mut ms: Vec<f64> = r.queries.iter().map(|q| q.1.as_secs_f64() * 1e3).collect();
                ms.sort_by(f64::total_cmp);
                println!(
                    "  {} default device queries: median {:.2} ms, 90% {:.2}, longest {:.2}",
                    ms.len(),
                    ms[ms.len() / 2],
                    ms[ms.len() * 9 / 10],
                    ms[ms.len() - 1]
                );
            }
            let scored = self.score(
                name,
                &r.left,
                |i| self.seconds(r.arrival(i)),
                |t| {
                    let b = r.buffers.partition_point(|b| b.at < t);
                    r.buffers.get(b).map_or(r.left.len(), |b| b.first)
                },
            );
            (flagged, scored)
        }

        /// Prints how old Windows says each packet is when it is read, and what GetCurrentPadding
        /// says next to it when packets start again after a pause.
        fn backlog(&self, r: &Recording) {
            let clocks = (Instant::now(), wasapi::qpc_seconds());
            let age = |b: &wasapi::Buffer| {
                let read = clocks.1 - (clocks.0 - b.at).as_secs_f64();
                (read - b.qpc as f64 / 1e7) * 1e3
            };
            let mut ages: Vec<f64> = r.buffers.iter().map(age).collect();
            ages.sort_by(f64::total_cmp);
            if ages.is_empty() {
                return;
            }
            println!(
                "  first sample's age by Windows' clock when read (ms): {:.1} to {:.1}, median {:.1}",
                ages[0],
                ages[ages.len() - 1],
                ages[ages.len() / 2]
            );
            let wakes = r
                .buffers
                .iter()
                .enumerate()
                .filter(|(i, b)| *i == 0 || (b.at - r.buffers[i - 1].at).as_millis() >= 100);
            for (i, b) in wakes.take(12) {
                let next: Vec<String> = r.buffers[i..]
                    .iter()
                    .take(6)
                    .map(|n| {
                        let after = (n.at - b.at).as_secs_f64() * 1e3;
                        format!("+{after:.0} {}/{}/{:.1}", n.frames, n.queued, age(n))
                    })
                    .collect();
                println!(
                    "    {:9.3} s  sound returns: +ms frames/padding/age {}",
                    self.seconds(b.at),
                    next.join(", ")
                );
            }
        }

        fn app(
            &self,
            received: &[Received],
            flags: &[f64],
            queries: &[f64],
            engine: Option<(&Recording, &[Scored<'_>])>,
        ) -> Result<(), Error> {
            let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo)?;
            let mut frame = [0f32; FRAME_SAMPLES * 2];
            let (mut left, mut peak, mut over) = (vec![], 0f32, 0);
            for r in received {
                decoder.decode_float(&r.packet.data, &mut frame, false)?;
                for v in frame.chunks_exact(2) {
                    let loudest = v[0].abs().max(v[1].abs());
                    peak = peak.max(loudest);
                    over += usize::from(loudest > 1.0);
                    left.push(v[0]);
                }
            }
            let lost = received
                .windows(2)
                .filter(|w| w[1].packet.sequence != w[0].packet.sequence + 1)
                .count();
            println!(
                "app: {} packets, {lost} sequence gaps; peak {peak:.4}, {over} over 1.0",
                received.len()
            );

            let ahead = |r: &Received| {
                ws_proto::mono_micros(r.at) as f64 / 1e3 - r.packet.capture_time as f64 / 1e3
            };
            let lag: Vec<f64> = received.iter().map(ahead).collect();
            let tenth = (lag.len() / 10).max(1);
            let median = |v: &[f64]| {
                let mut v = v.to_vec();
                v.sort_by(f64::total_cmp);
                v[v.len() / 2]
            };
            if !lag.is_empty() {
                println!(
                    "  packet sent this long after its capture_time (ms): {:.2} to {:.2}, median per \
                     tenth of the run {:?}",
                    lag.iter().copied().fold(f64::MAX, f64::min),
                    lag.iter().copied().fold(f64::MIN, f64::max),
                    lag.chunks(tenth)
                        .map(|c| (median(c) * 100.0).round() / 100.0)
                        .collect::<Vec<_>>()
                );
            }
            let mut steps = 0;
            for w in received.windows(2) {
                let step = w[1].packet.capture_time as i64 - w[0].packet.capture_time as i64;
                if step != 10_000 {
                    steps += 1;
                    if steps <= 40 {
                        println!(
                            "  {:9.3} s  capture_time stepped {:.3} ms",
                            self.seconds(w[1].at),
                            step as f64 / 1e3
                        );
                    }
                }
            }
            println!("  {steps} capture_time steps other than 10 ms");

            let at = |i: usize| self.seconds(received[i / FRAME_SAMPLES].at);
            let scored = self.score("app", &left, at, |t| {
                received.partition_point(|r| r.at < t) * FRAME_SAMPLES
            });
            self.delay(received, &scored, engine)?;
            let faults: Vec<f64> = scored
                .iter()
                .flat_map(|s| s.score.faults.iter().map(|f| at(s.first + f.start)))
                .collect();
            for (name, times) in [
                ("a discontinuity flag", flags),
                ("a default device query of the twin", queries),
                ("the player running dry", &self.dry()[..]),
            ] {
                let near = faults
                    .iter()
                    .filter(|f| times.iter().any(|t| (*t - **f).abs() < NEAR))
                    .count();
                println!("  {near} of {} faults within 50 ms of {name}", faults.len());
            }
            Ok(())
        }

        fn dry(&self) -> Vec<f64> {
            self.played
                .iter()
                .flat_map(|p| &p.underruns)
                .map(|t| self.seconds(*t))
                .collect()
        }
    }

    /// Shows the capture's own messages, such as "reopening", next to the numbers.
    mod log {
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Level, Metadata, Subscriber};

        pub struct Printer;

        struct Line(String);

        impl Visit for Line {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0 += &format!(" {}={value:?}", field.name());
            }
        }

        impl Subscriber for Printer {
            fn enabled(&self, m: &Metadata<'_>) -> bool {
                m.is_event() && *m.level() <= Level::DEBUG && m.target().starts_with("ws_audio")
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut line = Line(String::new());
                event.record(&mut line);
                println!("log {}:{}", event.metadata().level(), line.0);
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }
    }
}
