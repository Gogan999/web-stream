//! `WS_DIAG` as a program sees it: `diag!` writes to the file it names, and with it off nothing is
//! written and the arguments are not even evaluated.
//!
//! The switch is read once per process, so each case runs this test again in a process of its own,
//! with the variable set for it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use ws_diag::diag;

/// Set in the second process: which case it is.
const CASE: &str = "WS_DIAG_TEST_CASE";

/// Runs the test `name` again with `WS_DIAG` set to `value`.
fn run_case(name: &str, value: &Path) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CASE, name)
        .env("WS_DIAG", value)
        .output()
        .unwrap()
}

fn in_case(name: &str) -> bool {
    std::env::var(CASE).is_ok_and(|c| c == name)
}

#[test]
fn a_path_turns_the_log_on() {
    const NAME: &str = "a_path_turns_the_log_on";
    if in_case(NAME) {
        assert!(ws_diag::enabled());
        let path = ws_diag::path().unwrap();
        diag!("first", "n={}", 1);
        diag!("second", "n={} s={:?}", 2, Some(0.5));
        // The writer thread is not waited for when a process ends.
        let deadline = Instant::now() + Duration::from_secs(30);
        let written = || std::fs::read_to_string(&path).unwrap();
        while !written().contains("Some(0.5)\n") {
            assert!(Instant::now() < deadline, "nothing written");
            std::thread::sleep(Duration::from_millis(10));
        }
        return;
    }
    let path: PathBuf =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("diag-{}.log", std::process::id()));
    let out = run_case(NAME, &path);
    let log = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    assert!(out.status.success(), "{out:?}");
    let log = log.unwrap();
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.splitn(4, ' ').collect()).collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert_eq!(lines[0][2..], ["first", "n=1"]);
    assert_eq!(lines[1][2..], ["second", "n=2 s=Some(0.5)"]);
    for l in &lines {
        l[0].parse::<u64>().expect("Unix milliseconds");
        l[1].parse::<f64>().expect("milliseconds since the start");
    }
}

#[test]
fn zero_turns_it_off() {
    const NAME: &str = "zero_turns_it_off";
    if in_case(NAME) {
        assert!(!ws_diag::enabled());
        assert_eq!(ws_diag::path(), None);
        let mut evaluated = false;
        diag!("never", "{}", {
            evaluated = true;
            1
        });
        assert!(!evaluated, "the arguments of a line nobody logs cost time");
        return;
    }
    let out = run_case(NAME, Path::new("0"));
    assert!(out.status.success(), "{out:?}");
}
