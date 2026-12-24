//! The web client's files as the server sends them: gzip for browsers that accept it, and a strong
//! `ETag` on every file so a client that already has it gets `304 Not Modified`.
//!
//! The client is about 250 KB of HTML, CSS and JavaScript, sent on every page load with no
//! compression (GOAL-50 E8). Text compresses to well under half its size, so each file is
//! compressed once, at the best level, the first time it is asked for, and kept: no request ever
//! pays for compression, and a host nobody connects to never compresses anything. Brotli would
//! save a few percent more, but would need a new crate; gzip comes from `flate2`, already in the
//! dependency tree.
//!
//! Two sources:
//! - the files built into the binary ([`EmbeddedAssets`]): their bytes are `'static`, so the
//!   identity body is never copied and only the gzip copy costs memory;
//! - a `--web-root` directory ([`root_asset`], in front of `ServeDir`): a file is read and
//!   compressed when first asked for and again whenever its size or modification time changes, so
//!   editing the client during development still shows on reload. Anything that isn't a plain
//!   small file with a known type (directories, odd paths, `Range` requests, other methods) goes
//!   to `ServeDir` untouched.
//!
//!   A file answered here carries no `Last-Modified`, and `If-Modified-Since` is not honoured
//!   (`ServeDir` did both): the strong ETag and `If-None-Match` replace them. That is only the
//!   development path; the built-in files never had either, and `no-store` (below) keeps browsers
//!   from sending the condition anyway.
//!
//! Each encoding is its own representation, so the two have different strong ETags (the gzip one
//! ends in `-gz`) and the response carries `Vary: Accept-Encoding`. The server's other headers
//! (CSP, `Cache-Control: no-store` and the rest) are added by the router's layers around this, on
//! `304`s as well.
//!
//! Because of that `no-store`, browsers keep no copy to revalidate and never send
//! `If-None-Match`, and the service worker (`web/sw.js`) fetches plainly too. So today the `304`
//! path is reached only by a client that sends `If-None-Match` itself, and the whole saving on a
//! page load comes from gzip. The ETags cost one hash per file, once, and are ready for when the
//! client's cache policy changes (`no-cache` would make browsers revalidate), which is a separate
//! decision because it lets client files sit in the browser's disk cache.
//!
//! What that saves, from `cargo test -p ws-signaling --test web_assets cold_page_load_bytes --
//! --nocapture` (response bodies only, against `web/` as of G7):
//! - A first visit: the page's own 32 requests, `sw.js`, then the service worker's install, which
//!   fetches its 33-entry `SHELL` again because `no-store` left nothing in the HTTP cache. 66
//!   requests: 552,203 B identity, 187,091 B gzip (-66.1%).
//! - The set GOAL-50 E8's baseline counted, every file `crates/host/build.rs` embeds once each (31
//!   text files and the PNGs): 289,679 B at the baseline, 289,744 B identity today, 114,216 B gzip
//!   (-60.6%), against the 144,840 B target. The PNGs, about 32 KB, are sent as they are.
//!
//! Measurement switch (GOAL-50, G-D14): `WS_G50_GZIP=old`, read once per process, restores the
//! previous behaviour exactly: identity bodies, no ETag, `ServeDir` for `--web-root`. With
//! `WS_DIAG` on, every web-client response logs a `web_req` line (bytes on the wire, encoding,
//! status) in both modes, and each compression logs a `web_pack` line, so both arms of a paired
//! run can be summed per page load; `docs/dev/diagnostics.md` lists their fields. Tests whose result depends on the mode pass it in
//! (`router_with` inside the crate, the hidden `SignalingServer::router_with_gzip` from `tests/`),
//! so the switch left set in a shell can't change their results.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use axum::body::{Bytes, HttpBody as _};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use ws_diag::diag;
use ws_proto::lock::IgnorePoison;

