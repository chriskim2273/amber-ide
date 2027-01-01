//! `amber web` end-to-end: HTTP auth surface + WebSocket terminal, against a
//! live private daemon (its own socket + state dir, never the user's).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use amber::daemon::{prepare_socket, Daemon};
use amber::manager::SessionManager;
use amber::transport;
use amber::watchers::Watchers;
use amber::web;
use amber_core::proto::{self, ControlMsg, Frame};

struct Fixture {
    dir: tempfile::TempDir,
    sock: std::path::PathBuf,
    addr: std::net::SocketAddr,
    token: String,
    manager: Arc<SessionManager>,
}

#[test]
fn quota_refresh_is_authenticated_same_origin_and_nonblocking() {
    let f = fixture();
    assert!(f.post("/api/usage", None, "").0.contains("401"));
    let cookie = f.login();
    let rejected = f.request(&format!(
        "POST /api/usage HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nOrigin: https://evil.invalid\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", f.addr, cookie));
    assert!(rejected.0.contains("403"));
    let began = Instant::now();
    let (status, _, body) = f.post("/api/usage", Some(&cookie), "");
    assert!(status.contains("200"), "{status}");
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["providers"], serde_json::json!([]));
}

/// Boot a private daemon + an `amber web` bound to an ephemeral port.
fn fixture() -> Fixture {
    fixture_with_gateway(false)
}

fn fixture_with_gateway(enabled: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    if enabled {
        let config = serde_json::json!({
            "host": "amber.example.test", "user": "owner", "key": "a".repeat(64),
        });
        amber::platform::write_user_private(
            &dir.path().join("web-gateway.json"),
            config.to_string().as_bytes(),
        ).unwrap();
    }
    let sock = dir.path().join("amberd.sock");
    let manager = Arc::new(SessionManager::new(dir.path()).unwrap());
    let watchers = Arc::new(Watchers::new());
    let listener = prepare_socket(&sock).unwrap();
    let daemon = Daemon::new(Arc::clone(&manager), Arc::clone(&watchers));
    std::thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    let token = web::load_or_create_token(dir.path(), true).unwrap();
    let tcp = web::bind(0).unwrap();
    let addr = tcp.local_addr().unwrap();
    let root = dir.path().to_path_buf();
    {
        let sock = sock.clone();
        let root = root.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let _ = web::serve(tcp, sock, root, token);
        });
    }
    Fixture { dir, sock, addr, token, manager }
}

impl Fixture {
    /// Send a raw request; return (status line, headers, body).
    fn request(&self, req: &str) -> (String, Vec<String>, String) {
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(s);
        let mut status = String::new();
        r.read_line(&mut status).unwrap();
        let mut headers = Vec::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let line = line.trim_end().to_string();
            if line.is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            headers.push(line);
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).unwrap();
        (status.trim_end().to_string(), headers, String::from_utf8_lossy(&body).into_owned())
    }

    /// Raw request with binary body bytes (clipboard-image uploads).
    fn request_binary(&self, head: &str, body: &[u8]) -> (String, String) {
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut r = BufReader::new(s);
        let mut status = String::new();
        r.read_line(&mut status).unwrap();
        let mut rest = String::new();
        let _ = r.read_to_string(&mut rest);
        (status.trim_end().to_string(), rest)
    }

    fn get(&self, path: &str, cookie: Option<&str>) -> (String, Vec<String>, String) {
        self.get_ex(path, cookie, "")
    }

    fn get_ex(&self, path: &str, cookie: Option<&str>, extra: &str) -> (String, Vec<String>, String) {
        let c = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
        let host = if extra.starts_with("Host:") {
            String::new()
        } else {
            format!("Host: {}\r\n", self.addr)
        };
        self.request(&format!(
            "GET {path} HTTP/1.1\r\n{host}{extra}{c}Connection: close\r\n\r\n"
        ))
    }

    fn post_auth(&self, token: &str) -> (String, Vec<String>, String) {
        self.request(&format!(
            "POST /api/auth HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token}",
            self.addr,
            token.len()
        ))
    }

    fn post(&self, path: &str, cookie: Option<&str>, body: &str) -> (String, Vec<String>, String) {
        let c = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
        self.request(&format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\n{c}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        ))
    }

    fn put(&self, path: &str, cookie: Option<&str>, body: &str) -> (String, Vec<String>, String) {
        let c = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
        self.request(&format!(
            "PUT {path} HTTP/1.1\r\nHost: {}\r\n{c}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        ))
    }

    /// Authenticate and return the `amber_web=<id>` cookie pair.
    fn login(&self) -> String {
        let (status, headers, _) = self.post_auth(&self.token);
        assert!(status.contains("204"), "auth failed: {status}");
        headers
            .iter()
            .find_map(|h| {
                let v = h.strip_prefix("Set-Cookie: ")?;
                Some(v.split(';').next().unwrap().to_string())
            })
            .expect("no Set-Cookie")
    }

    /// Create a session on the private daemon and return its name.
    fn create_session(&self) -> String {
        self.create_named("amber-1-1-0-web")
    }

    fn create_named(&self, name: &str) -> String {
        let name = name.to_string();
        let mut s = transport::connect(&self.sock).unwrap();
        s.write_all(&proto::encode(&Frame::Control(ControlMsg::Create {
            name: name.clone(),
            cwd: self.dir.path().to_string_lossy().into_owned(),
            kind: "shell".into(),
            title: None,
        })))
        .unwrap();
        let mut dec = proto::Decoder::new();
        let mut buf = [0u8; 8192];
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(Frame::Control(ControlMsg::Created { .. })) = dec.next_frame().unwrap() {
                return name;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for Created");
            let n = s.read_with_timeout(&mut buf, remaining).unwrap();
            assert!(n > 0);
            dec.feed(&buf[..n]);
        }
    }
}

fn wait_until(bound: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + bound;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn malformed_or_oversized_sidecar_polling_keeps_the_mosaic_on_its_fallback() {
    let f = fixture();
    let cookie = f.login();
    f.create_session();
    assert!(wait_until(Duration::from_secs(3), || {
        let (_, _, body) = f.get("/api/sessions", Some(&cookie));
        body.contains("amber-1-1-0-web")
    }));

    let path = f.dir.path().join("ui-layout.json");
    std::fs::write(
        &path,
        r#"{"version":1,"workspaces":{"1":{"tabs":{"1":{"label":"poll-probe","tree":{"kind":"leaf","paneId":"amber-1-1-0-web"}}}}}}"#,
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        let (_, _, body) = f.get("/api/sessions", Some(&cookie));
        body.contains("poll-probe")
    }));

    std::fs::write(
        &path,
        vec![b'x'; amber::layout_file::LAYOUT_FILE_MAX_BYTES as usize + 1],
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        let (status, _, body) = f.get("/api/sessions", Some(&cookie));
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        status.contains("200") && !body.contains("poll-probe") && payload["layout"].is_object()
    }));

    // A bounded but malformed file is the other expensive failure mode: it
    // must still resolve to the same empty/default sidecar, never to null or
    // an unbounded parser-owned object graph.
    std::fs::write(&path, vec![b'{'; 2 * 1024 * 1024]).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        let (_, _, body) = f.get("/api/sessions", Some(&cookie));
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        !body.contains("poll-probe") && payload["layout"].is_object()
    }));
}

