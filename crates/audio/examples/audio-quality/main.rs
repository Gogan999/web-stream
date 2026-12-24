//! Measures the quality of the host's Opus path, offline: nothing is played or captured.
//!
//! `cargo run --release -p ws-audio --example audio-quality -- out.json [file.wav ...]` prints the tables
//! and writes every number, per item, to `out.json`. `signal` and `score` are the two ends of a
//! measurement through a real browser (see `capture.rs`). `decode` turns the packets a sender dumped
//! (`WS_AUDIO_PACKETS`) into samples, to score the encoder's step alone.

mod capture;
mod codec;
mod material;
mod metrics;
mod resample;

use std::path::Path;

use opus::Application;

use codec::{Config, Encoded, Recovery};
use material::Item;
use metrics::{Reference, Scores};

pub type Error = Box<dyn std::error::Error>;

const BITRATES: [u32; 7] = [96, 128, 160, 192, 256, 320, 510];
const LOSS_PERCENT: [i32; 5] = [0, 1, 3, 5, 10];
/// Loss patterns averaged per item and rate: four seconds hold few losses.
const SEEDS: u64 = 8;
const BURST: f64 = 3.0;

fn number(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.3}")
    } else {
        "null".into()
    }
}

fn quoted(s: &str) -> String {
    let escaped: String = s
        .chars()
        .map(|c| match c {
            '"' | '\\' => format!("\\{c}"),
            c if c.is_control() => format!("\\u{:04x}", c as u32),
            c => c.to_string(),
        })
        .collect();
    format!("\"{escaped}\"")
}

fn object(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{}:{v}", quoted(k)))
        .collect();
    format!("{{{}}}", body.join(","))
}

fn array(items: &[String]) -> String {
    format!("[{}]", items.join(",\n"))
}

fn score_fields(s: &Scores) -> Vec<(&'static str, String)> {
    vec![
        ("snr_db", number(s.snr_db)),
        ("lsd_db", number(s.lsd_db)),
        ("nmr_db", number(s.nmr_db)),
        ("disturbed_pct", number(s.disturbed_pct)),
    ]
}

fn columns(s: &Scores) -> String {
    format!(
        "{:7.2} {:6.2} {:7.2} {:6.1}",
        s.snr_db, s.lsd_db, s.nmr_db, s.disturbed_pct
    )
}

const SCORE_HEADER: &str = " SNR dB LSD dB  NMR dB  dist%";

struct Source {
    name: String,
    reference: Reference,
}

struct Clean {
    scores: Vec<Scores>,
    kbps: f64,
    max_packet: usize,
    delay_ms: f64,
}

fn clean(sources: &[Source], config: Config) -> Result<Clean, Error> {
    let (mut scores, mut kbps) = (vec![], 0.0);
    let (mut max_packet, mut delay) = (0, 0);
    for source in sources {
        let input = source.reference.samples();
        let encoded = codec::encode(input, config)?;
        let out = codec::decode(&encoded, input.len() / 2, &[], Recovery::Plc)?;
        scores.push(source.reference.score(&out));
        kbps += encoded.kbps() / sources.len() as f64;
        max_packet = max_packet.max(encoded.max_packet());
        delay = encoded.delay;
    }
    Ok(Clean {
        scores,
        kbps,
        max_packet,
        delay_ms: f64::from(config.frame_ms) + delay as f64 / 48.0,
    })
}

fn result_json(name: &str, sources: &[Source], r: &Clean) -> String {
    let items: Vec<String> = sources
        .iter()
        .zip(&r.scores)
        .map(|(source, s)| {
            let mut fields = vec![("item", quoted(&source.name))];
            fields.extend(score_fields(s));
            object(&fields)
        })
        .collect();
    let mut fields = vec![
        ("config", quoted(name)),
        ("kbps", number(r.kbps)),
        ("delay_ms", number(r.delay_ms)),
        ("max_packet_bytes", r.max_packet.to_string()),
    ];
    fields.extend(score_fields(&Scores::mean(&r.scores)));
    fields.push(("items", array(&items)));
    object(&fields)
}

fn result_row(name: &str, r: &Clean) -> String {
    format!(
        "{name:<32} {} {:6.1} {:5.1} {:6}",
        columns(&Scores::mean(&r.scores)),
        r.kbps,
        r.delay_ms,
        r.max_packet
    )
}