/// The measurement switch's environment variable.
const SWITCH: &str = "WS_G50_GZIP";
/// Larger `--web-root` files are left to `ServeDir`, which streams them instead of holding them
/// (twice) in memory. The client's largest file is about 60 KB.
const MAX_PACKED: u64 = 4 * 1024 * 1024;

/// How the web client is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Gzip when accepted, ETags and `304`s.
    Gzip,
    /// Identity only, as before GOAL-50 (`WS_G50_GZIP=old`).
    Old,
}

impl Mode {
    /// The mode for this process, from [`SWITCH`], read once.
    pub(crate) fn from_env() -> Self {
        static MODE: OnceLock<Mode> = OnceLock::new();
        *MODE.get_or_init(|| {
            let mode = Self::parse(std::env::var(SWITCH).ok().as_deref());
            diag!("web_mode", "mode={}", mode.name());
            if mode == Mode::Old {
                tracing::info!("{SWITCH}=old: web client served without compression or ETags");
            }
            mode
        })
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some(v) if v.trim().eq_ignore_ascii_case("old") => Mode::Old,
            _ => Mode::Gzip,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Gzip => "gzip",
            Mode::Old => "old",
        }
    }
}

/// The `Content-Type` for a web client file, by its extension.
pub(crate) fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit('.').next()? {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        "png" => "image/png",
        _ => return None,
    })
}

/// PNGs are compressed already; gzip would only add a header.
fn compressible(content_type: &str) -> bool {
    content_type.starts_with("text/") || content_type == "application/manifest+json"
}

/// One file, ready to send in either encoding.
#[derive(Debug)]
pub(crate) struct Packed {
    content_type: &'static str,
    identity: Bytes,
    /// Only when it is smaller than `identity`.
    gzip: Option<Bytes>,
    /// Strong ETags, quoted.
    etag: HeaderValue,
    etag_gzip: HeaderValue,
}

/// Hashes and compresses `body`. Deterministic: the same bytes give the same ETags and gzip
/// output, which a strong ETag requires.
pub(crate) fn pack(content_type: &'static str, identity: Bytes) -> Packed {
    let digest = Sha256::digest(&identity);
    let tag: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let gzip = compressible(content_type)
        .then(|| gzip(&identity))
        .filter(|z| z.len() < identity.len())
        .map(Bytes::from);
    Packed {
        content_type,
        identity,
        gzip,
        etag: HeaderValue::from_str(&format!("\"{tag}\"")).expect("hex"),
        etag_gzip: HeaderValue::from_str(&format!("\"{tag}-gz\"")).expect("hex"),
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    // The default header has no file name and a zero mtime, so the output depends on the input
    // alone.
    let mut z = flate2::write::GzEncoder::new(
        Vec::with_capacity(data.len() / 3),
        flate2::Compression::best(),
    );
    z.write_all(data).expect("writing to a Vec");
    z.finish().expect("writing to a Vec")
}

/// [`pack`] off the async workers, logging what it cost.
async fn pack_blocking(
    src: &'static str,
    name: String,
    content_type: &'static str,
    body: Bytes,
) -> Option<Arc<Packed>> {
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let packed = pack(content_type, body);
        diag!(
            "web_pack",
            "path={name} src={src} identity={} gzip={} us={}",
            packed.identity.len(),
            packed.gzip.as_ref().map_or(0, Bytes::len),
            start.elapsed().as_micros()
        );
        Arc::new(packed)
    })
    .await
    .ok()
}

/// The response for `packed`: gzip if the request accepts it, `304` if it already has this
/// representation. `If-None-Match` is only honoured on GET and HEAD, as RFC 9110 has it.
pub(crate) fn respond(packed: &Packed, method: &Method, headers: &HeaderMap) -> Response {
    let gzip = packed.gzip.as_ref().filter(|_| accepts_gzip(headers));
    let etag = if gzip.is_some() {
        &packed.etag_gzip
    } else {
        &packed.etag
    };
    let mut out = HeaderMap::new();
    out.insert(header::ETAG, etag.clone());
    if packed.gzip.is_some() {
        out.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    let conditional = method == Method::GET || method == Method::HEAD;
    if conditional && none_match(headers, etag) {
        return (StatusCode::NOT_MODIFIED, out).into_response();
    }
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(packed.content_type),
    );
    let body = match gzip {
        Some(z) => {
            out.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            z.clone()
        }
        None => packed.identity.clone(),
    };
    (out, body).into_response()
}

