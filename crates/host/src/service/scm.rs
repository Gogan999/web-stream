//! Installing the service, and the service itself: a supervisor that keeps one session host running
//! on the PC's own screen.
//!
//! The supervisor sleeps until the host exits, Windows reports a session change or asks it to stop,
//! and looks around by itself only every few seconds (`super::supervise_wait`). It used to look
//! twice a second, all day, on a PC nobody streams from; `WS_G50_WAKEUPS=old` restores that (see
//! `crate::footprint`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use super::{control, launch};

pub const SERVICE_NAME: &str = "web-stream";
const DISPLAY_NAME: &str = "web-stream host";
const DESCRIPTION: &str = "Streams this PC to a paired browser, including the sign-in \
     screen, UAC prompts and programs running as administrator.";
/// The service's copy of the tray app's exe.
const EXE_NAME: &str = "ws-host.exe";
const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
    .union(ServiceAccess::START)
    .union(ServiceAccess::STOP)
    .union(ServiceAccess::CHANGE_CONFIG)
    .union(ServiceAccess::DELETE);

/// How long the host gets to quit before it is killed.
const QUIT_TIMEOUT: Duration = Duration::from_secs(10);

fn known_folder(id: &GUID) -> anyhow::Result<PathBuf> {
    // SAFETY: the returned string is freed below.
    let p = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .context("SHGetKnownFolderPath")?;
    // SAFETY: a valid NUL-terminated string from the shell.
    let path = unsafe { p.to_string() }.map(PathBuf::from);
    // SAFETY: allocated by the shell with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(p.0.cast())) };
    Ok(path?)
}

/// Where the service's copy of the host lives: under Program Files.
fn install_dir() -> anyhow::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join("web-stream"))
}

/// The service's data: certificate, paired browsers, logs, the control pipe's name.
pub fn data_dir() -> anyhow::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_Windows)?
        .join(r"System32\config\systemprofile\AppData\Local\web-stream"))
}

/// The network host's data (certificate, paired browsers).
pub fn network_dir() -> anyhow::Result<PathBuf> {
    Ok(data_dir()?.join("network"))
}

/// Makes the network host's folder and sets its permissions, and moves in what the service kept in
/// its own folder before the split.
pub(super) fn prepare_network_dir() -> anyhow::Result<(PathBuf, bool)> {
    let dir = network_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    launch::secure_dir(&dir, launch::NETWORK_DIR_SDDL)?;
    let low = label_network_dir(&dir);
    move_network_files(&data_dir()?, &dir)?;
    Ok((dir, low))
}

/// Moves the network host's files from `old` to `dir`. One that is in both stays as it is in
/// `dir`: that is the one the network host has used since.
fn move_network_files(old: &Path, dir: &Path) -> anyhow::Result<()> {
    for name in super::NETWORK_FILES {
        let from = old.join(name);
        let Ok(contents) = std::fs::read(&from) else {
            continue;
        };
        match write_new(&dir.join(name), &contents) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("move {name} for the network host")),
        }
        let _ = std::fs::remove_file(&from);
    }
    Ok(())
}

/// Labels the network host's folder, and the files already in it, low integrity.
fn label_network_dir(dir: &Path) -> bool {
    if let Err(e) = launch::label_dir(dir, launch::NETWORK_DIR_LABEL_SDDL) {
        tracing::warn!("the network host runs without low integrity: {e:#}");
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut all = true;
    for entry in entries.flatten() {
        if let Err(e) = launch::label_file(&entry.path(), launch::NETWORK_FILE_LABEL_SDDL) {
            tracing::warn!("the network host runs without low integrity: {e:#}");
            all = false;
        }
    }
    all
}

/// Creates `path` with `contents`, failing if anything is there already.
fn write_new(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)
}

fn manager(access: ServiceManagerAccess) -> anyhow::Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(admin_hint)
}

fn admin_hint(e: windows_service::Error) -> anyhow::Error {
    if let windows_service::Error::Winapi(io) = &e {
        if io.raw_os_error() == Some(5) {
            return anyhow::anyhow!(
                "access denied: run this from an administrator prompt (Run as administrator)"
            );
        }
    }
    e.into()
}

/// Whether opening the service failed because there is none (ERROR_SERVICE_DOES_NOT_EXIST).
fn not_installed(e: &windows_service::Error) -> bool {
    matches!(e, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(1060))
}

