//! Pairing and signaling over a real socket.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Role;
use ws_proto::{ByeReason, ClientSignal, HostSignal};
use ws_signaling::{Notice, SessionEvent, SignalingConfig, SignalingServer, TlsSource};

struct Http {
    status: u16,
    headers: String,
    body: String,
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
    body: &str,
) -> Http {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(o) = origin {
        req += &format!("Origin: {o}\r\n");
    }
    if let Some(c) = cookie {
        req += &format!("Cookie: {c}\r\n");
    }
    req += "\r\n";
    req += body;
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head[9..12].parse().unwrap();
    Http {
        status,
        headers: head.to_string(),
        body: body.to_string(),
    }
}

fn body_json(h: &Http) -> serde_json::Value {
    serde_json::from_str(&h.body).unwrap_or_else(|_| panic!("not json: {}", h.body))
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn ws_connect(addr: SocketAddr, cookie: &str) -> Result<Ws, u16> {
    ws_connect_with(addr, cookie, &[]).await
}

async fn ws_connect_with(
    addr: SocketAddr,
    cookie: &str,
    headers: &[(&'static str, &str)],
) -> Result<Ws, u16> {
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", format!("https://{addr}").parse().unwrap());
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    for (name, value) in headers {
        req.headers_mut().insert(*name, value.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(resp.status().as_u16()),
        Err(e) => panic!("{e}"),
    }
}

async fn next_host_msg<
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
>(
    ws: &mut S,
) -> HostSignal {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = msg {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// The welcome of a host with this data folder, its id taken from the CA certificate there.
fn welcome(data_dir: &Path) -> HostSignal {
    let ca = CertificateDer::from_pem_file(data_dir.join("tls-ca-cert.pem")).unwrap();
    let id = Sha256::digest(&ca)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    HostSignal::Welcome {
        ice_servers: vec![],
        host_id: Some(id),
        features: vec!["no-media".into()],
    }
}

/// Pairs a browser and returns its cookie.
async fn pair(
    addr: SocketAddr,
    origin: Option<&str>,
    handle: &ws_signaling::SignalingHandle,
    events: &mut ws_signaling::SignalingEvents,
) -> String {
    handle.open_pairing().await.unwrap();
    let r = request(
        addr,
        "POST",
        "/api/pair/start",
        origin,
        None,
        r#"{"device_name":"Test browser"}"#,
    )
    .await;
    let pairing_id = body_json(&r)["pairing_id"].as_str().unwrap().to_string();
    let Some(Notice::PairingCode { code, .. }) = events.notices.recv().await else {
        panic!("no pairing code");
    };
    let r = request(
        addr,
        "POST",
        "/api/pair/confirm",
        origin,
        None,
        &format!(r#"{{"pairing_id":"{pairing_id}","code":"{code}"}}"#),
    )
    .await;
    let token = r
        .headers
        .split("__Host-ws_device=")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    format!("__Host-ws_device={token}")
}

#[tokio::test]
async fn pair_then_signal() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let origin = Some(origin.as_str());

    let r = request(addr, "GET", "/api/session", None, None, "").await;
    assert_eq!(r.status, 401);
    assert!(r.headers.to_lowercase().contains("content-security-policy"));
    assert_eq!(
        ws_connect(addr, "__Host-ws_device=nope").await.err(),
        Some(401)
    );

    // Cross-origin pairing is refused.
    let r = request(
        addr,
        "POST",
        "/api/pair/start",
        Some("https://evil.example"),
        None,
        r#"{"device_name":"x"}"#,
    )
    .await;
    assert_eq!(r.status, 403);

    let r = request(
        addr,
        "POST",
        "/api/pair/start",
        origin,
        None,
        r#"{"device_name":"x"}"#,
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(body_json(&r)["error"], "pairing_closed");
    handle.open_pairing().await.unwrap();

    let r = request(
        addr,
        "POST",
        "/api/pair/start",
        origin,
        None,
        r#"{"device_name":"Test browser"}"#,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let pairing_id = body_json(&r)["pairing_id"].as_str().unwrap().to_string();
    let code = match events.notices.recv().await.unwrap() {
        Notice::PairingCode {
            code, device_name, ..
        } => {
            assert_eq!(device_name, "Test browser");
            code
        }
        other => panic!("{other:?}"),
    };

    let wrong = if code == "000000" { "111111" } else { "000000" };
    let r = request(
        addr,
        "POST",
        "/api/pair/confirm",
        origin,
        None,
        &format!(r#"{{"pairing_id":"{pairing_id}","code":"{wrong}"}}"#),
    )
    .await;
    assert_eq!(r.status, 403);
    assert_eq!(body_json(&r)["attempts_left"], 2);

    let r = request(
        addr,
        "POST",
        "/api/pair/confirm",
        origin,
        None,
        &format!(r#"{{"pairing_id":"{pairing_id}","code":"{code}"}}"#),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let set_cookie = r
        .headers
        .lines()
        .find(|l| l.to_lowercase().starts_with("set-cookie:"))
        .unwrap();
    assert!(
        set_cookie.contains("HttpOnly")
            && set_cookie.contains("SameSite=Strict")
            && set_cookie.contains("Secure")
    );
    let token = set_cookie
        .split("__Host-ws_device=")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let cookie = format!("__Host-ws_device={token}");
    let r2 = request(addr, "GET", "/api/session", None, Some(&cookie), "").await;
    assert_eq!(r2.status, 200);
    assert_eq!(body_json(&r2)["device"], "Test browser");

    // Signaling.
    let mut ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next_host_msg(&mut ws).await, welcome(dir.path()));
    let mut session = events.sessions.recv().await.unwrap();
    assert_eq!(session.device_name, "Test browser");
    assert_eq!(session.host.as_deref(), Some("127.0.0.1"));
    assert!(session.send(HostSignal::Offer { sdp: "v=0".into() }).await);
    assert_eq!(
        next_host_msg(&mut ws).await,
        HostSignal::Offer { sdp: "v=0".into() }
    );
    ws.send(Message::text(r#"{"type":"answer","sdp":"v=0 answer"}"#))
        .await
        .unwrap();
    assert_eq!(
        session.recv().await,
        Some(SessionEvent::Signal(ClientSignal::Answer {
            sdp: "v=0 answer".into()
        }))
    );
    ws.send(Message::text(r#"{"type":"nonsense"}"#))
        .await
        .unwrap();
    assert!(matches!(
        next_host_msg(&mut ws).await,
        HostSignal::Error { .. }
    ));

    let mut ws2 = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(
        next_host_msg(&mut ws).await,
        HostSignal::Bye {
            reason: ByeReason::Replaced
        }
    );
    assert_eq!(next_host_msg(&mut ws2).await, welcome(dir.path()));
    assert_eq!(session.recv().await, None);
    let mut session2 = events.sessions.recv().await.unwrap();
    assert!(session2.host.is_some());

    ws2.send(Message::text(r#"{"type":"handoff"}"#))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), ws2.next())
        .await
        .unwrap();
    assert!(
        matches!(closed, Some(Ok(Message::Close(Some(ref f)))) if f.reason == "handoff"),
        "{closed:?}"
    );
    assert_eq!(session2.recv().await, Some(SessionEvent::HandedOff));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), session2.recv())
            .await
            .is_err()
    );

    let mut ws3 = ws_connect_with(addr, &cookie, &[("cf-connecting-ip", "198.51.100.9")])
        .await
        .unwrap();
    assert_eq!(next_host_msg(&mut ws3).await, welcome(dir.path()));
    assert_eq!(
        session2.recv().await,
        Some(SessionEvent::Ended(ByeReason::Replaced))
    );
    assert_eq!(session2.recv().await, None);
    let mut session3 = events.sessions.recv().await.unwrap();
    assert_eq!(session3.host, None);

    // Unpairing a handed-off session ends it too.
    ws3.send(Message::text(r#"{"type":"handoff"}"#))
        .await
        .unwrap();
    assert_eq!(session3.recv().await, Some(SessionEvent::HandedOff));
    let r = request(addr, "POST", "/api/unpair", origin, Some(&cookie), "{}").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        session3.recv().await,
        Some(SessionEvent::Ended(ByeReason::Revoked))
    );
    assert_eq!(ws_connect(addr, &cookie).await.err(), Some(401));
}

#[tokio::test]
async fn unpair_kicks_a_live_socket() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let origin = Some(origin.as_str());
    let cookie = pair(addr, origin, &handle, &mut events).await;
    let mut ws2 = ws_connect(addr, &cookie).await.unwrap();
    next_host_msg(&mut ws2).await;
    let _session = events.sessions.recv().await.unwrap();

    // Unpairing kicks the live session and kills the token.
    let r = request(addr, "POST", "/api/unpair", origin, Some(&cookie), "{}").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        next_host_msg(&mut ws2).await,
        HostSignal::Bye {
            reason: ByeReason::Revoked
        }
    );
    assert_eq!(ws_connect(addr, &cookie).await.err(), Some(401));
}

#[tokio::test]
async fn serves_the_built_in_web_client() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    config.embedded_web = &[
        ("index.html", b"<!doctype html>hi"),
        ("js/main.js", b"export {};"),
    ];
    let (server, _events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let r = request(addr, "GET", "/", None, None, "").await;
    assert_eq!((r.status, r.body.as_str()), (200, "<!doctype html>hi"));
    let headers = r.headers.to_lowercase();
    assert!(headers.contains("content-type: text/html"));
    assert!(headers.contains("content-security-policy"));
    assert!(headers.contains("cross-origin-opener-policy: same-origin"));
    assert!(headers.contains("permissions-policy: microphone=(self), camera=()"));
    let r = request(addr, "GET", "/js/main.js", None, None, "").await;
    assert_eq!(r.status, 200);
    assert!(r.headers.to_lowercase().contains("text/javascript"));
    assert_eq!(
        request(addr, "GET", "/js/other.js", None, None, "")
            .await
            .status,
        404
    );
    assert_eq!(
        request(addr, "GET", "/../Cargo.toml", None, None, "")
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn pairing_link_pairs_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let origin = Some(origin.as_str());
    let body = |link: &str| format!(r#"{{"link":"{link}","device_name":"Phone"}}"#);

    let r = request(addr, "POST", "/api/pair/link", origin, None, &body("x")).await;
    assert_eq!(
        (r.status, &*body_json(&r)["error"].to_string()),
        (403, "\"pairing_closed\"")
    );

    let link = handle.open_pairing().await.unwrap();
    let r = request(
        addr,
        "POST",
        "/api/pair/link",
        Some("https://evil.example"),
        None,
        &body(&link),
    )
    .await;
    assert_eq!(r.status, 403);
    let r = request(addr, "POST", "/api/pair/link", origin, None, &body("wrong")).await;
    assert_eq!(r.status, 403);

    let r = request(addr, "POST", "/api/pair/link", origin, None, &body(&link)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.headers.contains("__Host-ws_device="));
    assert_eq!(
        events.notices.recv().await,
        Some(Notice::Paired {
            device_name: "Phone".into()
        })
    );
    let r = request(addr, "POST", "/api/pair/link", origin, None, &body(&link)).await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn a_host_with_a_certificate_from_elsewhere_sends_no_id() {
    // Any certificate will do; this one another host made for itself.
    let other = tempfile::tempdir().unwrap();
    let any = "127.0.0.1:0".parse().unwrap();
    SignalingServer::new(SignalingConfig::new(any, other.path().to_path_buf())).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut config = SignalingConfig::new(any, dir.path().to_path_buf());
    config.tls = TlsSource::Files {
        cert: other.path().join("tls-cert.pem"),
        key: other.path().join("tls-key.pem"),
    };
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let cookie = pair(addr, Some(&origin), &handle, &mut events).await;

    let mut ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(
        next_host_msg(&mut ws).await,
        HostSignal::Welcome {
            ice_servers: vec![],
            host_id: None,
            features: vec!["no-media".into()],
        }
    );
}

#[tokio::test]
async fn another_origin_pairs_for_a_token_and_signals_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let other = Some("https://other-pc.example:8443");

    let r = request(addr, "OPTIONS", "/api/pair/start", other, None, "").await;
    assert_eq!(r.status, 204);
    let lower = r.headers.to_lowercase();
    assert!(lower.contains("access-control-allow-origin: https://other-pc.example:8443"));
    assert!(lower.contains("access-control-allow-headers: content-type, authorization"));
    assert!(!lower.contains("access-control-allow-credentials"));

    handle.open_pairing().await.unwrap();
    let r = request(
        addr,
        "POST",
        "/api/pair/start",
        other,
        None,
        r#"{"device_name":"iPhone","want_token":true}"#,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let pairing_id = body_json(&r)["pairing_id"].as_str().unwrap().to_string();
    let Some(Notice::PairingCode { code, .. }) = events.notices.recv().await else {
        panic!("no pairing code");
    };
    let r = request(
        addr,
        "POST",
        "/api/pair/confirm",
        other,
        None,
        &format!(r#"{{"pairing_id":"{pairing_id}","code":"{code}","want_token":true}}"#),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.headers.to_lowercase().contains("set-cookie"));
    let token = body_json(&r)["token"].as_str().unwrap().to_string();

    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "https://evil.example".parse().unwrap());
    req.headers_mut().insert(
        "Cookie",
        format!("__Host-ws_device={token}").parse().unwrap(),
    );
    match tokio_tungstenite::connect_async(req).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => assert_eq!(resp.status(), 403),
        other => panic!("expected 403, got {:?}", other.map(|_| ())),
    }

    // The token in the subprotocol list works from any origin.
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "https://other-pc.example:8443".parse().unwrap());
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        format!("web-stream, web-stream.auth.{token}")
            .parse()
            .unwrap(),
    );
    let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers().get("sec-websocket-protocol").unwrap(),
        "web-stream"
    );
    let session = events.sessions.recv().await.unwrap();
    assert_eq!(session.device_name, "iPhone");
    session
        .send(HostSignal::Welcome {
            ice_servers: vec![],
            host_id: None,
            features: vec!["no-media".into()],
        })
        .await;
    assert!(matches!(
        next_host_msg(&mut ws).await,
        HostSignal::Welcome { .. }
    ));

    // Session status and unpair take the bearer token.
    let status = bearer(addr, "GET", "/api/session", &token, "").await;
    assert_eq!(status.status, 200, "{}", status.body);
    let r = bearer(addr, "POST", "/api/unpair", &token, "{}").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        bearer(addr, "GET", "/api/session", &token, "").await.status,
        401
    );
}

async fn bearer(addr: SocketAddr, method: &str, path: &str, token: &str, body: &str) -> Http {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nOrigin: https://other-pc.example:8443\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    Http {
        status: head[9..12].parse().unwrap(),
        headers: head.to_string(),
        body: body.to_string(),
    }
}

/// What the host's UIs show after hearing everything queued, matching ends by name as they do.
fn hear(
    notices: &mut tokio::sync::mpsc::UnboundedReceiver<Notice>,
    connected: &mut Option<String>,
) {
    while let Ok(n) = notices.try_recv() {
        match n {
            Notice::SessionStarted { device_name } => *connected = Some(device_name),
            Notice::SessionEnded { device_name } if connected.as_ref() == Some(&device_name) => {
                *connected = None
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_browser_can_ask_for_a_session_without_media() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let cookie = pair(addr, Some(&origin), &handle, &mut events).await;

    for (query, no_media) in [("", false), ("?media=none", true), ("?media=all", false)] {
        let mut req = format!("ws://{addr}/ws{query}")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert("Origin", origin.parse().unwrap());
        req.headers_mut().insert("Cookie", cookie.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        // The page learns that the host knows the query before it has to answer an offer.
        assert_eq!(next_host_msg(&mut ws).await, welcome(dir.path()));
        let session = events.sessions.recv().await.unwrap();
        assert_eq!(session.no_media, no_media, "{query}");
    }
}

#[tokio::test]
async fn reconnecting_the_same_device_stays_connected() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tcp_router = router.clone();
    tokio::spawn(async move { axum::serve(listener, tcp_router).await.unwrap() });
    let (connect, accept) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move { axum::serve(Pipes(accept), router).await.unwrap() });
    let origin = format!("https://{addr}");
    let cookie = pair(addr, Some(&origin), &handle, &mut events).await;

    let (ours, theirs) = tokio::io::duplex(16);
    connect.send(theirs).await.unwrap();
    let mut req = "ws://a.example/ws".into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "https://a.example".parse().unwrap());
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    let (mut unread, _) = tokio_tungstenite::client_async(req, ours).await.unwrap();
    next_host_msg(&mut unread).await;
    let mut old = events.sessions.recv().await.unwrap();
    // The browser stops reading, so the old session's task stalls in a socket send and cannot
    // finish until that send times out, long after the new session has been announced.
    assert!(
        old.send(HostSignal::Offer {
            sdp: "x".repeat(1024),
        })
        .await
    );

    let mut ws = ws_connect(addr, &cookie).await.unwrap();
    next_host_msg(&mut ws).await;
    let _new = events.sessions.recv().await.unwrap();
    // `None` once the old task has returned, so all its notices are queued.
    let ended = tokio::time::timeout(Duration::from_secs(15), old.recv()).await;
    assert_eq!(ended, Ok(None));
    let mut connected = None;
    hear(&mut events.notices, &mut connected);
    assert_eq!(connected.as_deref(), Some("Test browser"));
}

#[tokio::test]
async fn every_way_a_session_ends_is_announced() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let origin = format!("https://{addr}");
    let cookie = pair(addr, Some(&origin), &handle, &mut events).await;
    while events.notices.try_recv().is_ok() {}
    let started = Some(Notice::SessionStarted {
        device_name: "Test browser".into(),
    });
    let ended = Some(Notice::SessionEnded {
        device_name: "Test browser".into(),
    });
    async fn next(events: &mut ws_signaling::SignalingEvents) -> Option<Notice> {
        tokio::time::timeout(Duration::from_secs(5), events.notices.recv())
            .await
            .expect("no notice")
    }

    let mut ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next(&mut events).await, started);
    ws.close(None).await.unwrap();
    assert_eq!(next(&mut events).await, ended);

    let _ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next(&mut events).await, started);
    handle.drop_session().await;
    assert_eq!(next(&mut events).await, ended);
    while events.sessions.try_recv().is_ok() {}

    // A hand-off closes the socket but not the session, which ends when the host lets go of it.
    let mut ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next(&mut events).await, started);
    let mut session = events.sessions.recv().await.unwrap();
    ws.send(Message::text(r#"{"type":"handoff"}"#))
        .await
        .unwrap();
    assert_eq!(session.recv().await, Some(SessionEvent::HandedOff));
    assert!(events.notices.try_recv().is_err());
    drop(session);
    assert_eq!(next(&mut events).await, ended);

    // The host takes no sessions, so its queue fills and the next one is refused after it has
    // replaced a live session: the old one's end is still announced and no new start.
    while events.sessions.try_recv().is_ok() {}
    let mut open = Vec::new();
    for i in 0..events.sessions.max_capacity() {
        open.push(ws_connect(addr, &cookie).await.unwrap());
        if i > 0 {
            assert_eq!(next(&mut events).await, ended);
        }
        assert_eq!(next(&mut events).await, started);
    }
    let mut refused = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next(&mut events).await, ended);
    // The socket closes once the refused session's task has returned.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(_)) = refused.next().await {}
    })
    .await
    .unwrap();
    assert!(events.notices.try_recv().is_err());

    events.sessions.recv().await.unwrap();
    let _ws = ws_connect(addr, &cookie).await.unwrap();
    assert_eq!(next(&mut events).await, started);
    handle.revoke_all().await.unwrap();
    assert_eq!(next(&mut events).await, ended);
    while events.sessions.try_recv().is_ok() {}

    // Revoking or unpairing forgets the device, so each case pairs afresh. A handed-off session
    // has no socket left to close, and its end is announced all the same.
    for hand_off in [false, true] {
        for unpair in [false, true] {
            let cookie = pair(addr, Some(&origin), &handle, &mut events).await;
            while events.notices.try_recv().is_ok() {}
            let mut ws = ws_connect(addr, &cookie).await.unwrap();
            assert_eq!(next(&mut events).await, started);
            let mut session = events.sessions.recv().await.unwrap();
            if hand_off {
                ws.send(Message::text(r#"{"type":"handoff"}"#))
                    .await
                    .unwrap();
                assert_eq!(session.recv().await, Some(SessionEvent::HandedOff));
                assert!(events.notices.try_recv().is_err());
            }
            if unpair {
                let r = request(
                    addr,
                    "POST",
                    "/api/unpair",
                    Some(&origin),
                    Some(&cookie),
                    "{}",
                )
                .await;
                assert_eq!(r.status, 200);
            } else {
                assert!(handle.revoke_device(&session.device_id).await.unwrap());
            }
            assert_eq!(next(&mut events).await, ended, "{hand_off} {unpair}");
        }
    }
}

/// Serves in-memory pipes with almost no buffer, so a client that stops reading stalls the
/// server's next send, whatever the OS would have buffered on a real socket.
struct Pipes(tokio::sync::mpsc::Receiver<DuplexStream>);

impl axum::serve::Listener for Pipes {
    type Io = DuplexStream;
    type Addr = ();

    async fn accept(&mut self) -> (DuplexStream, ()) {
        match self.0.recv().await {
            Some(pipe) => (pipe, ()),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_session_replaced_before_its_hand_over_never_reaches_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let config = SignalingConfig::new("127.0.0.1:0".parse().unwrap(), dir.path().to_path_buf());
    let (server, mut events) = SignalingServer::new(config).unwrap();
    let router = server.router();
    let handle = server.handle();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tcp_router = router.clone();
    tokio::spawn(async move { axum::serve(listener, tcp_router).await.unwrap() });
    let (connect, accept) = tokio::sync::mpsc::channel(2);
    tokio::spawn(async move { axum::serve(Pipes(accept), router).await.unwrap() });
    let origin = format!("https://{addr}");
    let cookie = pair(addr, Some(&origin), &handle, &mut events).await;
    while events.notices.try_recv().is_ok() {}
    let pipe = || async {
        let (ours, theirs) = tokio::io::duplex(16);
        connect.send(theirs).await.unwrap();
        ours
    };

    // A upgrades by hand, to read exactly one byte of the welcome: that proves A holds `current`
    // and is still sending.
    let mut a = pipe().await;
    let upgrade = format!(
        "GET /ws HTTP/1.1\r\nHost: a.example\r\nOrigin: https://a.example\r\nCookie: {cookie}\r\n\
         Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    a.write_all(upgrade.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        response.push(a.read_u8().await.unwrap());
    }
    let first = a.read_u8().await.unwrap();

    let mut req = "ws://b.example/ws".into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "https://b.example".parse().unwrap());
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    let (mut b, _) = tokio_tungstenite::client_async(req, pipe().await)
        .await
        .unwrap();
    next_host_msg(&mut b).await;
    let started = tokio::time::timeout(Duration::from_secs(5), events.notices.recv()).await;
    assert!(matches!(started, Ok(Some(Notice::SessionStarted { .. }))));

    // Now let A's welcome through, and read until its task has dropped the socket.
    let mut a = WebSocketStream::from_partially_read(a, vec![first], Role::Client, None).await;
    let mut heard = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(msg)) = a.next().await {
            if let Message::Text(t) = msg {
                heard.push(serde_json::from_str::<HostSignal>(&t).unwrap());
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        heard,
        [
            welcome(dir.path()),
            HostSignal::Bye {
                reason: ByeReason::Replaced
            }
        ]
    );

    let handed = events.sessions.try_recv().unwrap();
    assert_eq!(handed.host.as_deref(), Some("b.example"));
    assert!(
        events.sessions.try_recv().is_err(),
        "the replaced session reached the host"
    );
    assert!(events.notices.try_recv().is_err());
}