/// Whether `Accept-Encoding` allows gzip: listed (or `x-gzip`) with a non-zero q, or covered by a
/// non-zero `*` when gzip isn't listed at all.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut star = None;
    for item in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
    {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or("").trim();
        // An unreadable q counts as 0: identity is always safe to send.
        let q = parts
            .find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim()
                    .eq_ignore_ascii_case("q")
                    .then(|| v.trim().parse::<f32>().unwrap_or(0.0))
            })
            .unwrap_or(1.0);
        if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            return q > 0.0;
        }
        if coding == "*" {
            star = Some(q > 0.0);
        }
    }
    star.unwrap_or(false)
}

/// Whether `If-None-Match` names `etag` (weak comparison, as RFC 9110 specifies for it) or is `*`.
fn none_match(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let etag = etag.as_bytes();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t).as_bytes() == etag)
}

/// The built-in web client.
pub(crate) struct EmbeddedAssets {
    files: Vec<EmbeddedFile>,
}

struct EmbeddedFile {
    name: &'static str,
    body: &'static [u8],
    packed: tokio::sync::OnceCell<Arc<Packed>>,
}

impl EmbeddedAssets {
    pub(crate) fn new(files: &'static [(&'static str, &'static [u8])]) -> Self {
        Self {
            files: files
                .iter()
                .map(|&(name, body)| EmbeddedFile {
                    name,
                    body,
                    packed: tokio::sync::OnceCell::new(),
                })
                .collect(),
        }
    }