fn open_installed(manager: &ServiceManager) -> anyhow::Result<Option<Service>> {
    match manager.open_service(SERVICE_NAME, ACCESS) {
        Ok(s) => Ok(Some(s)),
        Err(e) if not_installed(&e) => Ok(None),
        Err(e) => Err(admin_hint(e)),
    }
}

pub fn install(args: &[String]) -> anyhow::Result<String> {
    let opts = super::check_install_args(args)?;
    let args = &copy_certificate(args, &opts)?;
    let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let existing = open_installed(&manager)?;
    if let Some(s) = &existing {
        stop_and_wait(s)?;
    }
    let exe = install_exe()?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: ["service", "run"]
            .into_iter()
            .map(OsString::from)
            .chain(args.iter().map(OsString::from))
            .collect(),
        dependencies: Vec::new(),
        // LocalSystem.
        account_name: None,
        account_password: None,
    };
    let service = match existing {
        Some(s) => {
            s.change_config(&info).context("update the service")?;
            s
        }
        None => manager
            .create_service(&info, ACCESS)
            .context("create the service")?,
    };
    service.set_description(DESCRIPTION)?;
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(5),
            };
            3
        ]),
    })?;
    service.start::<&str>(&[]).context("start the service")?;
    Ok(format!(
        "Installed and started the {SERVICE_NAME} service ({}).\n\
         Its data (certificate, paired browsers, logs) is in {}.\n\n\
         It uses the same ports as the tray app's own host, so the tray app no longer hosts \
         while the service is installed: it shows and controls the service instead. The \
         service has its own certificate and paired browsers: pair again from the tray app.",
        exe.display(),
        data_dir()?.display()
    ))
}

/// The service's data folder and the files directly in it: full access for SYSTEM and
/// administrators, nobody else.
fn secure_data_dir(dir: &Path) -> anyhow::Result<()> {
    launch::secure_dir(dir, launch::DATA_DIR_SDDL)?;
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            launch::secure_file(&entry.path(), launch::DATA_FILE_SDDL)?;
        }
    }
    Ok(())
}

/// Whether the service is installed (`Some`), and running.
pub fn query() -> anyhow::Result<Option<bool>> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(s) => Ok(Some(
            s.query_status()?.current_state != ServiceState::Stopped,
        )),
        Err(e) if not_installed(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The host reads `--cert` and `--key` as LocalService (or SYSTEM): copies them into the network
/// host's data folder.
fn copy_certificate(
    args: &[String],
    opts: &crate::options::ServeOptions,
) -> anyhow::Result<Vec<String>> {
    let (args, copies) = files_to_copy(args, opts);
    if copies.is_empty() {
        return Ok(args);
    }
    // Where the network host reads them.
    let (dir, _) = prepare_network_dir()?;
    copy_files(args, &copies, &dir)
}

/// A file the service keeps its own copy of: the flag that names it, the file, the copy's name.
type FileCopy<'a> = (&'static str, &'a Path, &'static str);

/// The files `opts` names, and `args` with a flag for each of them: a named tunnel's token has a
/// default place, so its flag may be missing.
fn files_to_copy<'a>(
    args: &[String],
    opts: &'a crate::options::ServeOptions,
) -> (Vec<String>, Vec<FileCopy<'a>>) {
    let mut copies: Vec<FileCopy<'a>> = Vec::new();
    if let Some((cert, key)) = &opts.cert {
        copies.push(("--cert", cert, super::CERT_COPY));
        copies.push(("--key", key, super::KEY_COPY));
    }
    let mut args = args.to_vec();
    if let Some(crate::options::TunnelOptions {
        kind: crate::options::TunnelKind::Named { token_file, .. },
        ..
    }) = &opts.tunnel
    {
        if !args.iter().any(|a| a == "--tunnel-token-file") {
            args.extend(["--tunnel-token-file".into(), String::new()]);
        }
        copies.push(("--tunnel-token-file", token_file, super::TOKEN_COPY));
    }
    (args, copies)
}