#[test]
fn unauthenticated_data_routes_and_ws_are_refused() {
    let f = fixture();
    let (status, _, _) = f.get("/api/sessions", None);
    assert!(status.contains("401"), "expected 401, got {status}");
    let (status, _, _) = f.get("/api/sessions", Some("amber_web=forged"));
    assert!(status.contains("401"), "forged cookie accepted: {status}");
    // /api/bootstrap (homeDir for the real-renderer web build) is gated the
    // same way as /api/sessions — the token now reaches a much larger API
    // (spec §5), and this is the one new route this pass added.
    let (status, _, _) = f.get("/api/bootstrap", None);
    assert!(status.contains("401"), "bootstrap leaked without a cookie: {status}");
    let (status, _, _) = f.get("/api/bootstrap", Some("amber_web=forged"));
    assert!(status.contains("401"), "bootstrap accepted a forged cookie: {status}");
    // The WebSocket upgrade is gated the same way (no cookie -> no 101).
    let (status, _, _) = f.request(&format!(
        "GET /ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        f.addr
    ));
    assert!(status.contains("401"), "unauthenticated upgrade accepted: {status}");
}

#[test]
fn gateway_sign_in_is_owner_bound_and_needs_no_browser_link() {
    let headers = format!(
        "Host: amber.example.test\r\nX-Forwarded-Host: amber.example.test\r\n\
         X-Forwarded-Proto: https\r\nRemote-User: owner\r\nX-Amber-Gateway-Key: {}\r\n",
        "a".repeat(64)
    );
    let get = |f: &Fixture, path: &str, fields: &str| {
        f.request(&format!("GET {path} HTTP/1.1\r\n{fields}Connection: close\r\n\r\n")).0
    };
    assert!(get(&fixture(), "/api/bootstrap", &headers).contains("401"));
    let f = fixture_with_gateway(true);
    for path in ["/api/bootstrap", "/api/sessions"] {
        assert!(get(&f, path, &headers).contains("200"));
    }
    let upgrade = format!(
        "{headers}Origin: https://amber.example.test\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
    );
    assert!(get(&f, "/ws", &upgrade).contains("101"));
    assert!(get(&f, "/ws", &upgrade.replace("https://amber", "https://other")).contains("403"));
    let cookie = f.login();
    for invalid in [
        headers.replace("owner", "other"),
        headers.replace("Remote-User: owner\r\n", ""),
        headers.replace("https", "http"),
        headers.replace("amber.example.test", "other.example.test"),
        headers.replace(&"a".repeat(64), &"b".repeat(64)),
        headers.replace(&format!("X-Amber-Gateway-Key: {}\r\n", "a".repeat(64)), ""),
        format!("{headers}Remote-User: other\r\n"),
    ] {
        // Old browser state cannot grant a different account access.
        let fields = format!("{invalid}Cookie: {cookie}\r\n");
        assert!(get(&f, "/api/sessions", &fields).contains("401"));
        assert!(get(&f, "/ws", &fields).contains("401"));
    }
    let (status, response, _) = f.request(&format!(
        "POST /api/auth HTTP/1.1\r\n{headers}Content-Length: 3\r\n\r\nold"
    ));
    assert!(status.contains("204"));
    assert!(!response.iter().any(|h| h.starts_with("Set-Cookie:")));
    assert!(f.get_ex("/api/sessions", None, SERVE_HOP).0.contains("200"));
    assert!(f.get("/api/sessions", None).0.contains("401"));
}

const SERVE_HOP: &str = "Host: teapot-dev.tail3d57b4.ts.net\r\n\
X-Forwarded-Proto: https\r\n\
X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
Tailscale-User-Login: alice@github\r\n";

