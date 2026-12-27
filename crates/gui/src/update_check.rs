//! Updates from the GitHub release manifest.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ws_proto::lock::IgnorePoison;

/// Where the newest non-pre-release's manifest is.
pub const MANIFEST_URL: &str =
    "https://github.com/Gogan999/web-stream/releases/latest/download/manifest.json";
const DOWNLOAD_BASE: &str = "https://github.com/Gogan999/web-stream/releases/download";
const PRODUCT: &str = "web-stream-host";
/// Largest manifest accepted.
const MAX_MANIFEST: u64 = 1 << 20;
/// Largest installer size a manifest may claim.
const MAX_INSTALLER: u64 = 1 << 30;
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the installer download may bring nothing. It has no limit as a whole.
const DOWNLOAD_IDLE: Duration = Duration::from_secs(60);

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub product: String,
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// A newer release, with the installer to fetch.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl Release {
    pub fn url(&self) -> String {
        format!("{DOWNLOAD_BASE}/v{}/{}", self.version, self.name)
    }
}

/// The release in `json` if it is newer than `current`; `None` if not.
pub fn parse_manifest(json: &str, current: &str) -> anyhow::Result<Option<Release>> {
    let m: Manifest = serde_json::from_str(json).context("the update manifest is not valid")?;
    if m.product != PRODUCT {
        bail!(
            "the update manifest is for \"{}\", not {PRODUCT}",
            m.product
        );
    }
    let latest = semver::Version::parse(&m.version)
        .with_context(|| format!("the manifest's version \"{}\" is not a version", m.version))?;
    if !latest.pre.is_empty() {
        return Ok(None);
    }
    let current = semver::Version::parse(current).context("this app's version")?;
    if latest <= current {
        return Ok(None);
    }
    let name = format!("web-stream-setup-{}.exe", m.version);
    let file = m
        .files
        .iter()
        .find(|f| f.name == name)
        .with_context(|| format!("the release {} has no {name}", m.version))?;
    if file.size == 0 || file.size > MAX_INSTALLER {
        bail!("the manifest gives an unreasonable size for {name}");
    }
    if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the manifest gives no valid SHA-256 for {name}");
    }
    Ok(Some(Release {
        version: m.version,
        notes: m.notes.trim().to_string(),
        name,
        size: file.size,
        sha256: file.sha256.to_ascii_lowercase(),
    }))
}

/// The HTTP client.
fn agent(https_only: bool) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(https_only)
        .user_agent(format!("web-stream-host/{VERSION}"))
        .timeout_connect(Some(TIMEOUT))
        .timeout_recv_response(Some(TIMEOUT))
        .timeout_send_request(Some(TIMEOUT))
        .build()
        .into()
}

/// Asks GitHub for the latest release; `Some` if it is newer than this app.
pub fn check_latest() -> anyhow::Result<Option<Release>> {
    check_url(&agent(true), MANIFEST_URL, VERSION, TIMEOUT)
}

fn check_url(
    agent: &ureq::Agent,
    url: &str,
    current: &str,
    body_timeout: Duration,
) -> anyhow::Result<Option<Release>> {
    // A check that never ends blocks every later one. Set here, not on the agent: the installer is
    // large and may take any time on a slow line.
    let mut resp = agent
        .get(url)
        .config()
        .timeout_recv_body(Some(body_timeout))
        .build()
        .call()
        .map_err(|e| anyhow::anyhow!("could not reach GitHub: {e}"))?;
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_MANIFEST)
        .read_to_string()
        .map_err(|e| anyhow::anyhow!("could not read the update manifest: {e}"))?;
    parse_manifest(&body, current)
}

