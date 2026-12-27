//! The web client over a real socket: gzip when the browser accepts it, identity when not, ETags
//! and `304`s, with the server's security headers on every answer. Also counts what a cold page
//! load of the real `web/` client costs on the wire (GOAL-50 E8); run with `--nocapture` to see it.
//! It prints two totals, identity against gzip: a first visit (the page's fetches, `sw.js`, and the
//! service worker's install fetching its `SHELL` again), and every embedded file once, the set the
//! E8 baseline of 289,679 B counted, so before and after compare like for like. The figures are in
//! the `assets` module docs.
//!
//! Every server here is built with gzip passed in, not read from `WS_G50_GZIP`, so a shell that
//! has the switch set for a measurement does not change what these tests see.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use ws_signaling::{SignalingConfig, SignalingServer};

/// What Chrome sends.
const CHROME_AE: &str = "gzip, deflate, br, zstd";
/// Headers the router sets on every response, which no answer here may lose.
const KEPT: &[&str] = &[
    "content-security-policy: default-src 'self'",
    "x-content-type-options: nosniff",
    "cross-origin-opener-policy: same-origin",
    "cross-origin-resource-policy: same-origin",
    "permissions-policy: microphone=(self)",
    "referrer-policy: no-referrer",
    "cache-control: no-store",
];

struct Http {
    status: u16,
    /// Lower-cased.
    head: String,
    body: Vec<u8>,
}

impl Http {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim())
        })
    }

    fn assert_kept(&self) {
        for h in KEPT {
            assert!(self.head.contains(h), "missing {h:?} in\n{}", self.head);
        }
    }
}

async fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Http {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += "\r\n";
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..split].to_vec())
        .unwrap()
        .to_lowercase();
    Http {
        status: head[9..12].parse().unwrap(),
        head,
        body: raw[split + 4..].to_vec(),
    }
}