#[test]
fn tailscale_serve_identity_skips_the_fragment_token() {
    let f = fixture();
    let (status, _, body) = f.get_ex("/api/sessions", None, SERVE_HOP);
    assert!(status.contains("200"), "Serve hop should be logged in: {status} {body}");
    assert!(body.contains("sessions"), "{body}");

    let (status, _, _) = f.get_ex("/api/bootstrap", None, SERVE_HOP);
    assert!(status.contains("200"), "bootstrap over Serve: {status}");

    let (status, _, _) = f.request(&format!(
        "GET /ws HTTP/1.1\r\n{SERVE_HOP}Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    ));
    assert!(status.contains("101"), "Serve hop WS upgrade refused: {status}");
}

#[test]
fn funnel_and_spoofed_serve_headers_still_need_the_token() {
    let f = fixture();
    // Funnel: HTTPS + ts.net host, no identity header.
    let (status, _, _) = f.get_ex(
        "/api/sessions",
        None,
        "Host: teapot-dev.tail3d57b4.ts.net\r\n\
         X-Forwarded-Proto: https\r\nX-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n",
    );
    assert!(status.contains("401"), "Funnel must not skip the token: {status}");

    // Identity header but not HTTPS (LAN / http).
    let (status, _, _) = f.get_ex(
        "/api/sessions",
        None,
        "Host: teapot-dev.tail3d57b4.ts.net\r\n\
         X-Forwarded-Proto: http\r\nX-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
         Tailscale-User-Login: alice@github\r\n",
    );
    assert!(status.contains("401"), "http forwarded proto accepted: {status}");

    // Identity header but host is not a tailnet MagicDNS name.
    let (status, _, _) = f.get_ex(
        "/api/sessions",
        None,
        "Host: teapot-dev.tail3d57b4.ts.net\r\n\
         X-Forwarded-Proto: https\r\nX-Forwarded-Host: evil.example\r\n\
         Tailscale-User-Login: alice@github\r\n",
    );
    assert!(status.contains("401"), "non-ts.net host accepted: {status}");
}

/// A web page whose name points at 127.0.0.1 reaches this server as its own
/// origin: it may send any header except `Host`.
#[test]
fn a_rebound_web_page_cannot_pass_as_a_serve_hop() {
    let f = fixture();
    let forged = SERVE_HOP.replacen("Host: teapot-dev.tail3d57b4.ts.net", "Host: evil.example:7717", 1);
    for path in ["/api/sessions", "/api/bootstrap", "/api/router/slots", "/api/usage"] {
        let (status, _, _) = f.get_ex(path, None, &forged);
        assert!(status.contains("401"), "{path} open to a forged Serve hop: {status}");
    }
    let (status, _, _) = f.request(&format!(
        "GET /ws HTTP/1.1\r\n{forged}Origin: http://evil.example:7717\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    ));
    assert!(!status.contains("101"), "WebSocket open to a forged Serve hop: {status}");
}

/// The LAN proxy drops these headers by name. U+0085 is not a space to it, but
/// was one to us.
#[test]
fn a_serve_hop_with_disguised_names_is_refused() {
    let f = fixture();
    for space in ["\u{85}", "\u{3000}"] {
        let disguised = SERVE_HOP
            .replace("X-Forwarded", &format!("{space}X-Forwarded"))
            .replace("Tailscale", &format!("{space}Tailscale"));
        let (status, _, _) = f.get_ex("/api/sessions", None, &disguised);
        assert!(!status.contains("200"), "disguised names accepted: {status}");
    }
}

#[test]
fn static_assets_are_public_so_the_page_can_exchange_its_token() {
    // The QR carries the token in the URL FRAGMENT, which the browser never
    // sends; only JS on the served page can read it and POST it. So the page
    // and its assets must load without a cookie (they hold no secrets).
    let f = fixture();
    for path in [
        "/",
        "/app.js",
        "/style.css",
        "/xterm.js",
        "/xterm-unicode-graphemes.js",
        "/xterm.css",
    ] {
        let (status, _, _) = f.get(path, None);
        assert!(status.contains("200"), "{path} -> {status}");
    }
    let (status, _, _) = f.get("/nope", None);
    assert!(status.contains("404"), "{status}");
}

#[test]
fn legacy_web_installs_unicode_graphemes_before_rendering() {
    let f = fixture();
    let (_, _, index) = f.get("/", None);
    let xterm = index.find("/xterm.js").expect("xterm script");
    let unicode = index
        .find("/xterm-unicode-graphemes.js")
        .expect("unicode grapheme script");
    let app = index.find("/app.js").expect("app script");
    assert!(
        xterm < unicode && unicode < app,
        "scripts loaded out of order"
    );

    let (_, _, app_js) = f.get("/app.js", None);
    assert!(app_js.contains("allowProposedApi: true"));
    assert!(app_js.contains("new window.UnicodeGraphemesAddon.UnicodeGraphemesAddon()"));
}

#[test]
fn bootstrap_carries_a_non_empty_home_behind_the_cookie() {
    let f = fixture();
    let cookie = f.login();
    let (status, _, body) = f.get("/api/bootstrap", Some(&cookie));
    assert!(status.contains("200"), "{status}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let home = v["home"].as_str().unwrap_or("");
    // A boot-managed `amber web` can start with a minimal/empty env (the
    // 2026-07-29 display-env lesson: this repo has been bitten by exactly
    // this class of gap before). `main.tsx`'s `homeDir` fallback is `?? '/'`,
    // which does NOT rescue an empty string (only null/undefined) — so an
    // empty `home` here would silently become `cwd: ""` and every `+ Pane`
    // would 404 out of `map_browser_msg`'s `Path::new(cwd).is_dir()` gate
    // with no visible error (the "wrong shape looks like a dead button"
    // failure this whole task exists to avoid).
    assert!(!home.is_empty(), "bootstrap must never serve an empty home: {body}");
}

#[test]
fn bad_token_is_refused_then_throttled() {
    let f = fixture();
    let (status, _, _) = f.post_auth("wrong-token");
    assert!(status.contains("401"), "bad token accepted: {status}");
    // Brute force is throttled: after the bounded number of failures the
    // endpoint stops answering attempts at all.
    let mut saw_429 = false;
    for _ in 0..web::AUTH_MAX_FAILS + 2 {
        let (status, _, _) = f.post_auth("wrong-token");
        if status.contains("429") {
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "failed auth attempts are not throttled");
    // Even the RIGHT token is refused while throttled (no bypass).
    let (status, _, _) = f.post_auth(&f.token);
    assert!(status.contains("429"), "throttle bypassed by a good token: {status}");
}

#[test]
fn good_token_yields_a_cookie_that_lists_daemon_sessions_with_real_geometry() {
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();
    assert!(cookie.starts_with("amber_web="), "{cookie}");

    let mut body = String::new();
    let listed = wait_until(Duration::from_secs(10), || {
        let (status, _, b) = f.get("/api/sessions", Some(&cookie));
        body = b;
        status.contains("200") && body.contains(&name)
    });
    assert!(listed, "session {name} never listed: {body}");
    assert!(body.contains("\"kind\":\"shell\""), "{body}");
    assert!(body.contains("\"alive\":true"), "{body}");

    // The phone renders AT the pty's real geometry and never resizes it
    // (spec §4), so the listing must report the live winsize, not a guess.
    let geometry = |body: &str| -> (u64, u64) {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let s = &v["sessions"].as_array().unwrap()[0];
        (s["cols"].as_u64().unwrap(), s["rows"].as_u64().unwrap())
    };
    let (cols, rows) = geometry(&body);
    assert!(cols > 0 && rows > 0, "no pty geometry reported: {body}");

    // ...and it must TRACK a daemon-side resize (the desktop app moving a
    // divider), not report a stale snapshot.
    let mut s = transport::connect(&f.sock).unwrap();
    s.write_all(&proto::encode(&Frame::Control(ControlMsg::Resize {
        name: name.clone(),
        cols: cols as u16 + 17,
        rows: rows as u16 + 3,
    })))
    .unwrap();
    let tracked = wait_until(Duration::from_secs(10), || {
        let (_, _, b) = f.get("/api/sessions", Some(&cookie));
        b.contains(&name) && geometry(&b) == (cols + 17, rows + 3)
    });
    let (_, _, after) = f.get("/api/sessions", Some(&cookie));
    assert!(tracked, "geometry did not track resize: before=({cols},{rows}) after={after}");
}

#[test]
fn websocket_open_and_input_reach_the_pty_and_output_comes_back() {
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();
    // Wait for the hub to learn the session before opening it.
    assert!(
        wait_until(Duration::from_secs(10), || {
            f.get("/api/sessions", Some(&cookie)).2.contains(&name)
        }),
        "hub never saw the session"
    );

    let stream = TcpStream::connect(f.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let uri: tungstenite::http::Uri = format!("ws://{}/ws", f.addr).parse().unwrap();
    let req = tungstenite::ClientRequestBuilder::new(uri).with_header("Cookie", cookie);
    let (mut ws, _) = tungstenite::client::client(req, stream).unwrap();

    // Control is JSON text; terminal bytes are raw binary frames.
    ws.send(tungstenite::Message::Text(
        format!(r#"{{"t":"open","name":"{name}"}}"#).into(),
    ))
    .unwrap();
    #[cfg(windows)]
    let command = b"echo amber-web-marker\r\n";
    #[cfg(not(windows))]
    let command = b"echo amber-web-marker\n";
    ws.send(tungstenite::Message::Binary(command.to_vec().into()))
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    let mut got_sessions_json = false;
    while Instant::now() < deadline {
        match ws.read() {
            Ok(tungstenite::Message::Binary(b)) => {
                seen.extend_from_slice(&b);
                if String::from_utf8_lossy(&seen).contains("amber-web-marker") {
                    break;
                }
            }
            Ok(tungstenite::Message::Text(t)) => {
                if t.contains("\"t\":\"sessions\"") && t.contains(name.as_str()) {
                    got_sessions_json = true;
                    assert!(t.contains("\"cols\":"), "sessions push lacks geometry: {t}");
                }
            }
            Ok(_) => {}
            Err(e) => panic!("websocket read failed: {e}"),
        }
    }
    let text = String::from_utf8_lossy(&seen).into_owned();
    assert!(got_sessions_json, "no sessions push on the websocket");
    assert!(text.contains("amber-web-marker"), "pty output never returned: {text:?}");
}

#[test]
fn websocket_focus_refreshes_a_live_session() {
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();
    assert!(wait_until(Duration::from_secs(10), || {
        f.get("/api/sessions", Some(&cookie)).2.contains(&name)
    }));
    let session = f.manager.session(&name).unwrap();
    let before = session.last_used_ms();
    std::thread::sleep(Duration::from_millis(2));

    let mut ws = ws_connect(&f, &cookie);
    ws.send(tungstenite::Message::Text(
        format!(r#"{{"t":"focus","name":"{name}"}}"#).into(),
    ))
    .unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || session.last_used_ms() > before),
        "browser focus never refreshed the live session"
    );
}

#[test]
fn token_file_is_private_and_stable_until_regenerated() {
    let dir = tempfile::tempdir().unwrap();
    let a = web::load_or_create_token(dir.path(), false).unwrap();
    let b = web::load_or_create_token(dir.path(), false).unwrap();
    assert_eq!(a, b, "token must persist across runs");
    assert!(a.len() >= 40, "token too short: {a}");
    let path = dir.path().join("web-token");
    assert!(amber::platform::is_user_private(&path).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
    let c = web::load_or_create_token(dir.path(), true).unwrap();
    assert_ne!(a, c, "--new-token must rotate the token");
}

#[cfg(windows)]
#[test]
fn concurrent_token_creation_returns_the_single_established_token() {
    use std::sync::{Arc, Barrier};

    let dir = tempfile::tempdir().unwrap();
    let root = Arc::new(dir.path().to_path_buf());
    let start = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let root = Arc::clone(&root);
        let start = Arc::clone(&start);
        workers.push(std::thread::spawn(move || {
            start.wait();
            web::load_or_create_token(&root, false).unwrap()
        }));
    }
    let first = workers.pop().unwrap().join().unwrap();
    let second = workers.pop().unwrap().join().unwrap();
    assert_eq!(first, second, "a loser must load, never overwrite, the winner token");
    assert_eq!(web::load_or_create_token(&root, false).unwrap(), first);
}

#[test]
fn sessions_response_carries_the_mosaic_and_the_slot() {
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();

    std::fs::write(
        f.dir.path().join("ui-layout.json"),
        format!(
            r#"{{"version":1,"activeWorkspace":1,"workspaces":{{"1":{{"activeTab":1,"label":"main","tabs":{{
               "1":{{"label":"api","tree":{{"kind":"split","dir":"h","ratio":0.7,
                 "a":{{"kind":"leaf","paneId":"{name}"}},
                 "b":{{"kind":"leaf","paneId":"editor-1-1-1-zz"}}}}}}}}}}}}}}"#
        ),
    )
    .unwrap();

    let mut body = String::new();
    let ok = wait_until(Duration::from_secs(10), || {
        let (status, _, b) = f.get("/api/sessions", Some(&cookie));
        body = b;
        if !status.contains("200") {
            return false;
        }
        let v: serde_json::Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => return false,
        };
        // "kind"=="leaf" alone is also produced by the transient fallback
        // render (the sidecar not loaded yet, session appended as a bare
        // leaf) — checking the label too, which only the real sidecar
        // carries, is what actually proves the mosaic loaded and pruned.
        v["layout"]["workspaces"][0]["label"] == "main"
            && v["layout"]["workspaces"][0]["tabs"][0]["tree"]["kind"] == "leaf"
    });
    assert!(ok, "mosaic never appeared / editor leaf never pruned: {body}");

    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["sessions"].is_array(), "{body}");
    assert_eq!(v["layout"]["workspaces"][0]["tabs"][0]["tree"]["paneId"], name.as_str());
    assert_eq!(v["layout"]["workspaces"][0]["label"], "main");
    assert_eq!(v["layout"]["workspaces"][0]["tabs"][0]["label"], "api");
    assert!(
        v["sessions"][0]["slot"].as_u64().is_some(),
        "sessions listing has no slot: {body}"
    );
}

