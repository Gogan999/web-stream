//! Turns the monitors off, wakes them as the host does for a connecting browser, and prints how
//! long they took.

#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use ws_host::wake::{self, DisplayState, Step, Wake};

const USAGE: &str = "\
wake-test --state              print the display state and the displays; changes nothing
wake-test --turn-monitors-off  TURNS THIS PC'S MONITORS OFF for a few seconds, then wakes them
                               and prints how long that took. If the screens are still black
                               after about 20 s, move the mouse or press Shift.
";

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let off = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--state"] => false,
        ["--turn-monitors-off"] => true,
        _ => {
            print!("{USAGE}");
            return Ok(());
        }
    };
    wake::watch_display_state();
    // Windows reports the current state shortly after registering.
    std::thread::sleep(Duration::from_millis(500));
    let before = ws_capture::list_displays()?;
    println!("display state: {:?}", wake::display_state());
    for d in &before {
        println!("display {}: {} {}x{}", d.id.0, d.name, d.width, d.height);
    }
    if off {
        measure(&before.iter().map(|d| Some(d.id)).collect::<Vec<_>>())?;
    }
    Ok(())
}

#[cfg(windows)]
fn measure(wanted: &[Option<ws_proto::DisplayId>]) -> anyhow::Result<()> {
    println!(
        "\nTurning ALL monitors off in 5 s, waking them 8 s later (Ctrl+C cancels).\n\
         Don't touch the mouse or keyboard. A PC with Modern Standby may go to sleep instead.\n\
         If the screens are still black after about 20 s, move the mouse or press Shift."
    );
    std::thread::sleep(Duration::from_secs(5));
    let mut list = Changes {
        since: Instant::now(),
        last: ws_capture::list_displays().unwrap_or_default(),
    };
    println!("t = 0: turning the monitors off");
    turn_monitors_off()?;
    while list.since.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(wake::TICK);
        list.look();
    }
    let state = wake::display_state();
    println!(
        "while off: state {state:?}, {} display(s) listed",
        list.last.len()
    );
    if !wake::should_nudge(state) {
        println!("the monitors did not stay off; nothing to measure");
        return Ok(());
    }

    println!("t = {:.2} s: nudging", list.since.elapsed().as_secs_f64());
    let start = Instant::now();
    wake::wake_displays();
    let mut waking = Wake::new(start);
    waking.nudged(start, state);
    let (mut on, mut all, mut result) = (None, None, None);
    // Past the end of the wait, to catch a monitor that drops out again.
    while result.is_none() || start.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(wake::TICK);
        let state = wake::display_state();
        list.look();
        if state == Some(DisplayState::On) {
            on.get_or_insert(start.elapsed());
        }
        if wake::listed(&list.last, wanted) {
            all.get_or_insert(start.elapsed());
        }
        if result.is_some() {
            continue;
        }
        match waking.step(Instant::now(), state, &list.last, wanted) {
            Step::Wait { nudge: true } => {
                println!("still off; nudging again");
                wake::wake_displays();
            }
            Step::Wait { nudge: false } => {}
            Step::Done(report) => result = Some(report),
        }
    }
    println!("state on after:       {on:?}");
    println!("all listed after:     {all:?}");
    println!("result:               {:?}", result.flatten());
    Ok(())
}

/// Prints the display list each time it changes.
#[cfg(windows)]
struct Changes {
    since: Instant,
    last: Vec<ws_proto::DisplayInfo>,
}

#[cfg(windows)]
impl Changes {
    fn look(&mut self) {
        let now = ws_capture::list_displays().unwrap_or_default();
        if now == self.last {
            return;
        }
        let shown: Vec<String> = now
            .iter()
            .map(|d| format!("{} ({}x{} at {},{})", d.id.0, d.width, d.height, d.x, d.y))
            .collect();
        println!(
            "t = {:.2} s: displays now [{}]",
            self.since.elapsed().as_secs_f64(),
            shown.join(", ")
        );
        self.last = now;
    }
}

/// Asks through a hidden window of our own: a broadcast can hang on a stuck window.
#[cfg(windows)]
fn turn_monitors_off() -> anyhow::Result<()> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SC_MONITORPOWER, SendMessageW, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_SYSCOMMAND,
    };
    use windows::core::w;

    // SAFETY: a built-in window class and no pointers of ours.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("wake-test"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }?;
    // SAFETY: our own window, on this thread; 2 means off.
    unsafe {
        SendMessageW(
            window,
            WM_SYSCOMMAND,
            Some(WPARAM(SC_MONITORPOWER as usize)),
            Some(LPARAM(2)),
        )
    };
    // SAFETY: created above on this thread.
    unsafe { DestroyWindow(window) }?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    print!("{USAGE}\nwake-test does nothing on this system.\n");
}