fn gunzip(z: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(z)
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// The server with gzip on. The switch is passed, not read from `WS_G50_GZIP`, so these checks
/// hold even in a shell that has it set to `old` for a measurement.
async fn serve(config: SignalingConfig) -> SocketAddr {
    let (server, _events) = SignalingServer::new(config).unwrap();
    let router = server.router_with_gzip(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

const PAGE: &[u8] = b"<!doctype html><title>web-stream</title><script type=module src=js/main.js>\
                      </script><p>hello hello hello hello hello hello hello hello hello</p>";
const SCRIPT: &[u8] = b"export function main() { return 'main main main main main main main'; }\n\
                        export function also() { return 'main main main main main main main'; }\n";

/// The checks both sources must pass: `/` and `/js/main.js` are text, `/icon.png` is not.
async fn check_negotiation(addr: SocketAddr) {
    for (path, want) in [("/", PAGE), ("/js/main.js", SCRIPT)] {
        let gz = get(addr, path, &[("Accept-Encoding", CHROME_AE)]).await;
        assert_eq!(gz.status, 200, "{path}");
        assert_eq!(gz.header("content-encoding"), Some("gzip"), "{path}");
        assert_eq!(gz.header("vary"), Some("accept-encoding"), "{path}");
        assert_eq!(
            gz.header("content-length"),
            Some(gz.body.len().to_string().as_str())
        );
        assert!(gz.body.len() < want.len(), "{path}");
        assert_eq!(gunzip(&gz.body), want, "{path}");
        gz.assert_kept();
        let gz_tag = gz.header("etag").unwrap().to_string();
        assert!(
            gz_tag.starts_with('"') && gz_tag.ends_with("-gz\""),
            "{gz_tag}"
        );

        let id = get(addr, path, &[]).await;
        assert_eq!(id.status, 200);
        assert_eq!(id.header("content-encoding"), None);
        assert_eq!(id.header("vary"), Some("accept-encoding"));
        assert_eq!(id.body, want);
        id.assert_kept();
        let id_tag = id.header("etag").unwrap().to_string();
        assert_ne!(id_tag, gz_tag);

        let not_modified = get(
            addr,
            path,
            &[("Accept-Encoding", CHROME_AE), ("If-None-Match", &gz_tag)],
        )
        .await;
        assert_eq!(not_modified.status, 304, "{path}");
        assert!(not_modified.body.is_empty());
        assert_eq!(not_modified.header("etag"), Some(gz_tag.as_str()));
        not_modified.assert_kept();
        let not_modified = get(addr, path, &[("If-None-Match", &id_tag)]).await;
        assert_eq!(not_modified.status, 304, "{path}");
        not_modified.assert_kept();
        // A stale tag gets the file.
        let stale = get(addr, path, &[("If-None-Match", "\"0000\"")]).await;
        assert_eq!((stale.status, stale.body.as_slice()), (200, want));
    }

    let png = get(addr, "/icon.png", &[("Accept-Encoding", CHROME_AE)]).await;
    assert_eq!(png.status, 200);
    assert_eq!(png.header("content-type"), Some("image/png"));
    assert_eq!(png.header("content-encoding"), None);
    assert_eq!(png.body, b"\x89PNG");
    let tag = png.header("etag").unwrap().to_string();
    assert_eq!(
        get(addr, "/icon.png", &[("If-None-Match", &tag)])
            .await
            .status,
        304
    );

    let missing = get(addr, "/js/other.js", &[("Accept-Encoding", CHROME_AE)]).await;
    assert_eq!(missing.status, 404);
    let escape = get(addr, "/../Cargo.toml", &[("Accept-Encoding", CHROME_AE)]).await;
    assert_eq!(escape.status, 404);
}

#[tokio::test]
async fn built_in_client_is_gzipped_with_etags() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    config.embedded_web = &[
        ("index.html", PAGE),
        ("js/main.js", SCRIPT),
        ("icon.png", b"\x89PNG"),
    ];
    check_negotiation(serve(config).await).await;
}

#[tokio::test]
async fn web_root_is_gzipped_with_etags() {
    let data = tempfile::tempdir().unwrap();
    let web = tempfile::tempdir().unwrap();
    std::fs::create_dir(web.path().join("js")).unwrap();
    std::fs::write(web.path().join("index.html"), PAGE).unwrap();
    std::fs::write(web.path().join("js/main.js"), SCRIPT).unwrap();
    std::fs::write(web.path().join("icon.png"), b"\x89PNG").unwrap();
    std::fs::write(web.path().join("notes.txt"), b"plain").unwrap();
    let mut config =
        SignalingConfig::new("127.0.0.1:0".parse().unwrap(), data.path().to_path_buf());
    config.web_root = Some(web.path().to_path_buf());
    let addr = serve(config).await;
    check_negotiation(addr).await;

    // Editing a file shows on the next load, under a new tag.
    let before = get(addr, "/js/main.js", &[]).await;
    std::fs::write(web.path().join("js/main.js"), b"export const edited = 1;\n").unwrap();
    let after = get(
        addr,
        "/js/main.js",
        &[("If-None-Match", before.header("etag").unwrap())],
    )
    .await;
    assert_eq!(
        (after.status, after.body.as_slice()),
        (200, &b"export const edited = 1;\n"[..])
    );
    assert_ne!(after.header("etag"), before.header("etag"));

    // What the cache doesn't handle is still ServeDir's: other types, directories, ranges.
    let txt = get(addr, "/notes.txt", &[("Accept-Encoding", CHROME_AE)]).await;
    assert_eq!((txt.status, txt.body.as_slice()), (200, &b"plain"[..]));
    assert_eq!(txt.header("content-encoding"), None);
    txt.assert_kept();
    assert_eq!(get(addr, "/js", &[]).await.status, 307);
    let range = get(
        addr,
        "/index.html",
        &[("Accept-Encoding", CHROME_AE), ("Range", "bytes=0-4")],
    )
    .await;
    assert_eq!((range.status, range.body.as_slice()), (206, &PAGE[..5]));
}

/// The real client's directory.
fn web_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web")
}

/// Whether `c` can be part of a JavaScript identifier (ASCII is enough for the client).
fn ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

/// Every module specifier in `text`, in either quote style: static imports and re-exports
/// (`import … from '…'`, `export … from "…"`, `import '…'`) and dynamic `import('…')`. A dynamic
/// import of anything but a plain string fails the test, because a count that can't follow it
/// would come out short without saying so.
fn specifiers(text: &str, file: &str) -> Vec<String> {
    let mut out = Vec::new();
    for keyword in ["import", "from"] {
        for (at, _) in text.match_indices(keyword) {
            // Not part of a longer name (`imports`, `fromage`) or a property (`Array.from`,
            // `import.meta`).
            let before = text[..at].chars().next_back();
            let rest = &text[at + keyword.len()..];
            if before.is_some_and(|c| ident(c) || c == '.')
                || rest.chars().next().is_some_and(|c| ident(c) || c == '.')
            {
                continue;
            }
            let rest = rest.trim_start();
            let (dynamic, rest) = match rest.strip_prefix('(') {
                Some(arg) if keyword == "import" => (true, arg.trim_start()),
                _ => (false, rest),
            };
            let Some(quote) = rest
                .chars()
                .next()
                .filter(|c| matches!(c, '\'' | '"' | '`'))
            else {
                assert!(
                    !dynamic,
                    "{file}: import() of a computed specifier: import({}",
                    rest.chars().take(40).collect::<String>()
                );
                continue;
            };
            let spec = &rest[1..];
            let spec = &spec[..spec.find(quote).unwrap_or(spec.len())];
            assert!(
                !(dynamic && spec.contains("${")),
                "{file}: import() of a template: {spec}"
            );
            out.push(spec.to_string());
        }
    }
    out
}

#[test]
fn finds_every_import_form() {
    let js = "import { a } from './a.js';\n\
              import {\n  b,\n} from \"./b.js\";\n\
              import './side.js';\n\
              export * from '../up.js';\n\
              const c = await import(\"./c.js\");\n\
              const d = import( `./d.js` );\n\
              const e = Array.from(x); import.meta.url; // imports from nowhere\n";
    assert_eq!(
        specifiers(js, "t.js"),
        [
            "./side.js",
            "./c.js",
            "./d.js",
            "./a.js",
            "./b.js",
            "../up.js"
        ]
    );
    let resolved: Vec<_> = specifiers(js, "t.js")
        .iter()
        .filter_map(|s| resolve("/js/", s))
        .collect();
    assert_eq!(resolved[5], "/up.js");
    assert_eq!(resolve("/js/", "https://x.test/y.js"), None);
    assert_eq!(resolve("/js/", "pkg"), None);
    let computed = std::panic::catch_unwind(|| specifiers("import(name)", "t.js"));
    assert!(computed.is_err());
}

/// `spec` as a URL path, relative to the directory `dir` (`/js/`), or `None` if it names another
/// origin or a bare package name, which the browser would not fetch from the host.
fn resolve(dir: &str, spec: &str) -> Option<String> {
    let spec = spec.split(['?', '#']).next().unwrap();
    let mut parts: Vec<&str> = if spec.starts_with("./") || spec.starts_with("../") {
        dir.split('/').filter(|p| !p.is_empty()).collect()
    } else if spec.starts_with('/') && !spec.starts_with("//") {
        Vec::new()
    } else {
        return None;
    };
    for part in spec.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// What the page itself fetches on a cold load, as URL paths: `/`, every local `href`/`src` in
/// `index.html` (either quote style), and every module those scripts import, transitively, by
/// static or dynamic import.
fn page_requests(web: &Path) -> Vec<String> {
    let html = std::fs::read_to_string(web.join("index.html")).unwrap();
    let mut out = vec!["/".to_string()];
    for attr in ["href=", "src="] {
        for part in html.split(attr).skip(1) {
            let Some(quote) = part.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
                panic!("index.html: unquoted {attr}{}", &part[..part.len().min(40)]);
            };
            let url = part[1..].split(quote).next().unwrap();
            if !url.starts_with('#') && !url.contains(':') {
                out.extend(resolve("/", &format!("./{url}")));
            }
        }
    }
    // An inline `<script type=module>` would import too.
    out.extend(
        specifiers(&html, "index.html")
            .iter()
            .filter_map(|s| resolve("/", s)),
    );
    let mut seen: BTreeSet<String> = BTreeSet::new();
    out.retain(|p| seen.insert(p.clone()));
    // The host embeds js/guard.js a second time (crates/host/build.rs); a web root has it once. The
    // page fetches both, so it stays in the list twice.
    for p in out.iter_mut().filter(|p| *p == "/api/guard.js") {
        *p = "/js/guard.js".into();
    }
    let mut queue: Vec<String> = out.iter().filter(|p| p.ends_with(".js")).cloned().collect();
    while let Some(script) = queue.pop() {
        let text = std::fs::read_to_string(web.join(&script[1..]))
            .unwrap_or_else(|e| panic!("{script}: {e}"));
        let dir = &script[..script.rfind('/').unwrap() + 1];
        for path in specifiers(&text, &script)
            .iter()
            .filter_map(|s| resolve(dir, s))
        {
            if seen.insert(path.clone()) {
                if path.ends_with(".js") {
                    queue.push(path.clone());
                }
                out.push(path);
            }
        }
    }
    out
}

/// The service worker's `SHELL` list, which its install step fetches again (`no-store` means the
/// HTTP cache has none of the page's own fetches).
fn shell_requests(web: &Path) -> Vec<String> {
    let sw = std::fs::read_to_string(web.join("sw.js")).unwrap();
    let list = sw.split("const SHELL = [").nth(1).unwrap();
    let list = &list[..list.find("];").unwrap()];
    list.split('\'')
        .skip(1)
        .step_by(2)
        .map(|p| format!("/{}", p.trim_start_matches("./")))
        .collect()
}

/// Every file `crates/host/build.rs` embeds, once each: the set GOAL-50 E8's baseline of
/// 289,679 B counted (31 text files and the PNGs, by size on disk).
fn embedded_set(web: &Path) -> Vec<String> {
    let mut out: Vec<String> = ["index.html", "style.css", "manifest.webmanifest", "sw.js"]
        .iter()
        .map(|n| format!("/{n}"))
        .collect();
    for (dir, ext) in [("js", "js"), ("icons", "png")] {
        let mut names: Vec<String> = std::fs::read_dir(web.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == ext))
            .map(|p| format!("/{dir}/{}", p.file_name().unwrap().to_str().unwrap()))
            .collect();
        names.sort();
        out.extend(names);
    }
    out
}