#[test]
fn a_sidecar_only_change_still_reaches_the_browser() {
    let f = fixture();
    let a = f.create_named("amber-1-1-0-aa");
    let b = f.create_named("amber-1-1-1-bb");
    let cookie = f.login();
    let write_layout = |ratio: &str| {
        std::fs::write(
            f.dir.path().join("ui-layout.json"),
            format!(
                r#"{{"version":1,"activeWorkspace":1,"workspaces":{{"1":{{"activeTab":1,"tabs":{{
                   "1":{{"tree":{{"kind":"split","dir":"h","ratio":{ratio},
                     "a":{{"kind":"leaf","paneId":"{a}"}},
                     "b":{{"kind":"leaf","paneId":"{b}"}}}}}}}}}}}}}}"#
            ),
        )
        .unwrap();
    };
    let served_ratio = |body: &str| -> Option<f64> {
        let v: serde_json::Value = serde_json::from_str(body).ok()?;
        v["layout"]["workspaces"][0]["tabs"][0]["tree"]["ratio"].as_f64()
    };

    write_layout("0.3");
    assert!(
        wait_until(Duration::from_secs(10), || {
            served_ratio(&f.get("/api/sessions", Some(&cookie)).2)
                .is_some_and(|r| (r - 0.3).abs() < 1e-6)
        }),
        "first layout never served"
    );

    let stream = TcpStream::connect(f.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let uri: tungstenite::http::Uri = format!("ws://{}/ws", f.addr).parse().unwrap();
    let req = tungstenite::ClientRequestBuilder::new(uri).with_header("Cookie", cookie.clone());
    let (mut ws, _) = tungstenite::client::client(req, stream).unwrap();

    write_layout("0.8");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut saw = false;
    while Instant::now() < deadline && !saw {
        if let Ok(tungstenite::Message::Text(t)) = ws.read() {
            if t.contains("\"t\":\"sessions\"") {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v["layout"]["workspaces"][0]["tabs"][0]["tree"]["ratio"]
                    .as_f64()
                    .is_some_and(|r| (r - 0.8).abs() < 1e-6)
                {
                    saw = true;
                }
            }
        }
    }
    assert!(saw, "a sidecar-only change never pushed to the browser");
}

#[test]
fn the_mosaic_is_behind_the_cookie_boundary() {
    let f = fixture();
    let (status, _, body) = f.get("/api/sessions", None);
    assert!(status.contains("401"), "{status}");
    assert!(!body.contains("layout"), "layout leaked to an unauthenticated caller: {body}");
    let (status, _, body) = f.get("/api/sessions", Some("amber_web=forged"));
    assert!(status.contains("401"), "{status}");
    assert!(!body.contains("layout"), "layout leaked to a forged cookie: {body}");
}

