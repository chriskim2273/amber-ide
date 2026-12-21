//! W4 static delivery: `Accept-Encoding` negotiation and cache policy for
//! the public web bundle, against a private daemon + web server whose
//! bundle is a synthetic fixture under `<root>/web/` (never the real
//! `app/out/web`, and never a live service).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use amber::daemon::{prepare_socket, Daemon};
use amber::manager::SessionManager;
use amber::watchers::Watchers;
use amber::web;

const JS: &str = "index-387GNbBU.js";
const CSS: &str = "index-Bl9UDbUr.css";
const ONLY_GZIP: &str = "onlygz-AbCd1234.js";
const PLAIN: &str = "plain.js";
const INDEX_HTML: &[u8] = b"<!doctype html><title>amber fixture</title>\n";

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// Fixture payloads with their real compressed encodings (Node zlib, gzip
// level 9 mtime 0 / Brotli quality 6 — the same settings
// `app/scripts/precompress-web.mjs` uses), generated once and pinned here
// so the tests need no compressor at runtime.
fn js_plain() -> Vec<u8> { unhex("636f6e736f6c652e6c6f672822616d62657222293b0a") }
fn js_gzip() -> Vec<u8> { unhex("1f8b08000000000002034bcecf2bcecf49d5cbc94fd7504acc4d4a2d52d2b4e6020037969d4216000000") }
fn js_brotli() -> Vec<u8> { unhex("8b0a80636f6e736f6c652e6c6f672822616d62657222293b0a03") }
fn css_plain() -> Vec<u8> { unhex("626f64797b6d617267696e3a307d0a") }
fn css_gzip() -> Vec<u8> { unhex("1f8b08000000000002034bca4fa9acce4d2c4acfccb332a8e50200bf68ad4a0f000000") }
fn css_brotli() -> Vec<u8> { unhex("0b0780626f64797b6d617267696e3a307d0a03") }

struct Fixture {
    _dir: tempfile::TempDir,
    addr: std::net::SocketAddr,
    token: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let web_dir = dir.path().join("web");
    let assets = web_dir.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(web_dir.join("index.html"), INDEX_HTML).unwrap();
    std::fs::write(web_dir.join("manifest.webmanifest"), b"{\"name\":\"amber fixture\"}\n").unwrap();
    std::fs::write(web_dir.join("icon.png"), [137, 80, 78, 71, 13, 10, 26, 10]).unwrap();
    std::fs::write(assets.join(JS), js_plain()).unwrap();
    std::fs::write(assets.join(format!("{JS}.gz")), js_gzip()).unwrap();
    std::fs::write(assets.join(format!("{JS}.br")), js_brotli()).unwrap();
    std::fs::write(assets.join(CSS), css_plain()).unwrap();
    std::fs::write(assets.join(format!("{CSS}.gz")), css_gzip()).unwrap();
    std::fs::write(assets.join(format!("{CSS}.br")), css_brotli()).unwrap();
    // Only a gzip sibling exists: Brotli requests must fall back, never 404.
    std::fs::write(assets.join(ONLY_GZIP), js_plain()).unwrap();
    std::fs::write(assets.join(format!("{ONLY_GZIP}.gz")), js_gzip()).unwrap();
    // Unhashed sibling with a gzip file beside it: never negotiated, never
    // immutable — the variant on disk must be ignored.
    std::fs::write(assets.join(PLAIN), js_plain()).unwrap();
    std::fs::write(assets.join(format!("{PLAIN}.gz")), js_gzip()).unwrap();

    let sock = dir.path().join("amberd.sock");
    let manager = Arc::new(SessionManager::new(dir.path()).unwrap());
    let watchers = Arc::new(Watchers::new());
    let listener = prepare_socket(&sock).unwrap();
    let daemon = Daemon::new(manager, watchers);
    std::thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    let token = web::load_or_create_token(dir.path(), true).unwrap();
    let tcp = web::bind(0).unwrap();
    let addr = tcp.local_addr().unwrap();
    let root = dir.path().to_path_buf();
    let serve_token = token.clone();
    std::thread::spawn(move || {
        let _ = web::serve(tcp, sock, root, serve_token);
    });
    Fixture { _dir: dir, addr, token }
}

impl Fixture {
    /// Raw request; returns (status line, headers, body bytes). For HEAD the
    /// body is read to EOF (the server must send none).
    fn request(&self, req: &str, head_only: bool) -> (String, Vec<(String, String)>, Vec<u8>) {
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
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        let body = if head_only {
            let mut b = Vec::new();
            r.read_to_end(&mut b).unwrap();
            b
        } else {
            let mut b = vec![0u8; len];
            r.read_exact(&mut b).unwrap();
            b
        };
        (status.trim_end().to_string(), headers, body)
    }