/// Copies `copies` into `dir`, over older copies, and points their flags in `args` at them.
fn copy_files(
    mut args: Vec<String>,
    copies: &[FileCopy<'_>],
    dir: &Path,
) -> anyhow::Result<Vec<String>> {
    for &(flag, src, name) in copies {
        let dest = dir.join(name);
        if !same_file(src, &dest) {
            let contents = std::fs::read(src).with_context(|| format!("read {}", src.display()))?;
            match std::fs::remove_file(&dest) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("replace {}", dest.display()));
                }
                _ => {}
            }
            write_new(&dest, &contents)
                .with_context(|| format!("copy {} to {}", src.display(), dest.display()))?;
        }
        args = super::replace_value(&args, flag, &dest.display().to_string());
    }
    Ok(args)
}

pub fn update() -> anyhow::Result<String> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open_installed(&manager)? else {
        bail!("the service is not installed: install it from the tray app's settings");
    };
    stop_and_wait(&service)?;
    let exe = install_exe()?;
    service.start::<&str>(&[]).context("start the service")?;
    Ok(format!(
        "Updated {} and restarted the service.",
        exe.display()
    ))
}

/// Starts the installed service.
pub fn start() -> anyhow::Result<String> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open_installed(&manager)? else {
        bail!("the service is not installed: install it from the tray app's settings");
    };
    if service.query_status()?.current_state == ServiceState::Stopped {
        service.start::<&str>(&[]).context("start the service")?;
    }
    Ok("Started the service.".into())
}

/// Stops the service until it is started again, or Windows starts.
pub fn stop() -> anyhow::Result<String> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open_installed(&manager)? else {
        bail!("the service is not installed");
    };
    stop_and_wait(&service)?;
    Ok("Stopped the service; it starts again with Windows.".into())
}

pub fn uninstall() -> anyhow::Result<String> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open_installed(&manager)? else {
        return Ok("The service is not installed.".into());
    };
    stop_and_wait(&service)?;
    service.delete().context("delete the service")?;
    drop(service);
    let dir = install_dir()?;
    let _ = std::fs::remove_file(dir.join(EXE_NAME));
    let _ = std::fs::remove_dir(&dir);
    Ok(format!(
        "Removed the service; its data stays in {}.",
        data_dir()?.display()
    ))
}

