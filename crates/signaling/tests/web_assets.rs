//! The web client over a real socket: gzip when the browser accepts it, identity when not, ETags
//! and `304`s, with the server's security headers on every answer. Also counts what a cold page
//! load of the real `web/` client costs on the wire (GOAL-50 E8); run with `--nocapture` to see it.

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

async fn serve(config: SignalingConfig) -> SocketAddr {
    let (server, _events) = SignalingServer::new(config).unwrap();
    let router = server.router();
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

/// Every local `href`/`src` in `index.html`, and the scripts those import (`'./x.js'`), as URL
/// paths: what the page itself fetches on a cold load.
fn page_requests(web: &Path) -> Vec<String> {
    let html = std::fs::read_to_string(web.join("index.html")).unwrap();
    let mut out = vec!["/".to_string()];
    for attr in ["href=\"", "src=\""] {
        for part in html.split(attr).skip(1) {
            let url = part.split('"').next().unwrap();
            if !url.contains(':') && !url.starts_with('#') {
                out.push(format!("/{}", url.trim_start_matches("./")));
            }
        }
    }
    let mut seen: BTreeSet<String> = out.iter().cloned().collect();
    let mut queue: Vec<String> = out.iter().filter(|p| p.ends_with(".js")).cloned().collect();
    while let Some(script) = queue.pop() {
        let text = std::fs::read_to_string(web.join(&script[1..])).unwrap();
        let dir = &script[..script.rfind('/').unwrap() + 1];
        for part in text.split("'./").skip(1) {
            let Some(name) = part.split('\'').next().filter(|n| n.ends_with(".js")) else {
                continue;
            };
            let path = format!("{dir}{name}");
            if seen.insert(path.clone()) {
                out.push(path.clone());
                queue.push(path);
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

#[tokio::test]
async fn cold_page_load_bytes() {
    let data = tempfile::tempdir().unwrap();
    let web = web_dir();
    let mut config =
        SignalingConfig::new("127.0.0.1:0".parse().unwrap(), data.path().to_path_buf());
    config.web_root = Some(web.clone());
    let addr = serve(config).await;

    let page = page_requests(&web);
    let shell = shell_requests(&web);
    let mut totals = Vec::new();
    for (label, paths) in [
        ("page", page.clone()),
        ("sw.js", vec!["/sw.js".to_string()]),
        ("sw install", shell.clone()),
    ] {
        let (mut identity, mut gzip, mut gzip_wire) = (0, 0, 0);
        for path in &paths {
            let id = get(addr, path, &[]).await;
            let gz = get(addr, path, &[("Accept-Encoding", CHROME_AE)]).await;
            assert_eq!((id.status, gz.status), (200, 200), "{path}");
            let decoded = match gz.header("content-encoding") {
                Some("gzip") => gunzip(&gz.body),
                _ => gz.body.clone(),
            };
            assert_eq!(decoded, id.body, "{path}");
            identity += id.body.len();
            gzip += gz.body.len();
            gzip_wire += gz.body.len() + gz.head.len() + 4;
            println!(
                "{label:>10} {path:<28} identity {:>7} gzip {:>7}",
                id.body.len(),
                gz.body.len()
            );
        }
        println!(
            "{label:>10} total: {} files, identity {identity} B, gzip {gzip} B ({:.1}%), \
             gzip with response heads {gzip_wire} B",
            paths.len(),
            100.0 * gzip as f64 / identity as f64
        );
        totals.push((identity, gzip));
    }
    let identity: usize = totals.iter().map(|t| t.0).sum();
    let gzip: usize = totals.iter().map(|t| t.1).sum();
    println!(
        "cold load (page + sw.js + sw install): identity {identity} B, gzip {gzip} B ({:.1}%)",
        100.0 * gzip as f64 / identity as f64
    );
    assert!(page.iter().any(|p| p == "/js/main.js"), "{page:?}");
    assert!(gzip < identity);
}