/// GOAL-50 E8's baseline: the embedded set, identity, before this change.
const E8_BASELINE: usize = 289_679;

#[derive(Default, Clone, Copy)]
struct Tally {
    files: usize,
    identity: usize,
    gzip: usize,
    /// `gzip` plus each response's status line and headers.
    gzip_wire: usize,
}

impl std::ops::Add for Tally {
    type Output = Tally;
    fn add(self, o: Tally) -> Tally {
        Tally {
            files: self.files + o.files,
            identity: self.identity + o.identity,
            gzip: self.gzip + o.gzip,
            gzip_wire: self.gzip_wire + o.gzip_wire,
        }
    }
}

/// Fetches every path in both encodings, checks gzip decodes to the identity body, prints a line
/// per file and a total under `label`.
async fn count(addr: SocketAddr, label: &str, paths: &[String]) -> Tally {
    let mut b = Tally::default();
    for path in paths {
        let id = get(addr, path, &[]).await;
        let gz = get(addr, path, &[("Accept-Encoding", CHROME_AE)]).await;
        assert_eq!((id.status, gz.status), (200, 200), "{path}");
        let decoded = match gz.header("content-encoding") {
            Some("gzip") => gunzip(&gz.body),
            _ => gz.body.clone(),
        };
        assert_eq!(decoded, id.body, "{path}");
        b.files += 1;
        b.identity += id.body.len();
        b.gzip += gz.body.len();
        b.gzip_wire += gz.body.len() + gz.head.len() + 4;
        println!(
            "{label:>10} {path:<28} identity {:>7} gzip {:>7}",
            id.body.len(),
            gz.body.len()
        );
    }
    report(label, b);
    b
}