    /// A file by its URL path, `/` being `index.html`; any method, as the old handler.
    pub(crate) async fn serve(&self, req: Request) -> Response {
        let path = req.uri().path().trim_start_matches('/');
        let path = if path.is_empty() { "index.html" } else { path };
        let Some(file) = self.files.iter().find(|f| f.name == path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let packed = file
            .packed
            .get_or_try_init(|| async {
                let content_type = content_type(file.name).unwrap_or("application/octet-stream");
                pack_blocking(
                    "embedded",
                    file.name.to_string(),
                    content_type,
                    Bytes::from_static(file.body),
                )
                .await
                .ok_or(())
            })
            .await;
        match packed {
            Ok(p) => respond(p, req.method(), req.headers()),
            Err(()) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

/// A `--web-root` directory's files, packed on first use.
pub(crate) struct RootAssets {
    root: PathBuf,
    cache: Mutex<HashMap<PathBuf, (Stamp, Arc<Packed>)>>,
}

/// What tells a changed file apart.
type Stamp = (u64, Option<SystemTime>);

impl RootAssets {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// `rel` packed, from the cache while its size and mtime are unchanged; `None` if it isn't a
    /// regular file small enough to keep, which leaves it to `ServeDir`.
    async fn load(&self, rel: &Path, content_type: &'static str) -> Option<Arc<Packed>> {
        let path = self.root.join(rel);
        let meta = tokio::fs::metadata(&path).await.ok()?;
        if !meta.is_file() || meta.len() > MAX_PACKED {
            return None;
        }
        // Stamped before reading: a write racing the read changes the mtime again, so the next
        // request reloads it.
        let stamp = (meta.len(), meta.modified().ok());
        let cached = self
            .lock()
            .get(rel)
            .filter(|(s, _)| *s == stamp)
            .map(|(_, p)| p.clone());
        if cached.is_some() {
            return cached;
        }
        let body = tokio::fs::read(&path).await.ok()?;
        let name = rel.to_string_lossy().replace('\\', "/");
        let packed = pack_blocking("root", name, content_type, body.into()).await?;
        self.lock()
            .insert(rel.to_path_buf(), (stamp, packed.clone()));
        Some(packed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (Stamp, Arc<Packed>)>> {
        // The map holds finished entries only, so one left by a panic is still sound.
        self.cache.lock().ignore_poison()
    }
}

/// Middleware in front of `ServeDir` for `--web-root`: answers from [`RootAssets`] when it can,
/// otherwise passes the request on unchanged.
pub(crate) async fn root_asset(
    State(root): State<Arc<RootAssets>>,
    req: Request,
    next: Next,
) -> Response {
    let simple = (req.method() == Method::GET || req.method() == Method::HEAD)
        && !req.headers().contains_key(header::RANGE);
    let target = simple
        .then(|| root_relative(req.uri().path()))
        .flatten()
        .and_then(|rel| Some((content_type(rel.to_str()?)?, rel)));
    if let Some((content_type, rel)) = target {
        if let Some(packed) = root.load(&rel, content_type).await {
            return respond(&packed, req.method(), req.headers());
        }
    }
    next.run(req).await
}

/// The file a URL path names under the web root, `index.html` for a directory. Only plain
/// segments: anything `ServeDir` would have to decode or normalise (`%`, `.`, `..`, empty
/// segments, backslashes, drive or stream colons) returns `None` and is left to it.
fn root_relative(path: &str) -> Option<PathBuf> {
    let path = path.strip_prefix('/')?;
    let path = if path.is_empty() || path.ends_with('/') {
        format!("{path}index.html")
    } else {
        path.to_string()
    };
    let mut rel = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(['\\', ':', '%', '\0']) {
            return None;
        }
        rel.push(part);
    }
    Some(rel)
}

/// With `WS_DIAG` on, logs each web-client response: `web_req path= method= status= enc= bytes=
/// mode=`, where `bytes` is the body as sent (compressed when `enc=gzip`). The router layers this
/// on the web client alone, so routes it matches first (the API, `/ws`, `/ca.crt`, the host's own
/// such as `/admin`) are never logged; unknown `/api/` paths, which fall through to here as `404`s,
/// are skipped too.
pub(crate) async fn log_request(mode: Mode, req: Request, next: Next) -> Response {
    if !ws_diag::enabled() {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let res = next.run(req).await;
    if path.starts_with("/api/") {
        return res;
    }
    let enc = res
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("identity");
    diag!(
        "web_req",
        "path={path} method={method} status={} enc={enc} bytes={} mode={}",
        res.status().as_u16(),
        wire_bytes(&method, &res),
        mode.name()
    );
    res
}

/// The body bytes `res` puts on the wire. A `HEAD` response sends none, whatever its
/// `Content-Length` says (that header describes the `GET` it stands for), so a page load's sum
/// counts only what was sent.
fn wire_bytes(method: &Method, res: &Response) -> u64 {
    if method == Method::HEAD {
        return 0;
    }
    res.headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .or_else(|| res.body().size_hint().exact())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(k.clone(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn gunzip(z: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(z)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    async fn body(r: Response) -> Vec<u8> {
        axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    const JS: &[u8] = b"export function f() { return 'hello hello hello hello hello hello'; }\n";

    #[test]
    fn switch_defaults_to_gzip() {
        assert_eq!(Mode::parse(None), Mode::Gzip);
        assert_eq!(Mode::parse(Some("")), Mode::Gzip);
        assert_eq!(Mode::parse(Some("new")), Mode::Gzip);
        assert_eq!(Mode::parse(Some("old")), Mode::Old);
        assert_eq!(Mode::parse(Some(" OLD ")), Mode::Old);
    }

    #[test]
    fn accept_encoding() {
        let ae = |v: &str| accepts_gzip(&headers(&[(header::ACCEPT_ENCODING, v)]));
        assert!(!accepts_gzip(&HeaderMap::new()));
        assert!(ae("gzip, deflate, br, zstd"));
        assert!(ae("br;q=1.0, GZIP;q=0.5"));
        assert!(ae("x-gzip"));
        assert!(ae("*"));
        assert!(!ae("br, deflate"));
        assert!(!ae("gzip;q=0"));
        assert!(!ae("gzip;q=0.000, *"));
        assert!(!ae("*;q=0"));
        assert!(!ae("gzip;q=nonsense"));
        assert!(!ae("identity"));
    }

    #[test]
    fn if_none_match() {
        let tag = HeaderValue::from_static("\"abc\"");
        let inm = |v: &str| none_match(&headers(&[(header::IF_NONE_MATCH, v)]), &tag);
        assert!(!none_match(&HeaderMap::new(), &tag));
        assert!(inm("\"abc\""));
        assert!(inm("W/\"abc\""));
        assert!(inm("\"x\", \"abc\""));
        assert!(inm("*"));
        assert!(!inm("\"abc-gz\""));
        assert!(!inm("abc"));
    }

    #[test]
    fn packing_is_lossless_and_deterministic() {
        let p = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        let z = p.gzip.as_ref().expect("text compresses");
        assert!(z.len() < JS.len());
        assert_eq!(gunzip(z), JS);
        let again = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        assert_eq!(again.gzip.as_ref(), Some(z));
        assert_eq!(again.etag, p.etag);
        assert_ne!(p.etag, p.etag_gzip);
        let tag = p.etag.to_str().unwrap();
        assert!(
            tag.starts_with('"') && tag.ends_with('"') && tag.len() == 34,
            "{tag}"
        );
        assert_ne!(
            pack("text/css; charset=utf-8", Bytes::from_static(b"a{}a{}a{}")).etag,
            p.etag
        );
    }

    #[test]
    fn images_and_tiny_files_stay_identity() {
        assert!(pack("image/png", Bytes::from_static(JS)).gzip.is_none());
        assert!(
            pack("text/html; charset=utf-8", Bytes::from_static(b"hi"))
                .gzip
                .is_none()
        );
    }

    #[tokio::test]
    async fn gzip_when_asked() {
        let p = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        let r = respond(
            &p,
            &Method::GET,
            &headers(&[(header::ACCEPT_ENCODING, "gzip, br")]),
        );
        assert_eq!(r.status(), StatusCode::OK);
        let h = r.headers().clone();
        assert_eq!(h[header::CONTENT_ENCODING], "gzip");
        assert_eq!(h[header::VARY], "accept-encoding");
        assert_eq!(h[header::ETAG], p.etag_gzip);
        assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert_eq!(gunzip(&body(r).await), JS);
    }

    #[tokio::test]
    async fn identity_when_not_asked() {
        let p = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        for ae in [None, Some("br"), Some("gzip;q=0")] {
            let h = match ae {
                Some(v) => headers(&[(header::ACCEPT_ENCODING, v)]),
                None => HeaderMap::new(),
            };
            let r = respond(&p, &Method::GET, &h);
            assert_eq!(r.status(), StatusCode::OK);
            assert!(!r.headers().contains_key(header::CONTENT_ENCODING));
            assert_eq!(r.headers()[header::VARY], "accept-encoding");
            assert_eq!(r.headers()[header::ETAG], p.etag);
            assert_eq!(body(r).await, JS);
        }
        // Nothing to choose between for a PNG, so no Vary.
        let png = pack("image/png", Bytes::from_static(b"\x89PNG"));
        let r = respond(
            &png,
            &Method::GET,
            &headers(&[(header::ACCEPT_ENCODING, "gzip")]),
        );
        assert!(!r.headers().contains_key(header::VARY));
        assert!(!r.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
    }

    #[tokio::test]
    async fn not_modified_on_matching_etag() {
        let p = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        let gz = p.etag_gzip.to_str().unwrap();
        let id = p.etag.to_str().unwrap();
        let ask = |method: Method, ae: Option<&str>, inm: &str| {
            let mut h = headers(&[(header::IF_NONE_MATCH, inm)]);
            if let Some(ae) = ae {
                h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(ae).unwrap());
            }
            respond(&p, &method, &h)
        };
        let r = ask(Method::GET, Some("gzip"), gz);
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(r.headers()[header::ETAG], gz);
        assert_eq!(r.headers()[header::VARY], "accept-encoding");
        assert!(!r.headers().contains_key(header::CONTENT_ENCODING));
        assert!(body(r).await.is_empty());
        assert_eq!(
            ask(Method::HEAD, None, id).status(),
            StatusCode::NOT_MODIFIED
        );
        // The other encoding's tag names another representation.
        assert_eq!(ask(Method::GET, None, gz).status(), StatusCode::OK);
        assert_eq!(ask(Method::GET, Some("gzip"), id).status(), StatusCode::OK);
        // Not a cache validation on other methods.
        assert_eq!(ask(Method::POST, Some("gzip"), gz).status(), StatusCode::OK);
    }

    #[test]
    fn head_sends_no_body_bytes() {
        let p = pack("text/javascript; charset=utf-8", Bytes::from_static(JS));
        let gz = headers(&[(header::ACCEPT_ENCODING, "gzip")]);
        let sent = p.gzip.as_ref().unwrap().len() as u64;
        assert_eq!(
            wire_bytes(&Method::GET, &respond(&p, &Method::GET, &gz)),
            sent
        );
        assert_eq!(
            wire_bytes(&Method::HEAD, &respond(&p, &Method::HEAD, &gz)),
            0
        );
        // A HEAD answered with a Content-Length still sends no body.
        let mut r = respond(&p, &Method::HEAD, &gz);
        r.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(sent));
        assert_eq!(wire_bytes(&Method::HEAD, &r), 0);
        assert_eq!(wire_bytes(&Method::GET, &r), sent);
    }

    #[test]
    fn root_paths() {
        let rel = |p: &str| root_relative(p).map(|r| r.to_string_lossy().replace('\\', "/"));
        assert_eq!(rel("/").as_deref(), Some("index.html"));
        assert_eq!(rel("/js/main.js").as_deref(), Some("js/main.js"));
        assert_eq!(rel("/dir/").as_deref(), Some("dir/index.html"));
        for bad in [
            "",
            "/../Cargo.toml",
            "/js/../../x",
            "/./index.html",
            "//index.html",
            "/js//main.js",
            "/%2e%2e/x",
            "/C:/Windows/win.ini",
            "/index.html::$DATA",
            "/js\\..\\..\\x",
        ] {
            assert_eq!(rel(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn embedded_files_are_packed_once() {
        static FILES: &[(&str, &[u8])] = &[("index.html", JS), ("icons/a.png", b"\x89PNG")];
        let assets = EmbeddedAssets::new(FILES);
        let get = |path: &str| {
            Request::builder()
                .uri(path)
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let r = assets.serve(get("/")).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let first = assets.files[0].packed.get().unwrap().clone();
        assets.serve(get("/index.html")).await;
        assert!(Arc::ptr_eq(&first, assets.files[0].packed.get().unwrap()));
        assert!(assets.files[1].packed.get().is_none());
        let r = assets.serve(get("/icons/a.png")).await;
        assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            assets.serve(get("/nope.js")).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn root_files_reload_when_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.js");
        std::fs::write(&file, JS).unwrap();
        let assets = RootAssets::new(dir.path().to_path_buf());
        let ct = "text/javascript; charset=utf-8";
        let first = assets.load(Path::new("a.js"), ct).await.unwrap();
        let again = assets.load(Path::new("a.js"), ct).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        std::fs::write(
            &file,
            b"export const changed = 'changed changed changed changed';",
        )
        .unwrap();
        let changed = assets.load(Path::new("a.js"), ct).await.unwrap();
        assert_ne!(changed.etag, first.etag);
        assert!(assets.load(Path::new("missing.js"), ct).await.is_none());
        std::fs::create_dir(dir.path().join("sub.js")).unwrap();
        assert!(assets.load(Path::new("sub.js"), ct).await.is_none());
    }
}