/// Downloads `release`'s installer into `dir`, checking its size and SHA-256 against the manifest.
pub fn download(
    release: &Release,
    dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> anyhow::Result<PathBuf> {
    download_from(
        &agent(true),
        &release.url(),
        release,
        dir,
        DOWNLOAD_IDLE,
        cancel,
        progress,
    )
}

fn download_from(
    agent: &ureq::Agent,
    url: &str,
    release: &Release,
    dir: &Path,
    idle: Duration,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    clean_dir(dir);
    let target = dir.join(&release.name);
    // Its own name: a cancelled download that is still stalled must not touch a later one's file.
    static ATTEMPT: AtomicU64 = AtomicU64::new(0);
    let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
    let part = dir.join(format!("{}.{attempt}.part", release.name));
    let result = fetch_to(agent, url, release, &part, idle, cancel, progress)
        .and_then(|()| std::fs::rename(&part, &target).context("could not save the download"));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(target)
}

fn fetch_to(
    agent: &ureq::Agent,
    url: &str,
    release: &Release,
    part: &Path,
    idle: Duration,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> anyhow::Result<()> {
    let resp = agent
        .get(url)
        .config()
        .timeout_per_read(Some(idle))
        .build()
        .call()
        .map_err(|e| anyhow::anyhow!("could not download the update: {e}"))?;
    let mut body = resp.into_body();
    let mut reader = body.as_reader();
    let mut file = std::fs::File::create(part)
        .with_context(|| format!("could not write {}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut last = Instant::now();
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            let inner = e.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>());
            if matches!(inner, Some(ureq::Error::Timeout(_))) {
                anyhow::anyhow!(
                    "the download stalled: nothing arrived for {} s; press Check for updates to \
                     try again",
                    idle.as_secs()
                )
            } else {
                anyhow::anyhow!("the download was interrupted: {e}")
            }
        })?;
        if cancel.load(Ordering::Relaxed) {
            bail!("the download was cancelled");
        }
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > release.size {
            bail!(
                "the download is larger than the release says ({} bytes)",
                release.size
            );
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .context("could not write the download")?;
        if last.elapsed() >= Duration::from_millis(150) {
            progress(total);
            last = Instant::now();
        }
    }
    file.sync_all().ok();
    drop(file);
    progress(total);
    if total != release.size {
        bail!(
            "the download is incomplete: {total} of {} bytes; try again",
            release.size
        );
    }
    let sum = hex(&hasher.finalize());
    if sum != release.sha256 {
        bail!("the download does not match the release's SHA-256 and was deleted; try again");
    }
    Ok(())
}

/// Opens the downloaded installer and checks its size and SHA-256 again, right before it is run.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn open_verified(release: &Release, path: &Path) -> anyhow::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("could not open the downloaded installer {}", path.display()))?;
    let size = file
        .metadata()
        .context("could not read the installer's size")?
        .len();
    if size != release.size {
        bail!(
            "the downloaded installer changed ({size} bytes, expected {}): not running it",
            release.size
        );
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .context("could not read the downloaded installer")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if hex(&hasher.finalize()) != release.sha256 {
        bail!("the downloaded installer no longer matches the release's SHA-256: not running it");
    }
    Ok(file)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Removes earlier installers and partial downloads.
fn clean_dir(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("web-stream-setup-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

pub fn updates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("updates")
}

/// The updater's own small settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Check once when the app opens for a newer version.
    pub notify_on_start: bool,
}

const PREFS_FILE: &str = "update-prefs.json";
const LAST_VERSION_FILE: &str = "last-version.txt";

impl Prefs {
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(PREFS_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let path = dir.join(PREFS_FILE);
        std::fs::write(&path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("could not write {}", path.display()))
    }
}

/// `Some(version)` once, the first time this version runs after a different one did (an update);
/// records the running version either way.
pub fn take_updated_notice(data_dir: &Path, current: &str) -> Option<String> {
    let path = data_dir.join(LAST_VERSION_FILE);
    let previous = std::fs::read_to_string(&path).ok();
    let _ = std::fs::write(&path, current);
    clean_dir(&updates_dir(data_dir));
    previous
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && p != current)
        .map(|_| current.to_string())
}

/// (The downloaded path is only used to run setup, on Windows.)
#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release, u64),
    Ready(Release, PathBuf),
    Failed(String),
}

/// Where releases come from: GitHub, or a stand-in in tests.
pub trait Source: Send + Sync {
    fn latest(&self) -> anyhow::Result<Option<Release>>;
    fn download(
        &self,
        release: &Release,
        dir: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> anyhow::Result<PathBuf>;
}

struct GitHub;

impl Source for GitHub {
    fn latest(&self) -> anyhow::Result<Option<Release>> {
        check_latest()
    }