    fn get(&self, path: &str, accept_encoding: Option<&str>) -> (String, Vec<(String, String)>, Vec<u8>) {
        let ae = accept_encoding.map(|v| format!("Accept-Encoding: {v}\r\n")).unwrap_or_default();
        self.request(
            &format!("GET {path} HTTP/1.1\r\nHost: {}\r\n{ae}Connection: close\r\n\r\n", self.addr),
            false,
        )
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

#[test]
fn encoding_negotiation_and_cache_policy() {
    let f = fixture();
    let js = format!("/assets/{JS}");
    let cases: &[(Option<&str>, Option<&str>, Vec<u8>)] = &[
        (None, None, js_plain()),
        (Some("identity"), None, js_plain()),
        (Some("gzip"), Some("gzip"), js_gzip()),
        (Some("br"), Some("br"), js_brotli()),
        (Some("gzip, br"), Some("br"), js_brotli()),
        (Some("*"), Some("br"), js_brotli()),
        (Some("br;q=0.2, gzip;q=0.9"), Some("gzip"), js_gzip()),
        (Some("br;q=0, gzip"), Some("gzip"), js_gzip()),
        (Some("gzip;q=0, br;q=0"), None, js_plain()),
        (Some("zstd"), None, js_plain()),
        (Some("gzip;q=banana, br"), Some("br"), js_brotli()),
    ];
    for (accept, encoding, body) in cases {
        let (status, headers, got) = f.get(&js, *accept);
        assert!(status.contains("200"), "{accept:?}: {status}");
        assert_eq!(header(&headers, "content-encoding"), *encoding, "{accept:?}");
        assert_eq!(got, *body, "{accept:?}");
        assert_eq!(header(&headers, "content-length").unwrap(), body.len().to_string(), "{accept:?}");
        assert_eq!(header(&headers, "cache-control"), Some(IMMUTABLE), "{accept:?}");
        assert_eq!(header(&headers, "vary"), Some("Accept-Encoding"), "{accept:?}");
        assert_eq!(header(&headers, "content-type"), Some("text/javascript; charset=utf-8"), "{accept:?}");
    }

    // Identity explicitly refused and every offered encoding refused too:
    // a 406, never bytes the client refused — and never cacheable.
    for accept in ["identity;q=0", "*;q=0", "gzip;q=0, br;q=0, identity;q=0"] {
        let (status, headers, body) = f.get(&js, Some(accept));
        assert!(status.contains("406"), "{accept}: {status}");
        assert!(body.is_empty(), "{accept}");
        assert_eq!(header(&headers, "cache-control"), Some("no-store"), "{accept}");
    }
    // Refusing identity while accepting an available variant serves it.
    let (status, headers, body) = f.get(&js, Some("identity;q=0, gzip"));
    assert!(status.contains("200") && body == js_gzip(), "{status}");
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));

    // Query strings do not disturb path validation or negotiation.
    let (status, _, body) = f.get(&format!("{js}?v=99"), Some("br"));
    assert!(status.contains("200") && body == js_brotli(), "{status}");

    // Repeated Accept-Encoding lines combine.
    let (status, headers, body) = f.request(
        &format!(
            "GET {js} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: gzip;q=0\r\nAccept-Encoding: br\r\nConnection: close\r\n\r\n",
            f.addr
        ),
        false,
    );
    assert!(status.contains("200") && body == js_brotli(), "{status}");
    assert_eq!(header(&headers, "content-encoding"), Some("br"));

    // CSS keeps its own content type while negotiating the same way.
    let (status, headers, body) = f.get(&format!("/assets/{CSS}"), Some("gzip"));
    assert!(status.contains("200") && body == css_gzip(), "{status}");
    assert_eq!(header(&headers, "content-type"), Some("text/css; charset=utf-8"));
    assert_eq!(header(&headers, "cache-control"), Some(IMMUTABLE));
}

#[test]
fn missing_variant_falls_back_to_identity() {
    let f = fixture();
    let path = format!("/assets/{ONLY_GZIP}");
    // Brotli wanted but absent; gzip unlisted — identity, not 404/406.
    let (status, headers, body) = f.get(&path, Some("br"));
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, js_plain());
    assert_eq!(header(&headers, "content-encoding"), None);
    assert_eq!(header(&headers, "cache-control"), Some(IMMUTABLE));
    // Gzip wanted and present.
    let (status, headers, body) = f.get(&path, Some("br, gzip"));
    assert!(status.contains("200") && body == js_gzip(), "{status}");
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    // Identity refused, acceptable variant absent → 406.
    let (status, _, _) = f.get(&path, Some("identity;q=0, br"));
    assert!(status.contains("406"), "{status}");
}