fn result_header() -> String {
    format!("{:<32} {SCORE_HEADER}   kb/s delay  maxpk", "config")
}

fn matrix(sources: &[Source], json: &mut Vec<String>) -> Result<(), Error> {
    println!("\n== Codec matrix, no loss (mean over items) ==");
    println!("delay: frame + codec lookahead, ms. maxpk: largest packet, bytes.\n");
    println!("{}", result_header());
    for application in [Application::LowDelay, Application::Audio] {
        for frame_ms in [10, 20] {
            for music in [false, true] {
                for bitrate in BITRATES {
                    let config = Config {
                        application,
                        music,
                        ..Config::host(bitrate * 1000, frame_ms)
                    };
                    let r = clean(sources, config)?;
                    println!("{}", result_row(&config.name(), &r));
                    json.push(result_json(&config.name(), sources, &r));
                }
            }
        }
    }
    Ok(())
}

fn production(sources: &[Source]) -> Result<(), Error> {
    for (bitrate, frame_ms) in [(128, 10), (510, 20)] {
        let config = Config::host(bitrate * 1000, frame_ms);
        let r = clean(sources, config)?;
        println!("\n== Per item: {} ==\n", config.name());
        println!("{:<32} {SCORE_HEADER}", "item");
        for (source, s) in sources.iter().zip(&r.scores) {
            println!("{:<32} {}", source.name, columns(s));
        }
    }

    Ok(())
}

struct LossRun {
    scores: Scores,
    item_scores: Vec<Scores>,
    kbps: f64,
    extra_kbps: f64,
    /// Packets able to carry a redundant copy.
    carried_pct: f64,
    modes: [f64; 3],
    lost_pct: f64,
}

/// One item's share of a [`LossRun`].
struct ItemLoss {
    scores: Vec<Scores>,
    kbps: f64,
    extra_kbps: f64,
    carried_pct: f64,
    modes: [f64; 3],
    lost: usize,
    packets: usize,
}

fn item_loss(
    item: usize,
    source: &Source,
    config: Config,
    recovery: Recovery,
    percent: i32,
    burst: f64,
) -> Result<ItemLoss, Error> {
    let plain = Config {
        fec: false,
        expected_loss: 0,
        ..config
    };
    let input = source.reference.samples();
    let encoded: Encoded = codec::encode(input, config)?;
    let (added, carried_pct) = match recovery {
        Recovery::Red | Recovery::RedWithinMtu => codec::red_cost(&encoded, recovery),
        _ => (0.0, 0.0),
    };
    let kbps = encoded.kbps() + added;
    let extra_kbps = if config != plain {
        kbps - codec::encode(input, plain)?.kbps()
    } else {
        added
    };
    let mut result = ItemLoss {
        scores: vec![],
        kbps,
        extra_kbps,
        carried_pct,
        modes: encoded.modes(),
        lost: 0,
        packets: 0,
    };
    for seed in 0..if percent == 0 { 1 } else { SEEDS } {
        // The same losses for every method with the same frame length.
        let lost = codec::loss_pattern(
            encoded.packets.len(),
            f64::from(percent) / 100.0,
            burst,
            1000 + 100 * item as u64 + seed,
        );
        result.lost += lost.iter().filter(|&&l| l).count();
        result.packets += lost.len();
        let out = codec::decode(&encoded, input.len() / 2, &lost, recovery)?;
        result.scores.push(source.reference.score(&out));
    }
    Ok(result)
}