fn stop_and_wait(service: &Service) -> anyhow::Result<()> {
    let status = service.query_status()?;
    if status.current_state == ServiceState::Stopped {
        return Ok(());
    }
    if status.current_state != ServiceState::StopPending {
        service.stop().context("stop the service")?;
    }
    let deadline = Instant::now() + QUIT_TIMEOUT + Duration::from_secs(20);
    while Instant::now() < deadline {
        if service.query_status()?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!("the service did not stop")
}

/// Copies this exe to the install folder.
fn install_exe() -> anyhow::Result<PathBuf> {
    let src = std::env::current_exe()?;
    let dir = install_dir()?;
    let dest = dir.join(EXE_NAME);
    if same_file(&src, &dest) {
        return Ok(dest);
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join("ws-host.exe.new");
    std::fs::copy(&src, &tmp).with_context(|| format!("copy to {}", tmp.display()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::rename(&tmp, &dest) {
            Ok(()) => return Ok(dest),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(250)),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e).with_context(|| format!("replace {}", dest.display()));
            }
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The serve options from the service's command line (`service run...`), for the service thread the
/// dispatcher starts.
static SERVE_ARGS: OnceLock<Vec<String>> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// Runs as the service; started by the service control manager.
pub fn run(args: &[String]) -> anyhow::Result<()> {
    super::imp::harden_dll_search();
    let _ = SERVE_ARGS.set(crate::options::drop_retired_flags(args));
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).context(
        "not started by the service control manager (install it from the tray app's settings)",
    )?;
    Ok(())
}

/// Called by Windows. A panic in here is logged and then aborts the process, on purpose: that is
/// what makes the service control manager start the service again, while one caught here would leave
/// a service that says it runs and does nothing.
fn service_main(_: Vec<OsString>) {
    if let Err(e) = run_service() {
        tracing::error!("service stopped: {e:#}");
    }
}

enum Wake {
    Stop,
    SessionChange,
}

fn run_service() -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel();
    let polls = crate::footprint::wakeups_old();
    // Not a diagnostic line, see `wakeups_old`.
    tracing::info!("measurement switch WS_G50_WAKEUPS: old={polls}");
    // Without it the supervisor polls, as before.
    let signal = if polls {
        None
    } else {
        launch::Signal::new()
            .inspect_err(|e| tracing::warn!("the service polls its host: {e:#}"))
            .ok()
    };
    let wake = move |wake| {
        let _ = tx.send(wake);
        // After the send, so whoever it wakes finds the message.
        if let Some(signal) = signal {
            signal.set();
        }
    };
    // Called by Windows, so it must not panic: nothing in it can.
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            wake(Wake::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::SessionChange(_) => {
            wake(Wake::SessionChange);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    let set = |state, accept, wait, code| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: code,
            checkpoint: 0,
            wait_hint: wait,
            process_id: None,
        });
    };
    let ok = ServiceExitCode::Win32(0);
    set(
        ServiceState::Running,
        ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE,
        Duration::ZERO,
        ok,
    );
    let result = Supervisor::new().map(|mut s| {
        s.run(&rx, signal);
        set(
            ServiceState::StopPending,
            ServiceControlAccept::empty(),
            QUIT_TIMEOUT + Duration::from_secs(5),
            ok,
        );
        s.stop_host();
    });
    let code = match result {
        Ok(()) => ok,
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    set(
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        Duration::ZERO,
        code,
    );
    result
}

/// The sessions to move the host between, `(from, to)`, if the screen is no longer in the one the
/// host runs in. While no session has the screen (a switch under way) the host stays where it is.
fn host_move(host: Option<u32>, console: Option<u32>) -> Option<(u32, u32)> {
    let (from, to) = (host?, console?);
    (from != to).then_some((from, to))
}

/// The session to start a host in now: the one with the screen, unless a host runs already or the
/// last one failed too recently (`after` is when the next may start).
fn start_in(running: bool, console: Option<u32>, now: Instant, after: Instant) -> Option<u32> {
    console.filter(|_| !running && now >= after)
}

struct Host {
    child: launch::Child,
    /// The network host it serves the browser through, unless it runs the whole host itself.
    network: Option<Network>,
    pipe: String,
    started: Instant,
}

struct Network {
    child: launch::Child,
    /// The read end of its alive pipe (see [`launch::alive_pipe`]).
    alive: launch::Owned,
}

enum NetworkStart {
    /// With the session host's end of the link.
    Started(Network, launch::Owned),
    /// Run the whole host in the session host, as SYSTEM.
    CantSplit,
    /// Try again later.
    Failed(anyhow::Error),
}

/// How long the network host gets to end the session and close its sockets once the session host
/// has gone.
const NETWORK_QUIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Keeps one session host running in the console session.
struct Supervisor {
    exe: PathBuf,
    args: Vec<String>,
    data_dir: PathBuf,
    /// Set by the host to ask for Ctrl+Alt+Del; 0 if it couldn't be made.
    sas_event: usize,
    host: Option<Host>,
    /// The network host can't start on this PC (see [`STARTUP_FAILED`]): the session host runs the
    /// whole host until the service restarts.
    split_broken: bool,
    backoff: Duration,
    next_start: Instant,
}

impl Supervisor {
    fn new() -> anyhow::Result<Self> {
        let data_dir = data_dir()?;
        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("create {}", data_dir.display()))?;
        if let Err(e) = secure_data_dir(&data_dir) {
            tracing::warn!(
                "could not set the permissions of {}: {e:#}. The tray app may not be \
                 able to attach to the service's host, and its logs may not be \
                 readable",
                data_dir.display()
            );
        }
        tracing::info!("service started");
        let sas_event = match super::sas::new_event() {
            Ok(event) => {
                super::sas::spawn_sender(event);
                event
            }
            Err(e) => {
                tracing::error!("Ctrl+Alt+Del won't work: {e:#}");
                0
            }
        };
        Ok(Self {
            exe: std::env::current_exe()?,
            args: SERVE_ARGS.get().cloned().unwrap_or_default(),
            data_dir,
            sas_event,
            host: None,
            split_broken: false,
            backoff: Duration::ZERO,
            next_start: Instant::now(),
        })
    }

    /// Returns when the service is asked to stop. `signal` is set with every message in `wake`.
    fn run(&mut self, wake: &mpsc::Receiver<Wake>, signal: Option<launch::Signal>) {
        let mut changed = Instant::now();
        loop {
            self.reap();
            let console = launch::console_session();
            let host = self.host.as_ref().map(|h| h.child.session);
            if let Some((from, to)) = host_move(host, console) {
                tracing::info!(
                    from,
                    to,
                    "the screen moved to another session, moving the host"
                );
                self.stop_host();
            }
            let running = self.host.is_some();
            if let Some(session) = start_in(running, console, Instant::now(), self.next_start) {
                self.start_host(session);
            }
            let mut next = match (&self.host, signal) {
                (Some(host), Some(signal)) => {
                    let in_console = console == Some(host.child.session);
                    let wait = super::supervise_wait(in_console, changed.elapsed());
                    host.child.wait_or(signal, wait);
                    wake.recv_timeout(Duration::ZERO)
                }
                // Nothing to wait on but the next start.
                _ => wake.recv_timeout(super::SUPERVISE_POLL),
            };
            // All of them: one signal may stand for several messages.
            loop {
                match next {
                    Ok(Wake::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Ok(Wake::SessionChange) => changed = Instant::now(),
                    Err(RecvTimeoutError::Timeout) => break,
                }
                next = wake.recv_timeout(Duration::ZERO);
            }
        }
    }

    /// Starts the network host.
    fn start_network(&self) -> NetworkStart {
        if self.split_broken {
            tracing::warn!(
                "the network host can't start here; the session host runs the whole host, \
                 with its own paired browsers (pair again)"
            );
            return NetworkStart::CantSplit;
        }
        let (dir, low) = match prepare_network_dir() {
            Ok(prepared) => prepared,
            Err(e) => return NetworkStart::Failed(e),
        };
        let token = match launch::network_token(low) {
            Ok(token) => token,
            Err(e) => {
                tracing::error!(
                    "no LocalService logon for the network host, so the session host runs the \
                     whole host as SYSTEM, with its own paired browsers (pair again): {e:#}"
                );
                return NetworkStart::CantSplit;
            }
        };
        let started = (|| {
            let args = super::relocate_files(&self.args, &self.data_dir, &dir);
            let (ours, theirs) = launch::link_pipe()?;
            let (alive, alive_theirs) = launch::alive_pipe()?;
            let args = super::network_host_args(theirs.value(), alive_theirs.value(), &args, &dir);
            let log = self.data_dir.join("network.log");
            let inherit = [theirs.value(), alive_theirs.value()];
            let child = launch::spawn_network(&token, &self.exe, &args, &log, &inherit)?;
            anyhow::Ok((Network { child, alive }, ours))
        })();
        match started {
            Ok((network, ours)) => {
                tracing::info!(pid = network.child.pid, "started the network host");
                NetworkStart::Started(network, ours)
            }
            Err(e) => NetworkStart::Failed(e),
        }
    }

    fn start_host(&mut self, session: u32) {
        let mut network = match self.start_network() {
            NetworkStart::Started(child, link) => Some((child, link)),
            NetworkStart::CantSplit => None,
            NetworkStart::Failed(e) => {
                tracing::error!("could not start the network host: {e:#}");
                return self.retry_later(Duration::ZERO);
            }
        };
        let started = super::random_pipe_name().and_then(|pipe| {
            let link = network.as_ref().map_or(0, |(_, link)| link.value());
            let args =
                super::session_host_args(&pipe, self.sas_event, link, &self.args, &self.data_dir);
            let inherit: Vec<usize> = [self.sas_event, link]
                .into_iter()
                .filter(|&h| h != 0)
                .collect();
            let log = self.data_dir.join("host.log");
            let child = launch::spawn(session, &self.exe, &args, &log, &inherit)?;
            let file = self.pipe_file();
            std::fs::write(&file, super::pipe_file_contents(&pipe, child.pid))
                .with_context(|| format!("write {}", file.display()))?;
            Ok((child, pipe))
        });
        let network = network.take().map(|(child, _link)| child);
        match started {
            Ok((child, pipe)) => {
                tracing::info!(session, pid = child.pid, "started the host");
                self.host = Some(Host {
                    child,
                    network,
                    pipe,
                    started: Instant::now(),
                });
            }
            Err(e) => {
                tracing::error!(session, "could not start the host: {e:#}");
                if let Some(network) = network {
                    network.child.kill();
                }
                self.retry_later(Duration::ZERO);
            }
        }
    }

    fn pipe_file(&self) -> PathBuf {
        self.data_dir.join(super::PIPE_FILE)
    }

    /// No console may look for a host that is gone.
    fn forget_pipe(&self) {
        let _ = std::fs::remove_file(self.pipe_file());
    }

    /// Notices a host that exited and schedules the next start: right away after a long run,
    /// backing off while it keeps failing.
    fn reap(&mut self) {
        let Some(host) = &self.host else {
            return;
        };
        let Some(code) = host.child.exit_code() else {
            return;
        };
        let ran = host.started.elapsed();
        tracing::warn!(
            code,
            ran_secs = ran.as_secs(),
            "the host exited (its log is host.log)"
        );
        if let Some(network) = &host.network {
            self.split_broken |= stop_network(network);
        }
        self.host = None;
        self.forget_pipe();
        self.retry_later(ran);
    }

    fn retry_later(&mut self, ran: Duration) {
        self.backoff = super::next_backoff(self.backoff, ran);
        self.next_start = Instant::now() + self.backoff;
    }

    /// Asks the host to quit.
    fn stop_host(&mut self) {
        let Some(host) = self.host.take() else {
            return;
        };
        self.forget_pipe();
        if let Err(e) = control::request_quit(&host.pipe, host.child.pid) {
            tracing::warn!("could not ask the host to quit: {e:#}");
        }
        if !host.child.wait(QUIT_TIMEOUT) {
            tracing::warn!("the host did not quit, killing it");
            host.child.kill();
        }
        if let Some(network) = &host.network {
            self.split_broken |= stop_network(network);
        }
        self.backoff = Duration::ZERO;
        self.next_start = Instant::now();
    }
}

/// STATUS_DLL_INIT_FAILED: a process that died before any of its own code ran.
const STARTUP_FAILED: u32 = 0xC000_0142;

/// Whether a network host that exited with `code` could not start at all, so that starting it again
/// won't help. The code alone does not say so: a host that ran its own code (`alive`) can end with
/// it too.
fn never_started(code: u32, alive: bool) -> bool {
    code == STARTUP_FAILED && !alive
}

/// Waits for the network host to stop.
fn stop_network(
    Network {
        child: network,
        alive,
    }: &Network,
) -> bool {
    if let Some(code) = network.exit_code() {
        tracing::warn!(code, "the network host had exited (its log is network.log)");
        if never_started(code, launch::pipe_has_data(alive)) {
            tracing::error!(
                "the network host could not start (no window station for LocalService); \
                 the session host runs the whole host as SYSTEM, with its own paired browsers \
                 (pair again), until the service restarts"
            );
            return true;
        }
    } else if !network.wait(NETWORK_QUIT_TIMEOUT) {
        tracing::warn!("the network host did not stop, killing it");
        network.kill();
        network.wait(Duration::from_secs(2));
    }
    false
}

/// The supervisor's own log, `service.log` in the data folder.
pub fn service_log() -> Option<std::fs::File> {
    let dir = data_dir().ok()?;
    std::fs::create_dir_all(&dir).ok()?;
    launch::open_log(&dir.join("service.log")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::ServeOptions;
    use crate::service::{CERT_COPY, KEY_COPY, TOKEN_COPY};

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn os_error(code: i32) -> windows_service::Error {
        windows_service::Error::Winapi(std::io::Error::from_raw_os_error(code))
    }

    #[test]
    fn the_host_moves_only_to_a_session_that_has_the_screen() {
        assert_eq!(host_move(Some(1), Some(2)), Some((1, 2)));
        assert_eq!(host_move(Some(1), Some(1)), None);
        assert_eq!(host_move(Some(1), None), None);
        assert_eq!(host_move(None, Some(1)), None);
    }

    #[test]
    fn a_host_starts_where_the_screen_is_once_the_wait_is_over() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(start_in(false, Some(3), now, now), Some(3));
        assert_eq!(start_in(false, Some(3), later, now), Some(3));
        assert_eq!(start_in(false, Some(3), now, later), None);
        assert_eq!(start_in(true, Some(3), now, now), None);
        assert_eq!(start_in(false, None, now, now), None);
    }

    #[test]
    fn only_a_network_host_that_ran_nothing_never_started() {
        assert!(never_started(STARTUP_FAILED, false));
        assert!(!never_started(STARTUP_FAILED, true));
        assert!(!never_started(1, false));
    }

    #[test]
    fn service_errors_are_told_apart() {
        assert!(not_installed(&os_error(1060)));
        assert!(!not_installed(&os_error(5)));
        let unrelated = windows_service::Error::LaunchArgumentsNotSupported;
        assert!(!not_installed(&unrelated));
        let denied = admin_hint(os_error(5)).to_string();
        assert!(denied.contains("Run as administrator"), "{denied}");
        let other = admin_hint(os_error(1060)).to_string();
        assert!(!other.contains("administrator"), "{other}");
    }

    #[test]
    fn the_network_hosts_files_move_once() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::create_dir(&old).unwrap();
        std::fs::create_dir(&new).unwrap();
        std::fs::write(old.join("devices.json"), "old devices").unwrap();
        std::fs::write(old.join("tls-cert.pem"), "old cert").unwrap();
        std::fs::write(new.join("tls-cert.pem"), "new cert").unwrap();
        std::fs::write(old.join("host.log"), "log").unwrap();

        move_network_files(&old, &new).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(new.join("devices.json")), "old devices");
        assert_eq!(read(new.join("tls-cert.pem")), "new cert");
        assert!(!old.join("devices.json").exists());
        assert!(!old.join("tls-cert.pem").exists());
        // Not the network host's.
        assert!(old.join("host.log").exists());
        assert!(!new.join("host.log").exists());

        move_network_files(&old, &new).unwrap();
        assert_eq!(read(new.join("devices.json")), "old devices");
    }

    #[test]
    fn a_new_file_never_goes_over_one_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        write_new(&path, b"one").unwrap();
        let e = write_new(&path, b"two").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
    }

    #[test]
    fn the_same_file_by_another_path_is_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        let name = dir.path().file_name().unwrap();
        let round_about = dir.path().join("..").join(name).join("a");
        assert!(same_file(&a, &round_about));
        assert!(!same_file(&a, &b));
        assert!(!same_file(&a, &dir.path().join("missing")));
    }

    #[test]
    fn the_service_copies_the_files_its_options_name() {
        let given = args(&["--port", "9000", "--cert", "c.pem", "--key", "k.pem"]);
        let opts = ServeOptions::parse(&given).unwrap();
        let (out, copies) = files_to_copy(&given, &opts);
        assert_eq!(out, given);
        assert_eq!(
            copies,
            [
                ("--cert", Path::new("c.pem"), CERT_COPY),
                ("--key", Path::new("k.pem"), KEY_COPY),
            ]
        );

        let without_files: [&[&str]; 2] = [&[], &["--tunnel", "quick"]];
        for given in without_files {
            let given = args(given);
            let opts = ServeOptions::parse(&given).unwrap();
            assert_eq!(files_to_copy(&given, &opts), (given.clone(), Vec::new()));
        }
    }

    #[test]
    fn a_tunnel_token_in_its_default_place_gets_a_flag() {
        let token = |given: &[&str]| {
            let given = args(given);
            let opts = ServeOptions::parse(&given).unwrap();
            let (out, copies) = files_to_copy(&given, &opts);
            assert_eq!(copies.len(), 1);
            let (flag, _, name) = copies[0];
            assert_eq!((flag, name), ("--tunnel-token-file", TOKEN_COPY));
            crate::service::replace_value(&out, flag, "copy")
        };
        let with_flag = args(&["--tunnel", "named", "--tunnel-token-file", "copy"]);
        assert_eq!(token(&["--tunnel", "named"]), with_flag);
        assert_eq!(
            token(&["--tunnel", "named", "--tunnel-token-file", "t.txt"]),
            with_flag
        );
    }

    #[test]
    fn copies_replace_older_ones_and_the_flags_name_them() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("mine.pem");
        let dest = dir.path().join(CERT_COPY);
        std::fs::write(&src, "new").unwrap();
        std::fs::write(&dest, "old").unwrap();
        let given = args(&["--cert", "mine.pem", "--port", "1"]);
        let want = args(&["--cert", &dest.display().to_string(), "--port", "1"]);

        let copies: [FileCopy; 1] = [("--cert", &src, CERT_COPY)];
        let out = copy_files(given.clone(), &copies, dir.path()).unwrap();
        assert_eq!(out, want);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");

        // Installing again with the copy itself keeps it.
        let copies: [FileCopy; 1] = [("--cert", &dest, CERT_COPY)];
        assert_eq!(copy_files(out, &copies, dir.path()).unwrap(), want);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");

        let missing = dir.path().join("missing.pem");
        let copies: [FileCopy; 1] = [("--cert", &missing, CERT_COPY)];
        let e = copy_files(given, &copies, dir.path()).unwrap_err();
        assert!(format!("{e:#}").contains("missing.pem"), "{e:#}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    }
}