#[test]
fn head_matches_get_headers_without_a_body() {
    let f = fixture();
    let js = format!("/assets/{JS}");
    let (get_status, get_headers, get_body) = f.get(&js, Some("br"));
    let req = format!(
        "HEAD {js} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: br\r\nConnection: close\r\n\r\n",
        f.addr
    );
    let (status, headers, body) = f.request(&req, true);
    assert_eq!(status, get_status);
    assert!(body.is_empty(), "HEAD must not carry a body");
    for name in ["content-type", "content-length", "content-encoding", "cache-control", "vary"] {
        assert_eq!(header(&headers, name), header(&get_headers, name), "{name}");
    }
    assert_eq!(header(&headers, "content-length").unwrap(), js_brotli().len().to_string());
    assert_eq!(get_body.len(), js_brotli().len());

    // HEAD on the index: same length as GET, no body, still no-store.
    let (_, get_headers, get_body) = f.get("/app", None);
    let req = format!("HEAD /app HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", f.addr);
    let (status, headers, body) = f.request(&req, true);
    assert!(status.contains("200"), "{status}");
    assert!(body.is_empty());
    assert_eq!(header(&headers, "content-length"), header(&get_headers, "content-length"));
    assert_eq!(header(&headers, "content-length").unwrap(), get_body.len().to_string());
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
}

#[test]
fn only_hashed_assets_are_cached_or_compressed() {
    let f = fixture();
    // Unhashed asset beside a stray .gz: identity + no-store, always.
    let (status, headers, body) = f.get(&format!("/assets/{PLAIN}"), Some("gzip, br"));
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, js_plain());
    assert_eq!(header(&headers, "content-encoding"), None);
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));

    // The index is the freshness root: no-store identity even when the
    // client offers encodings.
    let (status, headers, body) = f.get("/app", Some("gzip, br"));
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, INDEX_HTML);
    assert_eq!(header(&headers, "content-encoding"), None);
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
    assert_eq!(header(&headers, "content-type"), Some("text/html; charset=utf-8"));

    // Manifest and icon: public but unhashed — no-store identity.
    for (path, ctype) in [
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/icon.png", "image/png"),
    ] {
        let (status, headers, _) = f.get(path, Some("gzip"));
        assert!(status.contains("200"), "{path}: {status}");
        assert_eq!(header(&headers, "cache-control"), Some("no-store"), "{path}");
        assert_eq!(header(&headers, "content-encoding"), None, "{path}");
        assert_eq!(header(&headers, "content-type"), Some(ctype), "{path}");
    }
}

#[test]
fn variant_suffixes_and_traversal_are_not_served() {
    let f = fixture();
    for path in [
        format!("/assets/{JS}.gz"),
        format!("/assets/{JS}.br"),
        format!("/assets/{CSS}.gz"),
        "/assets/../web-token".to_string(),
        "/assets/%2e%2e/web-token".to_string(),
    ] {
        let (status, headers, _) = f.get(&path, Some("gzip, br"));
        assert!(status.contains("404"), "{path}: {status}");
        assert_eq!(header(&headers, "cache-control"), Some("no-store"), "{path}");
    }
    // HEAD on a missing asset is a 404 with no body.
    let req = format!(
        "HEAD /assets/{JS}.gz HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        f.addr
    );
    let (status, _, body) = f.request(&req, true);
    assert!(status.contains("404"), "{status}");
    assert!(body.is_empty());
}

#[test]
fn legacy_embedded_pages_keep_no_store_identity() {
    let f = fixture();
    let (status, headers, body) = f.get("/app.js", Some("gzip, br"));
    assert!(status.contains("200"), "{status}");
    assert!(!body.is_empty());
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
    assert_eq!(header(&headers, "content-encoding"), None);
    assert_eq!(header(&headers, "content-type"), Some("text/javascript; charset=utf-8"));

    let (_, get_headers, _) = f.get("/app.js", None);
    let req = format!("HEAD /app.js HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", f.addr);
    let (status, headers, body) = f.request(&req, true);
    assert!(status.contains("200"), "{status}");
    assert!(body.is_empty());
    assert_eq!(
        header(&headers, "content-length"),
        header(&get_headers, "content-length")
    );
}

#[test]
fn api_errors_and_auth_responses_stay_no_store() {
    let f = fixture();
    // Unauthorized API read.
    let (status, headers, _) = f.get("/api/sessions", Some("gzip"));
    assert!(status.contains("401"), "{status}");
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
    assert_eq!(header(&headers, "content-encoding"), None);

    // The auth exchange sets a cookie: never cacheable, never compressed.
    let body = f.token.clone();
    let (status, headers, _) = f.request(
        &format!(
            "POST /api/auth HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            f.addr,
            body.len()
        ),
        false,
    );
    assert!(status.contains("204"), "{status}");
    assert!(header(&headers, "set-cookie").is_some());
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
    assert_eq!(header(&headers, "content-encoding"), None);

    // An authorized API read also stays no-store identity.
    let cookie = header(&f.request(
        &format!(
            "POST /api/auth HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            f.addr,
            body.len()
        ),
        false,
    ).1, "set-cookie").unwrap().split(';').next().unwrap().to_string();
    let (status, headers, _) = f.request(
        &format!("GET /api/sessions HTTP/1.1\r\nHost: {}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n", f.addr),
        false,
    );
    assert!(status.contains("200"), "{status}");
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
}