fn loss_run(
    sources: &[Source],
    config: Config,
    recovery: Recovery,
    percent: i32,
    burst: f64,
) -> Result<LossRun, Error> {
    // A thread per item: decoding and scoring every seed is most of the run time.
    let items = std::thread::scope(|scope| {
        let threads: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(item, source)| {
                scope.spawn(move || {
                    item_loss(item, source, config, recovery, percent, burst)
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().expect("a scoring thread panicked"))
            .collect::<Result<Vec<_>, String>>()
    })?;
    let n = items.len() as f64;
    let mean = |f: &dyn Fn(&ItemLoss) -> f64| items.iter().map(f).sum::<f64>() / n;
    let scores: Vec<Scores> = items.iter().flat_map(|i| i.scores.clone()).collect();
    let lost: usize = items.iter().map(|i| i.lost).sum();
    let packets: usize = items.iter().map(|i| i.packets).sum();
    Ok(LossRun {
        scores: Scores::mean(&scores),
        item_scores: items.iter().map(|i| Scores::mean(&i.scores)).collect(),
        kbps: mean(&|i| i.kbps),
        extra_kbps: mean(&|i| i.extra_kbps),
        carried_pct: mean(&|i| i.carried_pct),
        modes: std::array::from_fn(|m| mean(&|i| i.modes[m])),
        lost_pct: 100.0 * lost as f64 / packets as f64,
    })
}

fn loss(sources: &[Source], json: &mut Vec<String>) -> Result<(), Error> {
    println!("\n== Packet loss (mean over items and {SEEDS} seeds) ==");
    println!("burst: mean burst of {BURST} packets. +kb/s: against plain at the same settings.");
    println!("carry%: packets with a redundant copy. silk/hyb%: packets that can hold FEC data.");
    println!("plc-L: concealment with the encoder told to expect the loss.");
    println!("red needs one more frame of receive buffering, as fec does.\n");
    println!(
        "{:<24} {:<10} {:>4} {:<6} {SCORE_HEADER}   kb/s  +kb/s carry% silk% hyb% lost%",
        "config", "method", "loss", "kind"
    );
    let base = |bitrate: u32, frame_ms: u32, application| Config {
        application,
        ..Config::host(bitrate * 1000, frame_ms)
    };
    let (low, audio) = (Application::LowDelay, Application::Audio);
    let groups = [
        base(128, 10, low),
        base(128, 20, low),
        base(510, 10, low),
        base(510, 20, low),
        // The highest of these bitrates whose two copies still fit one datagram.
        base(256, 10, low),
        base(192, 20, low),
        base(128, 10, audio),
        base(128, 20, audio),
        base(64, 20, low),
        base(64, 20, audio),
        base(32, 20, audio),
    ];
    for config in groups {
        for percent in LOSS_PERCENT {
            for (burst, kind) in [(1.0, "random"), (BURST, "burst")] {
                if percent == 0 && kind == "burst" {
                    continue;
                }
                let told = Config {
                    expected_loss: percent,
                    ..config
                };
                let mut methods = vec![("plc", config, Recovery::Plc)];
                if percent > 0 {
                    methods.push(("plc-L", told, Recovery::Plc));
                }
                if config.application == audio {
                    let fec = Config { fec: true, ..told };
                    methods.push(("fec", fec, Recovery::Fec));
                    // The same stream without using the FEC data, to separate what recovery
                    // gains from what carrying it costs.
                    if percent > 0 {
                        methods.push(("fec-unused", fec, Recovery::Plc));
                    }
                }
                methods.push(("red", config, Recovery::Red));
                methods.push(("red-mtu", config, Recovery::RedWithinMtu));
                for (method, config_run, recovery) in methods {
                    let r = loss_run(sources, config_run, recovery, percent, burst)?;
                    let name = config.name().replace(" auto", "");
                    println!(
                        "{name:<24} {method:<10} {percent:>3}% {kind:<6} {} {:6.1} {:6.1} {:6.1} \
                         {:5.0} {:4.0} {:5.2}",
                        columns(&r.scores),
                        r.kbps,
                        r.extra_kbps,
                        r.carried_pct,
                        r.modes[0],
                        r.modes[1],
                        r.lost_pct
                    );
                    let mut fields = vec![
                        ("config", quoted(&name)),
                        ("method", quoted(method)),
                        ("recovery", quoted(recovery.name())),
                        ("loss_pct", percent.to_string()),
                        ("kind", quoted(kind)),
                        ("kbps", number(r.kbps)),
                        ("extra_kbps", number(r.extra_kbps)),
                        ("carried_pct", number(r.carried_pct)),
                        ("silk_pct", number(r.modes[0])),
                        ("hybrid_pct", number(r.modes[1])),
                        ("celt_pct", number(r.modes[2])),
                        ("realized_loss_pct", number(r.lost_pct)),
                    ];
                    fields.extend(score_fields(&r.scores));
                    let per_item: Vec<String> = sources
                        .iter()
                        .zip(&r.item_scores)
                        .map(|(source, s)| {
                            let mut fields = vec![("item", quoted(&source.name))];
                            fields.extend(score_fields(s));
                            object(&fields)
                        })
                        .collect();
                    fields.push(("items", array(&per_item)));
                    json.push(object(&fields));
                }
            }
        }
    }
    Ok(())
}

fn resampler(json: &mut Vec<String>) {
    println!("\n== Fallback resampler to 48 kHz, one sine at a time ==");
    println!("gain: at the input frequency. alias: everything else, relative to the input.");
    println!("error: against an ideal resampler's output, relative to the input.\n");
    println!("  from Hz    sine Hz  gain dB  alias dB  error dB");
    for p in resample::all() {
        println!(
            "{:>9} {:>10} {:>8} {:9.1} {:9.1}",
            p.rate,
            p.hz,
            p.gain_db.map_or("-".into(), |g| format!("{g:.2}")),
            p.alias_db,
            p.error_db
        );
        json.push(object(&[
            ("rate", p.rate.to_string()),
            ("hz", number(p.hz)),
            ("gain_db", p.gain_db.map_or("null".into(), number)),
            ("alias_db", number(p.alias_db)),
            ("error_db", number(p.error_db)),
        ]));
    }
}

fn main() -> Result<(), Error> {
    let mut args = std::env::args().skip(1);
    let Some(out) = args.next() else {
        return Err("usage: audio-quality <out.json> [file.wav ...]".into());
    };
    match out.as_str() {
        "signal" => {
            let rest: Vec<String> = args.collect();
            let [path, lead_ms, item_ms] = rest.as_slice() else {
                return Err("usage: audio-quality signal <out.f32> <lead ms> <item ms>".into());
            };
            let layout = capture::Layout {
                lead_ms: lead_ms.parse()?,
                item_ms: item_ms.parse()?,
            };
            return capture::write_signal(Path::new(path), layout);
        }
        "score" => {
            let rest: Vec<String> = args.collect();
            let [recording, kbps, frame_ms, lead_ms, item_ms] = rest.as_slice() else {
                return Err(
                    "usage: audio-quality score <recording.f32> <kb/s> <frame ms> \
                            <lead ms> <item ms>"
                        .into(),
                );
            };
            let layout = capture::Layout {
                lead_ms: lead_ms.parse()?,
                item_ms: item_ms.parse()?,
            };
            let (kbps, frame_ms) = (kbps.parse()?, frame_ms.parse()?);
            return capture::score(Path::new(recording), kbps, frame_ms, layout);
        }
        "decode" => {
            let rest: Vec<String> = args.collect();
            let [packets, out] = rest.as_slice() else {
                return Err("usage: audio-quality decode <packets> <out.f32>".into());
            };
            let samples = codec::decode_dump(&std::fs::read(packets)?)?;
            let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
            return Ok(std::fs::write(out, bytes)?);
        }
        _ => {}
    }
    let mut items: Vec<Item> = material::generated();
    for path in args {
        items.push(material::wav(Path::new(&path))?);
    }
    let sources: Vec<Source> = items
        .into_iter()
        .map(|item| Source {
            name: item.name,
            reference: Reference::new(item.samples),
        })
        .collect();
    println!("Opus: {}", opus::version());
    println!("NMR: Bark-band approximation (not PEAQ); lower is better, above 0 dB the error is");
    println!("over the mask on average. dist%: frames with any band over it.");
    let names: Vec<&str> = sources.iter().map(|s| s.name.as_str()).collect();
    println!("Items: {}", names.join(", "));

    let (mut codecs, mut losses, mut resamples) = (vec![], vec![], vec![]);
    matrix(&sources, &mut codecs)?;
    production(&sources)?;
    loss(&sources, &mut losses)?;
    resampler(&mut resamples);
    let json = object(&[
        ("opus", quoted(opus::version())),
        ("codec", array(&codecs)),
        ("loss", array(&losses)),
        ("resampler", array(&resamples)),
    ]);
    std::fs::write(&out, json)?;
    println!("\nJSON written to {out}");
    Ok(())
}