    fn download(
        &self,
        release: &Release,
        dir: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> anyhow::Result<PathBuf> {
        download(release, dir, cancel, progress)
    }
}

const ASKING: &str = "Asking GitHub...";

struct Inner {
    state: State,
    /// The latest download's own flag. Once set, whatever that download still reports is ignored.
    cancel: Arc<AtomicBool>,
    /// Whether the check that is running should fetch what it finds.
    fetch: bool,
    /// How looking again went while a release is [`State::Ready`], which stays as it is.
    note: Option<String>,
}

/// The check and the download run on their own threads; the window reads [`Updater::state`].
/// Nothing here installs anything.
#[derive(Clone)]
pub struct Updater {
    inner: Arc<Mutex<Inner>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    dir: PathBuf,
    source: Arc<dyn Source>,
}

impl Updater {
    pub fn new(data_dir: &Path, repaint: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_source(data_dir, repaint, Arc::new(GitHub))
    }

    pub fn with_source(
        data_dir: &Path,
        repaint: impl Fn() + Send + Sync + 'static,
        source: Arc<dyn Source>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                state: State::Idle,
                cancel: Arc::default(),
                fetch: false,
                note: None,
            })),
            repaint: Arc::new(repaint),
            dir: updates_dir(data_dir),
            source,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().ignore_poison()
    }

    pub fn state(&self) -> State {
        self.lock().state.clone()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set(&self, s: State) {
        self.lock().state = s;
        (self.repaint)();
    }

    pub fn note(&self) -> Option<String> {
        self.lock().note.clone()
    }

    /// Looks for a newer release; `download`: and fetches it. While one is ready it stays ready
    /// unless there is a different one to fetch.
    pub fn check(&self, download: bool) {
        let ready = {
            let mut inner = self.lock();
            match &inner.state {
                State::Checking => {
                    // The check already running takes over the request.
                    inner.fetch |= download;
                    return;
                }
                State::Downloading(..) => return,
                State::Ready(r, _) => {
                    if !download || inner.note.as_deref() == Some(ASKING) {
                        return;
                    }
                    let r = r.clone();
                    inner.note = Some(ASKING.into());
                    Some(r)
                }
                _ => {
                    inner.state = State::Checking;
                    inner.note = None;
                    inner.fetch = download;
                    None
                }
            }
        };
        (self.repaint)();
        let me = self.clone();
        std::thread::spawn(move || {
            let found = me.source.latest();
            match ready {
                Some(ready) => me.looked_again(&ready, found),
                None => me.looked(found),
            }
        });
    }

    fn looked(&self, found: anyhow::Result<Option<Release>>) {
        let fetch = {
            let mut inner = self.lock();
            inner.state = match found {
                Ok(Some(r)) => State::Available(r),
                Ok(None) => State::UpToDate,
                Err(e) => State::Failed(format!("{e:#}")),
            };
            inner.fetch
        };
        (self.repaint)();
        if fetch {
            self.download();
        }
    }

    fn looked_again(&self, ready: &Release, found: anyhow::Result<Option<Release>>) {
        let newer = {
            let mut inner = self.lock();
            // An install that failed meanwhile has replaced the state with its error.
            if !matches!(&inner.state, State::Ready(r, _) if r == ready) {
                inner.note = None;
                return;
            }
            match found {
                Ok(Some(r)) if r != *ready => {
                    inner.note = None;
                    inner.state = State::Available(r);
                    true
                }
                Ok(_) => {
                    inner.note = Some("There is nothing newer than the downloaded version.".into());
                    false
                }
                Err(e) => {
                    inner.note = Some(format!("could not look for a newer version: {e:#}"));
                    false
                }
            }
        };
        (self.repaint)();
        if newer {
            self.download();
        }
    }

    /// Downloads and verifies the available release.
    pub fn download(&self) {
        let (release, cancel) = {
            let mut inner = self.lock();
            let State::Available(r) = &inner.state else {
                return;
            };
            let r = r.clone();
            inner.state = State::Downloading(r.clone(), 0);
            inner.cancel = Arc::default();
            (r, inner.cancel.clone())
        };
        (self.repaint)();
        let me = self.clone();
        std::thread::spawn(move || {
            let mut progress = |n| me.report(&cancel, State::Downloading(release.clone(), n));
            let result = me
                .source
                .download(&release, &me.dir, &cancel, &mut progress);
            let next = match result {
                Ok(path) => State::Ready(release, path),
                Err(e) => State::Failed(format!("{e:#}")),
            };
            me.report(&cancel, next);
        });
    }

    /// A download's news, unless it was cancelled.
    fn report(&self, cancel: &AtomicBool, state: State) {
        {
            let mut inner = self.lock();
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            inner.state = state;
        }
        (self.repaint)();
    }

    /// Offers the release again at once, without waiting for the running download to notice. Does
    /// nothing to a finished one.
    pub fn cancel(&self) {
        {
            let mut inner = self.lock();
            let State::Downloading(r, _) = &inner.state else {
                return;
            };
            let r = r.clone();
            inner.cancel.store(true, Ordering::Relaxed);
            inner.state = State::Available(r);
        }
        (self.repaint)();
    }
}