/// Open a `/ws` connection with `cookie` already attached (the WebSocket
/// upgrade requires the auth cookie, same as every other data route).
fn ws_connect(f: &Fixture, cookie: &str) -> tungstenite::WebSocket<TcpStream> {
    let stream = TcpStream::connect(f.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let uri: tungstenite::http::Uri = format!("ws://{}/ws", f.addr).parse().unwrap();
    let req = tungstenite::ClientRequestBuilder::new(uri).with_header("Cookie", cookie.to_string());
    tungstenite::client::client(req, stream).unwrap().0
}

#[test]
fn a_valid_browser_resize_reaches_the_pty_within_bounds() {
    // 2026-08-01 decision: the browser may now resize its own pty (reversing
    // the earlier "never resize" rule) — validated at `map_browser_msg`.
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();
    assert!(
        wait_until(Duration::from_secs(10), || {
            f.get("/api/sessions", Some(&cookie)).2.contains(&name)
        }),
        "hub never saw the session"
    );
    let before: serde_json::Value =
        serde_json::from_str(&f.get("/api/sessions", Some(&cookie)).2).unwrap();
    let (cols, rows) = (
        before["sessions"][0]["cols"].as_u64().unwrap(),
        before["sessions"][0]["rows"].as_u64().unwrap(),
    );
    let (new_cols, new_rows) = (cols + 17, rows + 3);

    let mut ws = ws_connect(&f, &cookie);
    ws.send(tungstenite::Message::Text(
        format!(r#"{{"t":"resize","name":"{name}","cols":{new_cols},"rows":{new_rows}}}"#).into(),
    ))
    .unwrap();

    let resized = wait_until(Duration::from_secs(10), || {
        let (_, _, b) = f.get("/api/sessions", Some(&cookie));
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        v["sessions"][0]["cols"].as_u64() == Some(new_cols)
            && v["sessions"][0]["rows"].as_u64() == Some(new_rows)
    });
    assert!(resized, "a valid in-bounds browser resize never reached the pty");
    let after: serde_json::Value =
        serde_json::from_str(&f.get("/api/sessions", Some(&cookie)).2).unwrap();
    assert_eq!(after["sessions"][0]["alive"], true, "session died");
}

#[test]
fn an_out_of_bounds_browser_resize_is_rejected() {
    // A browser window crushed to nothing must not be able to shrink the pty
    // to something degenerate (1x1 SIGWINCHes every full-screen program into
    // repainting garbage, and corrupts the desktop's layout on return).
    let f = fixture();
    let name = f.create_session();
    let cookie = f.login();
    assert!(
        wait_until(Duration::from_secs(10), || {
            f.get("/api/sessions", Some(&cookie)).2.contains(&name)
        }),
        "hub never saw the session"
    );
    let before: serde_json::Value =
        serde_json::from_str(&f.get("/api/sessions", Some(&cookie)).2).unwrap();
    let (cols, rows) = (
        before["sessions"][0]["cols"].as_u64().unwrap(),
        before["sessions"][0]["rows"].as_u64().unwrap(),
    );

    let mut ws = ws_connect(&f, &cookie);
    ws.send(tungstenite::Message::Text(
        format!(r#"{{"t":"resize","name":"{name}","cols":1,"rows":1}}"#).into(),
    ))
    .unwrap();
    // Give the server more than a poll tick to act on it if it were going to.
    std::thread::sleep(Duration::from_secs(3));

    let after: serde_json::Value =
        serde_json::from_str(&f.get("/api/sessions", Some(&cookie)).2).unwrap();
    assert_eq!(after["sessions"][0]["cols"].as_u64().unwrap(), cols, "pty was resized out of bounds");
    assert_eq!(after["sessions"][0]["rows"].as_u64().unwrap(), rows, "pty was resized out of bounds");
    assert_eq!(after["sessions"][0]["alive"], true, "session died");
}

// ---- layout CAS (spec 2026-08-01 §6) ---------------------------------------

#[test]
fn layout_routes_are_behind_the_same_cookie_boundary_as_sessions() {
    let f = fixture();
    let (status, _, _) = f.get("/api/layout", None);
    assert!(status.contains("401"), "{status}");
    let (status, _, _) = f.get("/api/layout", Some("amber_web=forged"));
    assert!(status.contains("401"), "{status}");
    let (status, _, _) = f.post("/api/layout", None, r#"{"text":"{}","version":null}"#);
    assert!(status.contains("401"), "{status}");
}

#[test]
fn layout_load_reports_null_then_a_real_version_after_a_save() {
    let f = fixture();
    let cookie = f.login();
    let (status, _, body) = f.get("/api/layout", Some(&cookie));
    assert!(status.contains("200"), "{status}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["text"].is_null(), "expected no sidecar yet: {body}");
    assert!(v["version"].is_null(), "{body}");

    let (status, _, body) = f.post("/api/layout", Some(&cookie), r#"{"text":"{\"v\":1}","version":null}"#);
    assert!(status.contains("200"), "{status}: {body}");
    let saved: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["version"], "{\"v\":1}");

    let (_, _, body) = f.get("/api/layout", Some(&cookie));
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["text"], "{\"v\":1}");
    assert_eq!(v["version"], "{\"v\":1}");
}

#[test]
fn layout_save_rejects_a_stale_version_and_returns_409_with_fresh_content() {
    let f = fixture();
    let cookie = f.login();
    f.post("/api/layout", Some(&cookie), r#"{"text":"v1","version":null}"#);
    // Still claims the file didn't exist — stale relative to the write above.
    let (status, _, body) = f.post("/api/layout", Some(&cookie), r#"{"text":"stale","version":null}"#);
    assert!(status.contains("409"), "{status}: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["conflict"], true);
    assert_eq!(v["text"], "v1");
    assert_eq!(v["version"], "v1");
}

/// The genuine interleaving over HTTP: two independent GETs of the same
/// version, then a write from each — the second (now stale) must be
/// rejected without clobbering the first writer's content, exactly the
/// desktop-vs-browser race spec §6 exists to fix.
#[test]
fn a_stale_http_writer_is_rejected_after_a_concurrent_write_lands() {
    let f = fixture();
    let cookie = f.login();
    f.post("/api/layout", Some(&cookie), r#"{"text":"v0","version":null}"#);

    let (_, _, body_a) = f.get("/api/layout", Some(&cookie));
    let (_, _, body_b) = f.get("/api/layout", Some(&cookie));
    assert_eq!(body_a, body_b, "two independent reads of the same state must agree");
    let version_a: serde_json::Value = serde_json::from_str(&body_a).unwrap();
    let version_b: serde_json::Value = serde_json::from_str(&body_b).unwrap();

    let (status_b, _, resp_b) = f.post(
        "/api/layout",
        Some(&cookie),
        &format!(r#"{{"text":"v1-from-b","version":{}}}"#, version_b["version"]),
    );
    assert!(status_b.contains("200"), "b's write should succeed: {resp_b}");

    // A's version is now stale — the file moved out from under it.
    let (status_a, _, resp_a) = f.post(
        "/api/layout",
        Some(&cookie),
        &format!(r#"{{"text":"v1-from-a","version":{}}}"#, version_a["version"]),
    );
    assert!(status_a.contains("409"), "a's stale write should be rejected: {resp_a}");
    let v: serde_json::Value = serde_json::from_str(&resp_a).unwrap();
    assert_eq!(v["text"], "v1-from-b", "conflict must report what's really on disk");

    // B's write must be the one that landed — A's content must never appear.
    let (_, _, body) = f.get("/api/layout", Some(&cookie));
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["text"], "v1-from-b");
}

#[test]
fn create_and_kill_from_the_browser_reach_the_daemon() {
    let f = fixture();
    let existing = f.create_session();
    let cookie = f.login();
    assert!(
        wait_until(Duration::from_secs(10), || {
            f.get("/api/sessions", Some(&cookie)).2.contains(&existing)
        }),
        "hub never saw the session"
    );

    let stream = TcpStream::connect(f.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let uri: tungstenite::http::Uri = format!("ws://{}/ws", f.addr).parse().unwrap();
    let req = tungstenite::ClientRequestBuilder::new(uri).with_header("Cookie", cookie.clone());
    let (mut ws, _) = tungstenite::client::client(req, stream).unwrap();

    let made = "amber-1-1-9-webmade";
    let cwd = f.dir.path().to_string_lossy().into_owned();
    ws.send(tungstenite::Message::Text(
        serde_json::json!({
            "t": "create",
            "name": made,
            "cwd": cwd,
            "kind": "shell",
        })
        .to_string()
        .into(),
    ))
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || {
            f.get("/api/sessions", Some(&cookie)).2.contains(made)
        }),
        "browser Create never reached the daemon"
    );

    ws.send(tungstenite::Message::Text(
        format!(r#"{{"t":"kill","name":"{made}"}}"#).into(),
    ))
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || {
            let body = f.get("/api/sessions", Some(&cookie)).2;
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            v["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["name"] != made || s["alive"] == false)
        }),
        "browser Kill never reached the daemon"
    );
}

fn assert_router_unauth(f: &Fixture, method: &str, path: &str, body: &str) {
    let (status, _, response) = match method {
        "GET" => f.get(path, None),
        "POST" => f.post(path, None, body),
        "PUT" => f.put(path, None, body),
        other => panic!("unsupported {other}"),
    };
    assert!(status.contains("401"), "{method} {path} no cookie: {status}");
    assert!(
        !response.to_ascii_lowercase().contains("api_key"),
        "{method} {path} leaked a key without a cookie: {response}"
    );

    let (status, _, response) = match method {
        "GET" => f.get(path, Some("amber_web=forged")),
        "POST" => f.post(path, Some("amber_web=forged"), body),
        "PUT" => f.put(path, Some("amber_web=forged"), body),
        other => panic!("unsupported {other}"),
    };
    assert!(status.contains("401"), "{method} {path} forged cookie: {status}");
    assert!(
        !response.to_ascii_lowercase().contains("api_key"),
        "{method} {path} leaked a key to a forged cookie: {response}"
    );
}

#[test]
fn router_control_is_behind_the_cookie_boundary() {
    let f = fixture();
    assert_router_unauth(&f, "GET", "/api/router/status", "");
    assert_router_unauth(&f, "GET", "/api/router/slots", "");
    assert_router_unauth(&f, "GET", "/api/router/key?name=alpha", "");
    assert_router_unauth(&f, "GET", "/api/router/log", "");
    assert_router_unauth(&f, "POST", "/api/router/action", r#"{"action":"start"}"#);
    assert_router_unauth(&f, "PUT", "/api/router/slots", r#"{"slots":[]}"#);
}

#[test]
fn browser_host_proxy_is_behind_the_cookie_boundary_and_leaks_no_token() {
    let f = fixture();
    for (method, path, body) in [
        ("POST", "/api/browser/command", r#"{"type":"open"}"#),
        ("POST", "/api/browser/context", r#"{"workspace":1,"tab":1,"collapsed":true}"#),
        ("POST", "/api/browser/recovery", r#"{"action":"list"}"#),
        ("GET", "/api/browser/snapshot", ""),
        ("GET", "/api/browser/frame?id=browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", ""),
        ("POST", "/api/browser/import", r#"{"mode":"new","text":"{}"}"#),
    ] {
        assert_router_unauth(&f, method, path, body);
    }
    let cookie = f.login();
    let (status, _, body) = f.post("/api/browser/command", Some(&cookie), r#"{"type":"open"}"#);
    assert!(
        status.contains("503") || status.contains("502") || status.contains("200"),
        "authenticated command must not 401: {status} {body}"
    );
    assert!(!body.contains(&f.token), "browser proxy leaked the web token: {body}");
    assert!(!body.to_ascii_lowercase().contains("browser-host-token"), "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::json!({}));
    assert!(parsed.get("token").is_none(), "{body}");
}

#[test]
fn router_status_is_managed_and_carries_no_secrets() {
    let f = fixture();
    let cookie = f.login();
    let (status, _, body) = f.get("/api/router/status", Some(&cookie));
    assert!(status.contains("200"), "{status} {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{body}"));
    assert_eq!(v["managed"], true, "{body}");
    assert_eq!(v["port"], 7719, "{body}");
    assert_eq!(v["url"], "http://127.0.0.1:7719/v1", "{body}");
    assert_eq!(v["has_token"], false, "status must not mint a token: {body}");
    assert!(v.get("token").is_none(), "status leaked a token field: {body}");
    assert!(!body.contains(&f.token), "status echoed the web token: {body}");
    assert!(
        !body.to_ascii_lowercase().contains("api_key"),
        "status leaked a provider key: {body}"
    );
}

#[test]
fn router_unknown_action_is_rejected_without_touching_systemd() {
    let f = fixture();
    let cookie = f.login();
    let (status, _, body) = f.post(
        "/api/router/action",
        Some(&cookie),
        r#"{"action":"snapshot"}"#,
    );
    assert!(status.contains("400"), "{status} {body}");
    assert!(
        body.contains("unknown action") || body.contains("snapshot"),
        "{body}"
    );
}

#[test]
fn router_key_reveal_requires_a_real_slot_name() {
    let f = fixture();
    let cookie = f.login();
    let (status, _, body) = f.get("/api/router/key?name=../router-token", Some(&cookie));
    assert!(
        status.contains("400") || status.contains("404"),
        "path-shaped name must not be forwarded: {status} {body}"
    );
    assert!(!body.contains(&f.token), "{body}");
}

#[test]
fn clipboard_image_route_is_authed_and_session_gated_on_the_live_server() {
    let f = fixture();
    // No cookie at all: 401 from the head alone (no body is sent).
    let (status, _, _) = f.request(&format!(
        "POST /api/clipboard-image?name=amber-1-1-0-web HTTP/1.1\r\nHost: {}\r\nContent-Length: 64\r\nConnection: close\r\n\r\n",
        f.addr
    ));
    assert!(status.contains("401"), "image upload leaked without a cookie: {status}");

    let cookie = f.login();
    // Unknown session: 404, body unsent.
    let (status, _, body) = f.request(&format!(
        "POST /api/clipboard-image?name=amber-9-9-9-ghost HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nContent-Length: 64\r\nConnection: close\r\n\r\n",
        f.addr, cookie
    ));
    assert!(status.contains("404"), "{status} {body}");

    // A real shell session IS an image-paste target now (any live terminal
    // receives the pasted path): a PNG magic upload succeeds end to end.
    let shell = f.create_session();
    assert!(wait_until(Duration::from_secs(5), || {
        let (_, _, body) = f.get("/api/sessions", Some(&cookie));
        body.contains(&shell)
    }));
    let png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0xAB, 0xAB];
    let head = format!(
        "POST /api/clipboard-image?name={shell} HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        f.addr, cookie, png.len()
    );
    let (status, body) = f.request_binary(&head, &png);
    assert!(status.contains("200"), "shell session rejected an image upload: {status} {body}");
    assert!(body.contains("\"ok\":true"), "{body}");
}

// ---- W1: a second viewer's backlog is private to that viewer -------------

/// Everything one browser WebSocket received, recorded by a reader thread so
/// a test can assert on markers and binary frames after the fact.
#[derive(Clone, Default)]
struct ViewerLog {
    texts: Arc<Mutex<Vec<String>>>,
    binaries: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl ViewerLog {
    fn backlog_markers(&self, name: &str) -> Vec<serde_json::Value> {
        self.texts
            .lock()
            .unwrap()
            .iter()
            .filter_map(|t| serde_json::from_str::<serde_json::Value>(t).ok())
            .filter(|v| v["t"] == "backlog" && v["name"] == name)
            .collect()
    }

    fn binary_frames(&self) -> Vec<Vec<u8>> {
        self.binaries.lock().unwrap().clone()
    }

    fn binary_text(&self) -> String {
        let mut all = Vec::new();
        for frame in self.binaries.lock().unwrap().iter() {
            all.extend_from_slice(frame);
        }
        String::from_utf8_lossy(&all).into_owned()
    }

    fn occurrences(&self, needle: &str) -> usize {
        self.binary_text().matches(needle).count()
    }
}

struct WsViewer {
    log: ViewerLog,
    stream: TcpStream,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl WsViewer {
    fn disconnect(mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Open one `/ws` viewer, send `open_json`, and record everything it gets.
fn ws_viewer(f: &Fixture, cookie: &str, open_json: String) -> WsViewer {
    let stream = TcpStream::connect(f.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let shutdown = stream.try_clone().unwrap();
    let uri: tungstenite::http::Uri = format!("ws://{}/ws", f.addr).parse().unwrap();
    let req = tungstenite::ClientRequestBuilder::new(uri).with_header("Cookie", cookie);
    let (mut ws, _) = tungstenite::client::client(req, stream).unwrap();
    ws.send(tungstenite::Message::Text(open_json.into())).unwrap();
    let log = ViewerLog::default();
    let thread_log = log.clone();
    let reader = std::thread::spawn(move || loop {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                thread_log.texts.lock().unwrap().push(t.to_string())
            }
            Ok(tungstenite::Message::Binary(b)) => {
                thread_log.binaries.lock().unwrap().push(b.to_vec())
            }
            Ok(_) => {}
            // The socket carries a 15 s read timeout; under heavy parallel
            // test load a viewer can legitimately idle longer than that
            // while the test waits on something else. A read expiry is not
            // a disconnect — retry it instead of silently killing the
            // recorder (which would freeze every later occurrence count).
            // EOF/real errors still break, and disconnect() shutting the
            // socket down still ends the loop.
            Err(tungstenite::Error::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    });
    WsViewer { log, stream: shutdown, reader: Some(reader) }
}

fn legacy_open(name: &str) -> String {
    format!(r#"{{"t":"open","name":"{name}"}}"#)
}

/// Feed raw input bytes straight to the session's pty on a direct daemon
/// connection (the same path `amber attach` typing takes).
fn daemon_input(f: &Fixture, name: &str, text: &str) {
    let mut s = transport::connect(&f.sock).unwrap();
    s.write_all(&proto::encode(&Frame::Data {
        session: name.to_string(),
        bytes: text.as_bytes().to_vec(),
    }))
    .unwrap();
}

/// Turn tty echo off and wait until the shell itself proves it happened.
///
/// The ready token is printed by the shell only after `stty -echo`
/// succeeds (`&&`, same command line), and it is assembled from two
/// separately quoted pieces, so echoing the typed command line can
/// never contain the contiguous token. Waiting on the ring for the
/// shell's own output is therefore proof that echo is already off
/// before the next input is sent — unlike waiting for `stty -echo`
/// itself to appear in the ring (the kernel echoes that line whether
/// or not the shell has run it yet), after which a fixed sleep still
/// races the shell ever executing it under parallel test load.
fn disable_echo(f: &Fixture, name: &str, ready: &str) {
    let (head, tail) = ready.split_at(ready.len() / 2);
    daemon_input(
        f,
        name,
        &format!("stty -echo && printf '%s%s\\n' '{head}' '{tail}'\n"),
    );
    wait_for(Duration::from_secs(10), "echo-off handshake", || {
        dump_tail_contains(f, name, ready)
    });
}

/// One `DumpBacklog` attempt on a fresh direct connection: does the retained
/// ring's tail already contain `needle`? Callers poll this with `wait_for` —
/// the deterministic "the shell has produced this" signal, independent of
/// any web viewer.
fn dump_tail_contains(f: &Fixture, name: &str, needle: &str) -> bool {
    let Ok(mut s) = transport::connect(&f.sock) else { return false };
    if s.write_all(&proto::encode(&Frame::Control(ControlMsg::DumpBacklog {
        name: name.to_string(),
    })))
    .is_err()
    {
        return false;
    }
    let mut dec = proto::Decoder::new();
    let mut buf = [0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(Frame::Backlog { bytes, .. }) = dec.next_frame().unwrap() {
            let text = String::from_utf8_lossy(&bytes);
            // The newest bytes sit at the tail; checking the tail keeps
            // this O(needle) instead of scanning a full 2 MiB ring.
            return text.ends_with(needle)
                || text.rfind(needle).is_some_and(|i| i + needle.len() + 4096 >= text.len());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match s.read_with_timeout(&mut buf, remaining) {
            Ok(0) | Err(_) => return false,
            Ok(n) => dec.feed(&buf[..n]),
        }
    }
}

fn wait_for(bound: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    assert!(wait_until(bound, &mut cond), "timed out waiting for {what}");
}

/// W1 regression: viewer A already has the session open when viewer B joins
/// the SAME session. B must get its own private replay; A must get no second
/// backlog marker and no duplicate history bytes, while both keep receiving
/// live output exactly once.
#[test]
fn second_viewer_gets_private_backlog() {
    let f = fixture();
    let name = f.create_named("amber-1-1-0-ab");
    let cookie = f.login();
    wait_for(Duration::from_secs(10), "hub to see the session", || {
        f.get("/api/sessions", Some(&cookie)).2.contains(&name)
    });
    // Silence tty echo so later printf output lands on each viewer exactly
    // once (the echoed command line would otherwise double the marker).
    disable_echo(&f, &name, "W1READY7c41e9a");
    daemon_input(
        &f,
        &name,
        "printf 'HISTORY-MARKER-%s\\nHISTORY-MARKER-%s\\n' 1 2\n",
    );
    wait_for(Duration::from_secs(10), "history in the ring", || {
        dump_tail_contains(&f, &name, "HISTORY-MARKER-2")
    });

    let a = ws_viewer(&f, &cookie, legacy_open(&name));
    wait_for(Duration::from_secs(10), "A's replay", || {
        a.log.backlog_markers(&name).len() == 1 && a.log.occurrences("HISTORY-MARKER-1") == 1
    });
    // The legacy wire shape is unchanged: a bare marker, no cursor fields.
    let marker = &a.log.backlog_markers(&name)[0];
    assert!(marker.get("epoch").is_none(), "legacy marker gained cursor fields: {marker}");
    assert!(marker.get("endOffset").is_none(), "legacy marker gained cursor fields: {marker}");
    assert_eq!(a.log.occurrences("HISTORY-MARKER-2"), 1);

    let b = ws_viewer(&f, &cookie, legacy_open(&name));
    wait_for(Duration::from_secs(10), "B's private replay", || {
        b.log.backlog_markers(&name).len() == 1 && b.log.occurrences("HISTORY-MARKER-1") == 1
    });
    assert_eq!(b.log.occurrences("HISTORY-MARKER-2"), 1);
    // Grace window for the bug to manifest: on the shared-hub path A's socket
    // receives a second marker + the whole replay again right about now.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(a.log.backlog_markers(&name).len(), 1, "A got B's backlog marker");
    assert_eq!(a.log.occurrences("HISTORY-MARKER-1"), 1, "A got B's history bytes again");

    daemon_input(&f, &name, "printf 'LIVE-SUFFIX-%s\\n' 9\n");
    wait_for(Duration::from_secs(10), "live suffix on both viewers", || {
        a.log.occurrences("LIVE-SUFFIX-9") == 1 && b.log.occurrences("LIVE-SUFFIX-9") == 1
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(a.log.occurrences("LIVE-SUFFIX-9"), 1, "A got the live suffix twice");
    assert_eq!(b.log.occurrences("LIVE-SUFFIX-9"), 1, "B got the live suffix twice");

    b.disconnect();
    std::thread::sleep(Duration::from_millis(500));
    daemon_input(&f, &name, "printf 'AFTER-B-LEAVE-%s\\n' 7\n");
    wait_for(Duration::from_secs(10), "A keeps typing after B leaves", || {
        a.log.occurrences("AFTER-B-LEAVE-7") == 1
    });
    assert_eq!(a.log.backlog_markers(&name).len(), 1, "B leaving re-tagged A's stream");

    // Wrapped ring: flood past the 2 MiB cap while A is attached (A sees the
    // flood live exactly once), then a fresh viewer C must replay only the
    // retained tail — and A still must not be re-tagged.
    daemon_input(
        &f,
        &name,
        "i=0; while [ $i -lt 200000 ]; do printf 'WRAPLINE-%06d\\n' $i; i=$((i+1)); done\n",
    );
    wait_for(Duration::from_secs(25), "wrap flood to finish in the ring", || {
        dump_tail_contains(&f, &name, "WRAPLINE-199999")
    });
    wait_for(Duration::from_secs(15), "A to receive the flood live", || {
        a.log.occurrences("WRAPLINE-199999") == 1
    });
    let c = ws_viewer(&f, &cookie, legacy_open(&name));
    wait_for(Duration::from_secs(10), "C's wrapped-ring replay", || {
        c.log.backlog_markers(&name).len() == 1 && c.log.occurrences("WRAPLINE-199999") == 1
    });
    assert_eq!(c.log.occurrences("WRAPLINE-000001"), 0, "evicted head leaked into C's replay");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(a.log.backlog_markers(&name).len(), 1, "C's join re-tagged A");
    assert_eq!(a.log.occurrences("WRAPLINE-000001"), 1, "A re-received the flood head");
    c.disconnect();
    a.disconnect();
}

/// Negotiated cursor path (W2 server half): a viewer that opts in with a
/// cursor gets the daemon's epoch/endOffset/full announcement on its marker,
/// and a re-attach at the announced offset yields an empty delta frame —
/// never a second full replay, and never anything on another viewer.
#[test]
fn cursor_viewer_reattaches_with_empty_delta() {
    let f = fixture();
    let name = f.create_named("amber-1-1-3-cur");
    let cookie = f.login();
    wait_for(Duration::from_secs(10), "hub to see the session", || {
        f.get("/api/sessions", Some(&cookie)).2.contains(&name)
    });
    disable_echo(&f, &name, "W2READY9b03f7d2");
    daemon_input(&f, &name, "printf 'CURSOR-HISTORY-%s\\n' 1\n");
    wait_for(Duration::from_secs(10), "history in the ring", || {
        dump_tail_contains(&f, &name, "CURSOR-HISTORY-1")
    });
    // Let the trailing prompt land in the ring BEFORE the first snapshot so
    // the announced end offset really is the idle watermark.
    std::thread::sleep(Duration::from_millis(500));

    let open0 = format!(
        r#"{{"t":"open","name":"{name}","cursor":{{"epoch":"0","offset":0}}}}"#
    );
    let b = ws_viewer(&f, &cookie, open0);
    wait_for(Duration::from_secs(10), "cursor viewer's full replay", || {
        b.log.backlog_markers(&name).len() == 1 && b.log.occurrences("CURSOR-HISTORY-1") == 1
    });
    let marker = b.log.backlog_markers(&name)[0].clone();
    assert_eq!(marker["full"], true, "epoch 0 must announce a full replay: {marker}");
    let epoch = marker["epoch"].as_str().expect("cursor marker epoch").to_string();
    let end = marker["endOffset"].as_u64().expect("cursor marker endOffset");
    b.disconnect();
    std::thread::sleep(Duration::from_millis(400));

    let open1 = format!(
        r#"{{"t":"open","name":"{name}","cursor":{{"epoch":"{epoch}","offset":{end}}}}}"#
    );
    let b2 = ws_viewer(&f, &cookie, open1);
    wait_for(Duration::from_secs(10), "empty delta announcement", || {
        b2.log.backlog_markers(&name).len() == 1
    });
    let marker2 = b2.log.backlog_markers(&name)[0].clone();
    assert_eq!(marker2["full"], false, "caught-up cursor must announce a delta: {marker2}");
    assert_eq!(marker2["epoch"].as_str(), Some(epoch.as_str()), "{marker2}");
    assert_eq!(marker2["endOffset"].as_u64(), Some(end), "{marker2}");
    wait_for(Duration::from_secs(10), "the empty delta frame", || {
        !b2.log.binary_frames().is_empty() && b2.log.binary_frames()[0].is_empty()
    });
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(b2.log.occurrences("CURSOR-HISTORY-1"), 0, "delta replayed history again");

    daemon_input(&f, &name, "printf 'CURSOR-LIVE-%s\\n' 2\n");
    wait_for(Duration::from_secs(10), "live output after a delta", || {
        b2.log.occurrences("CURSOR-LIVE-2") == 1
    });
    assert_eq!(b2.log.backlog_markers(&name).len(), 1, "live output arrived re-tagged");
    b2.disconnect();
}

#[test]
fn a_signed_in_browser_lists_and_ends_a_process() {
    let f = fixture();
    let cookie = f.login();
    let name = f.create_session();
    let mut ws = ws_connect(&f, &cookie);
    let mut ask = |request: serde_json::Value| -> serde_json::Value {
        ws.send(tungstenite::Message::Text(request.to_string().into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let Ok(tungstenite::Message::Text(text)) = ws.read() else { continue };
            let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
            if answer["t"] == "tasks" || answer["t"] == "task-action-done" {
                return answer;
            }
        }
        panic!("no answer");
    };
    // The hub learns about the new session within a second.
    let sessions = || f.get("/api/sessions", Some(&cookie)).2;
    assert!(wait_until(Duration::from_secs(5), || sessions().contains(&name)));

    let list = ask(serde_json::json!({ "t": "tasks", "id": 5, "open": [name], "history": true }));
    assert_eq!(list["id"], 5);
    let pane = &list["report"]["panes"][0];
    assert_eq!(pane["name"], name);
    assert!(pane["history"].is_object());
    let shell = &pane["processes"][0];
    let end = |start_time: u64| {
        serde_json::json!({
            "t": "task-action", "id": 6, "name": name, "pid": shell["pid"],
            "startTime": start_time, "wholeTree": false, "action": "force-end",
        })
    };
    let start_time = shell["start_time"].as_u64().unwrap();
    let refused = ask(end(start_time + 1));
    assert_eq!(refused["error"], "That process has already ended.");
    let done = ask(end(start_time));
    assert_eq!((&done["id"], &done["reached"], &done["error"]), (&6.into(), &1.into(), &().into()));
    // Nothing removes ended panes in this fixture.
    assert!(wait_until(Duration::from_secs(5), || sessions().contains(r#""alive":false"#)));
}