fn report(label: &str, b: Tally) {
    println!(
        "{label}: {} requests, identity {} B, gzip {} B ({:+.1}%), gzip with response heads {} B",
        b.files,
        b.identity,
        b.gzip,
        100.0 * (b.gzip as f64 / b.identity as f64 - 1.0),
        b.gzip_wire
    );
}

#[tokio::test]
async fn cold_page_load_bytes() {
    let data = tempfile::tempdir().unwrap();
    let web = web_dir();
    let mut config =
        SignalingConfig::new("127.0.0.1:0".parse().unwrap(), data.path().to_path_buf());
    config.web_root = Some(web.clone());
    let addr = serve(config).await;

    let page = page_requests(&web);
    assert!(page.iter().any(|p| p == "/js/main.js"), "{page:?}");
    let shell = shell_requests(&web);

    // A first visit: the page's own fetches, then the service worker's registration (sw.js) and
    // install (SHELL, fetched again because `no-store` left nothing in the HTTP cache).
    let cold = count(addr, "page", &page).await
        + count(addr, "sw.js", &["/sw.js".to_string()]).await
        + count(addr, "sw install", &shell).await;
    report("cold load (page + sw.js + sw install)", cold);

    // Like-for-like with the E8 baseline, which summed the embedded files once each.
    let set = embedded_set(&web);
    let e8 = count(addr, "E8 set", &set).await;
    println!(
        "E8 baseline {E8_BASELINE} B identity; now identity {} B, gzip {} B ({:+.1}% against the \
         baseline)",
        e8.identity,
        e8.gzip,
        100.0 * (e8.gzip as f64 / E8_BASELINE as f64 - 1.0)
    );
    assert!(set.len() > 30, "{set:?}");
    assert!(cold.gzip < cold.identity && e8.gzip < e8.identity);
}