/// A release source that does what the test says, without a network.
#[cfg(test)]
pub mod fake {
    use std::sync::mpsc;

    use super::*;

    /// Ends one download: `Ok`, or the error it fails with.
    pub type Finish = mpsc::Sender<Result<(), &'static str>>;

    pub struct Fake {
        /// Each download hands the test its way to end it.
        downloads: mpsc::Sender<Finish>,
        /// Held by a test to keep a check waiting.
        pub latest: Mutex<Option<Release>>,
    }

    pub fn release() -> Release {
        Release {
            version: "9.0.0".into(),
            notes: String::new(),
            name: "web-stream-setup-9.0.0.exe".into(),
            size: 2_000_000,
            sha256: "0".repeat(64),
        }
    }

    pub fn source(release: Option<Release>) -> (Arc<Fake>, mpsc::Receiver<Finish>) {
        let (downloads, started) = mpsc::channel();
        let latest = Mutex::new(release);
        (Arc::new(Fake { downloads, latest }), started)
    }

    impl Source for Fake {
        fn latest(&self) -> anyhow::Result<Option<Release>> {
            Ok(self.latest.lock().expect("fake release").clone())
        }

        fn download(
            &self,
            release: &Release,
            dir: &Path,
            _: &AtomicBool,
            progress: &mut dyn FnMut(u64),
        ) -> anyhow::Result<PathBuf> {
            let (finish, outcome) = mpsc::channel();
            self.downloads.send(finish)?;
            outcome.recv()?.map_err(|e| anyhow::anyhow!(e))?;
            progress(release.size);
            // Never written: nothing a test does can run it.
            Ok(dir.join(&release.name))
        }
    }

    /// Waits for the updater's threads to reach a state.
    pub fn wait(updater: &Updater, reached: impl Fn(&State) -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !reached(&updater.state()) {
            assert!(Instant::now() < end, "stuck at {:?}", updater.state());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// The manifest the release workflow published for v0.2.0.
    fn manifest(version: &str, size: u64, sha: &str) -> String {
        format!(
            r#"{{
  "product": "web-stream-host",
  "version": "{version}",
  "released": "2026-07-01T12:00:00Z",
  "files": [
    {{"name": "web-stream-host-{version}-windows-x64.zip", "size": 111, "sha256": "{sha}"}},
    {{"name": "web-stream-setup-{version}.exe", "size": {size}, "sha256": "{sha}"}}
  ],
  "notes": "Clipboard sync\n\nand fixes\n"
}}"#
        )
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn offers_a_newer_release_with_its_installer() {
        let r = parse_manifest(&manifest("0.3.0", 5000, SHA), "0.2.0")
            .unwrap()
            .unwrap();
        assert_eq!(r.version, "0.3.0");
        assert_eq!(r.name, "web-stream-setup-0.3.0.exe");
        assert_eq!(r.size, 5000);
        assert_eq!(r.notes, "Clipboard sync\n\nand fixes");
        assert_eq!(
            r.url(),
            "https://github.com/Gogan999/web-stream/releases/download/v0.3.0/web-stream-setup-0.3.0.exe"
        );
    }

    #[test]
    fn same_or_older_is_not_an_update() {
        let m = manifest("0.2.0", 5000, SHA);
        assert_eq!(parse_manifest(&m, "0.2.0").unwrap(), None);
        assert_eq!(parse_manifest(&m, "0.10.0").unwrap(), None);
    }

    #[test]
    fn versions_compare_as_numbers_and_prereleases() {
        assert!(
            parse_manifest(&manifest("0.10.0", 5, SHA), "0.9.0")
                .unwrap()
                .is_some()
        );
        // The final release replaces its own release candidate...
        assert!(
            parse_manifest(&manifest("1.0.0", 5, SHA), "1.0.0-rc.1")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            parse_manifest(&manifest("1.0.0-rc.2", 5, SHA), "0.2.0").unwrap(),
            None
        );
    }

    #[test]
    fn rejects_manifests_that_are_not_ours_or_unusable() {
        let wrong = manifest("0.3.0", 5, SHA).replace("web-stream-host\"", "other\"");
        assert!(parse_manifest(&wrong, "0.2.0").is_err());
        assert!(parse_manifest("not json", "0.2.0").is_err());
        assert!(parse_manifest(&manifest("0.3.0", 5, "abc"), "0.2.0").is_err());
        assert!(parse_manifest(&manifest("0.3.0", 0, SHA), "0.2.0").is_err());
        assert!(parse_manifest(&manifest("nonsense", 5, SHA), "0.2.0").is_err());
        let renamed = manifest("0.3.0", 5, SHA).replace("web-stream-setup-0.3.0.exe", "evil.exe");
        assert!(parse_manifest(&renamed, "0.2.0").is_err());
    }

    /// Serves `body` once on localhost over plain HTTP.
    fn serve_once(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        format!("http://127.0.0.1:{port}/setup.exe")
    }

    /// GitHub answers `releases/latest/download/...` with a redirect to the release's own file.
    #[test]
    fn a_check_follows_the_redirect_to_the_newest_manifest() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let body = manifest("0.3.0", 5000, SHA);
            let answers = [
                "HTTP/1.1 302 Found\r\nLocation: /v0.3.0/manifest.json\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            ];
            answers.map(|answer| {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 2048];
                let n = s.read(&mut req).unwrap();
                s.write_all(answer.as_bytes()).unwrap();
                let head = String::from_utf8_lossy(&req[..n]).into_owned();
                head.lines().next().unwrap_or_default().to_string()
            })
        });
        let found = check_url(
            &agent(false),
            &format!("{base}/latest/manifest.json"),
            "0.2.0",
            TIMEOUT,
        )
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.3.0");
        assert_eq!(found.name, "web-stream-setup-0.3.0.exe");
        assert_eq!(
            server.join().unwrap(),
            [
                "GET /latest/manifest.json HTTP/1.1",
                "GET /v0.3.0/manifest.json HTTP/1.1"
            ]
        );
    }

    #[test]
    fn a_manifest_that_stalls_after_its_headers_fails_the_check() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/manifest.json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n");
                // Sends no body, and holds the connection until the client drops it.
                while s.read(&mut req).is_ok_and(|n| n > 0) {}
            }
        });
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let timeout = Duration::from_millis(300);
            let _ = done.send(check_url(&agent(false), &url, "0.0.1", timeout));
        });
        let err = result
            .recv_timeout(Duration::from_secs(10))
            .expect("the check never ended")
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("could not read the update manifest"),
            "{err:#}"
        );
    }

    fn release_for(body: &[u8]) -> Release {
        Release {
            version: "0.3.0".into(),
            notes: String::new(),
            name: "web-stream-setup-0.3.0.exe".into(),
            size: body.len() as u64,
            sha256: hex(&Sha256::digest(body)),
        }
    }

    #[test]
    fn download_keeps_a_file_that_matches() {
        let body = vec![7u8; 300_000];
        let url = serve_once(body.clone());
        let dir = tempfile::tempdir().unwrap();
        let mut last = 0;
        let path = download_from(
            &agent(false),
            &url,
            &release_for(&body),
            dir.path(),
            DOWNLOAD_IDLE,
            &AtomicBool::new(false),
            &mut |n| last = n,
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert_eq!(last, body.len() as u64);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Serves `body` on localhost in ten pieces, `gap` apart, stopping after `pieces` of them
    /// without closing the connection.
    fn serve_slowly(body: Vec<u8>, pieces: usize, gap: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/setup.exe", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes());
                for piece in body.chunks(body.len().div_ceil(10)).take(pieces) {
                    std::thread::sleep(gap);
                    let _ = s.write_all(piece);
                }
                while s.read(&mut req).is_ok_and(|n| n > 0) {}
            }
        });
        url
    }

    #[test]
    fn a_download_that_stalls_fails_and_leaves_nothing() {
        let body = vec![7u8; 100_000];
        let url = serve_slowly(body.clone(), 4, Duration::ZERO);
        let dir = tempfile::tempdir().unwrap();
        let release = release_for(&body);
        let path = dir.path().to_path_buf();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(download_from(
                &agent(false),
                &url,
                &release,
                &path,
                Duration::from_secs(1),
                &AtomicBool::new(false),
                &mut |_| {},
            ));
        });
        let err = result
            .recv_timeout(Duration::from_secs(10))
            .expect("the download never ended")
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("stalled") && format!("{err:#}").contains("try again"),
            "{err:#}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_slow_download_that_keeps_arriving_finishes() {
        let body = vec![7u8; 100_000];
        // Twice the idle limit from end to end, never a quarter of it without data.
        let url = serve_slowly(body.clone(), 10, Duration::from_millis(200));
        let dir = tempfile::tempdir().unwrap();
        let path = download_from(
            &agent(false),
            &url,
            &release_for(&body),
            dir.path(),
            Duration::from_secs(1),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), body);
    }

    #[test]
    fn download_deletes_a_file_with_the_wrong_hash() {
        let body = vec![7u8; 1000];
        let url = serve_once(vec![8u8; 1000]);
        let dir = tempfile::tempdir().unwrap();
        let err = download_from(
            &agent(false),
            &url,
            &release_for(&body),
            dir.path(),
            DOWNLOAD_IDLE,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn download_rejects_a_wrong_size() {
        let body = vec![7u8; 1000];
        let short = serve_once(vec![7u8; 500]);
        let dir = tempfile::tempdir().unwrap();
        assert!(
            download_from(
                &agent(false),
                &short,
                &release_for(&body),
                dir.path(),
                DOWNLOAD_IDLE,
                &AtomicBool::new(false),
                &mut |_| {}
            )
            .is_err()
        );
        let long = serve_once(vec![7u8; 2000]);
        assert!(
            download_from(
                &agent(false),
                &long,
                &release_for(&body),
                dir.path(),
                DOWNLOAD_IDLE,
                &AtomicBool::new(false),
                &mut |_| {}
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn open_verified_accepts_the_download_and_rejects_changes() {
        let body = vec![5u8; 200_000];
        let release = release_for(&body);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(&release.name);
        std::fs::write(&path, &body).unwrap();
        let held = open_verified(&release, &path).unwrap();
        #[cfg(windows)]
        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_err(),
            "the verified file must be write-locked while held"
        );
        drop(held);
        // Same size, one byte changed.
        let mut bad = body.clone();
        bad[100] ^= 1;
        std::fs::write(&path, &bad).unwrap();
        let err = open_verified(&release, &path).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
        // Different size.
        std::fs::write(&path, &body[..10]).unwrap();
        assert!(open_verified(&release, &path).is_err());
        // Gone.
        std::fs::remove_file(&path).unwrap();
        assert!(open_verified(&release, &path).is_err());
    }

    #[test]
    fn the_production_agent_refuses_plain_http() {
        let url = serve_once(vec![1u8; 10]);
        let err = agent(true).get(&url).call();
        assert!(err.is_err());
    }

    #[test]
    fn notice_shows_once_after_a_version_change() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take_updated_notice(dir.path(), "0.2.0"), None);
        assert_eq!(take_updated_notice(dir.path(), "0.2.0"), None);
        assert_eq!(
            take_updated_notice(dir.path(), "0.3.0"),
            Some("0.3.0".into())
        );
        assert_eq!(take_updated_notice(dir.path(), "0.3.0"), None);
    }

    #[test]
    fn prefs_default_off_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!Prefs::load(dir.path()).notify_on_start);
        Prefs {
            notify_on_start: true,
        }
        .save(dir.path())
        .unwrap();
        assert!(Prefs::load(dir.path()).notify_on_start);
    }

    /// Against the live release, for what a local server can't show: that GitHub serves a manifest
    /// this app reads, over HTTPS. `cargo test -p ws-host-gui live_manifest -- --ignored`.
    #[test]
    #[ignore = "needs the internet"]
    fn live_manifest_parses() {
        let r = check_url(&agent(true), MANIFEST_URL, "0.0.1", TIMEOUT)
            .unwrap()
            .unwrap();
        println!("{r:?}");
        assert!(r.name.starts_with("web-stream-setup-"));
    }

    #[test]
    fn a_cancelled_download_leaves_nothing_behind() {
        let body = vec![7u8; 300_000];
        let url = serve_once(body.clone());
        let dir = tempfile::tempdir().unwrap();
        let err = download_from(
            &agent(false),
            &url,
            &release_for(&body),
            dir.path(),
            DOWNLOAD_IDLE,
            &AtomicBool::new(true),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    type Started = std::sync::mpsc::Receiver<fake::Finish>;

    fn updater(release: Option<Release>) -> (Updater, Started, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (source, started) = fake::source(release);
        (
            Updater::with_source(dir.path(), || {}, source),
            started,
            dir,
        )
    }

    fn next(started: &Started) -> fake::Finish {
        started.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn a_check_that_downloads_ends_ready() {
        let (u, started, _dir) = updater(Some(fake::release()));
        u.check(true);
        next(&started).send(Ok(())).unwrap();
        fake::wait(&u, |s| matches!(s, State::Ready(..)));
        // A cancel that comes too late changes nothing.
        u.cancel();
        assert!(matches!(u.state(), State::Ready(..)));
    }

    #[test]
    fn asking_to_download_during_a_check_that_only_looks_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let (source, started) = fake::source(Some(fake::release()));
        let u = Updater::with_source(dir.path(), || {}, source.clone());
        let held = source.latest.lock().unwrap();
        u.check(false);
        u.check(true);
        drop(held);
        next(&started).send(Ok(())).unwrap();
        fake::wait(&u, |s| matches!(s, State::Ready(..)));
        assert!(started.try_recv().is_err());
    }

    #[test]
    fn a_ready_release_stays_until_there_is_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let (source, started) = fake::source(Some(fake::release()));
        let u = Updater::with_source(dir.path(), || {}, source.clone());
        u.check(true);
        next(&started).send(Ok(())).unwrap();
        fake::wait(&u, |s| matches!(s, State::Ready(..)));
        let looked = |u: &Updater| {
            let end = Instant::now() + Duration::from_secs(5);
            while u.note().as_deref() == Some(ASKING) {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // The same release again, then none at all.
        for latest in [Some(fake::release()), None] {
            *source.latest.lock().unwrap() = latest;
            u.check(true);
            looked(&u);
            assert!(matches!(u.state(), State::Ready(..)));
            assert!(u.note().unwrap().starts_with("There is nothing newer"));
        }
        assert!(started.try_recv().is_err());

        let newer = Release {
            version: "9.1.0".into(),
            ..fake::release()
        };
        *source.latest.lock().unwrap() = Some(newer.clone());
        u.check(true);
        next(&started).send(Ok(())).unwrap();
        fake::wait(&u, |s| matches!(s, State::Ready(r, _) if *r == newer));
        assert_eq!(u.note(), None);
    }

    #[test]
    fn a_check_that_only_looks_downloads_nothing() {
        let (u, started, _dir) = updater(Some(fake::release()));
        u.check(false);
        fake::wait(&u, |s| matches!(s, State::Available(_)));
        assert!(started.recv_timeout(Duration::from_millis(100)).is_err());
        u.download();
        next(&started).send(Err("no space")).unwrap();
        fake::wait(&u, |s| matches!(s, State::Failed(e) if e == "no space"));

        let (u, started, _dir) = updater(None);
        u.check(true);
        fake::wait(&u, |s| matches!(s, State::UpToDate));
        assert!(started.try_recv().is_err());
    }

    #[test]
    fn cancel_leaves_a_stalled_download_at_once() {
        let (u, started, _dir) = updater(Some(fake::release()));
        u.check(true);
        let stalled = next(&started);
        u.cancel();
        assert!(matches!(u.state(), State::Available(_)));
        u.download();
        let second = next(&started);
        // The first one comes back to life; what it says no longer counts.
        stalled.send(Err("connection reset")).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(u.state(), State::Downloading(_, 0)));
        second.send(Ok(())).unwrap();
        fake::wait(&u, |s| matches!(s, State::Ready(..)));
    }
}
