//! `amber web` — a mobile web UI for live amber sessions, served over
//! HTTP/WebSocket on `127.0.0.1` only.
//!
//! Spec: `docs/superpowers/specs/2026-07-19-amber-web-mobile-design.md`.
//!
//! This is a daemon **client**, not a second daemon (CLAUDE.md core rule #1):
//! it holds ONE shared unix-socket connection for control (`WatchSessions`,
//! lifecycle gestures, input, telemetry, polls) and multiplexes every browser
//! tab over it, PLUS one private data attachment per active viewer/session
//! pair ([`viewer`]) over which that viewer's bytes — including its initial
//! scrollback replay — arrive. The replay is therefore private by
//! construction: a second viewer joining a session can no longer re-tag or
//! re-send history to the first (W1).
//!
//! # Browser ⇄ server protocol
//!
//! One WebSocket per browser tab. **Control is JSON text frames; terminal
//! bytes are BINARY frames, raw, no wrapper and no base64.**
//!
//! browser → server:
//! - `{"t":"open","name":"<session>"}` — attach that session on this
//!   connection. One open session per connection; `open` while another is
//!   open switches (private-viewer teardown old, new private attach). An
//!   optional negotiated cursor may ride along:
//!   `"cursor":{"epoch":"<decimal string>","offset":<u64>}` asks for a delta
//!   replay from that watermark; the reply `backlog` marker then carries
//!   `epoch`/`endOffset`/`full` (additive fields — see [`viewer`]). A
//!   malformed cursor falls back to a full replay; omitting it keeps the
//!   legacy bare marker exactly as released clients expect.
//! - `{"t":"close","name":"<session>"}` — detach it.
//! - `{"t":"resize","name":"..","cols":n,"rows":n}` — resize that session's
//!   pty (2026-08-01 decision reversing the earlier "never resize" rule; see
//!   Invariants below). Ignored (no-op, no error) for a session that isn't
//!   currently live, or for cols/rows outside [`map_browser_msg`]'s bounds.
//! - a BINARY frame — raw input bytes for this connection's currently-open
//!   session. With no open session it is ignored.
//!
//! server → browser:
//! - a BINARY frame — raw pty output of this connection's open session.
//! - `{"t":"sessions","sessions":[{"name","kind","cwd","run_state","alive",
//!   "cols","rows"}]}` — sent once on connect and on every change (including
//!   an empty list when the daemon is unreachable). `cols`/`rows` are the
//!   pty's LIVE winsize: the hand-written phone client (`assets/app.js`)
//!   renders at that geometry and never sends a resize of its own (spec §4 of
//!   the mobile design) — the newer React-renderer web build reads this the
//!   same way the Electron client does (session-list display), not to drive
//!   its own pane geometry.
//! - `{"t":"exit","name":"..","code":n}`
//! - `{"t":"error","msg":".."}`
//! - correlated title-create replies: `{"t":"created","name":".."}` then
//!   `{"t":"titleSet","name":"..","title":null|string}`
//!
//! Unknown `t`, malformed JSON, or a binary frame with no open session are
//! **ignored** — never an error that closes the socket.
//!
//! # Invariants
//!
//! - **The browser may resize a pty (2026-08-01 decision, reversing the
//!   earlier "never resize" rule)** — the real React renderer's web build no
//!   longer pins its xterm grid to the pty and shrinks its font to fit;
//!   instead it resizes the pty to fit ITS pane, exactly like the Electron
//!   desktop client. Accepted cost: a pty's winsize is shared with the
//!   desktop app, so a browser-driven resize reflows the desktop's live
//!   panes while the user is away from it — the desktop re-fits its own
//!   panes on return and a running TUI repaints on the SIGWINCH, so this is
//!   judged self-healing. [`map_browser_msg`] is the ONLY path from a browser
//!   message to a daemon control message; its `Resize` arm is the one place
//!   that constructs `ControlMsg::Resize`, and only after checking the
//!   session is live and `cols`/`rows` are within [`RESIZE_MIN_COLS`]..=
//!   [`RESIZE_MAX_COLS`] / [`RESIZE_MIN_ROWS`]..=[`RESIZE_MAX_ROWS`] — a
//!   crushed/backgrounded browser window must not be able to shrink a pty to
//!   something degenerate that corrupts the desktop's layout when it returns.
//! - **The browser can create/kill/move/suspend/resume/protect/resize panes,
//!   validated at the boundary** (pane-parity pass, widened by the resize
//!   reversal above): `Create`/`Kill`/`Rename`/`Suspend`/`Resume`/
//!   `SetProtected`/`Resize`/`ResolvePause`/`SetPaneMemoryLimit` are reachable, but only ever CONSTRUCTED from
//!   validated parts — never passed through. `Snapshot` and `ReportRunState`
//!   remain unreachable from [`map_browser_msg`] by construction (no
//!   `BrowserMsg` variant parses to them).
//! - A large `Attach` backlog is delivered on the per-client writer thread,
//!   never on the shared daemon-read thread (the backlog head-of-line lesson
//!   in CLAUDE.md).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use amber_core::tasks::TaskSignal;
use amber_core::proto::{self, ControlMsg, Decoded, Decoder, Frame, SessionInfo};
use serde_json::Value;
use crate::transport::{self, LocalReader};
#[cfg(test)]
use crate::transport::LocalWriter;

use crate::layout_cas;
use crate::manager::SessionManager;
use crate::mosaic;
use crate::browser_ops;
use crate::router_ops;
use crate::routerctl;

/// Per-viewer private daemon attachments (W1) — see that module for the
/// cursor-negotiation protocol the TS counterpart implements against.
mod viewer;
/// The ordered, bounded writer for the shared control link (W3): every
/// daemon-bound frame is queued here and written by one thread per
/// connection, so no socket write ever happens under `HubInner`.
mod upstream;

// ---- constant-time comparison ------------------------------------------

/// Compare two secrets without an early-exit data dependency on their
/// contents. Length is compared first (it is not secret: both the token and
/// the cookie session id are fixed-length).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Unpadded base64url of `bytes` (RFC 4648 §5) — the only encoding needed:
/// tokens and cookie session ids are generated here and compared as strings.
pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        let idx = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
        for &j in idx.iter().take(chunk.len() + 1) {
            out.push(ALPHABET[j as usize] as char);
        }
    }
    out
}

// ---- HTTP request parsing ----------------------------------------------

/// A parsed HTTP/1.1 request. Header names are lowercased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Largest accepted request head + body. Auth is a short token; slot saves
/// are a small JSON list. Anything larger is hostile/garbage. (The
/// clipboard-image route carries its large body past this via an early
/// `Content-Length` check in `handle_conn`, never through this cap.)
pub const MAX_REQUEST_LEN: usize = 32 * 1024;

/// A parsed request head: method, path and headers without requiring the body.
/// `handle_conn` reads this first so the clipboard-image route can authorize
/// and validate from head headers BEFORE reading a multi-MiB body.
#[derive(Debug)]
struct Head {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body_start: usize,
}

/// A header name as RFC 9110 allows it: a token, with nothing around it.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Parse the head of `buf`. `Ok(None)` means "need more bytes"; bails when no
/// head terminator appears within `MAX_HEAD_LEN` (garbage or a hostile head).
fn parse_head(buf: &[u8]) -> anyhow::Result<Option<Head>> {
    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > MAX_HEAD_LEN {
            anyhow::bail!("request head exceeds {MAX_HEAD_LEN} bytes");
        }
        return Ok(None);
    };
    if head_end + 4 > MAX_HEAD_LEN {
        anyhow::bail!("request head exceeds {MAX_HEAD_LEN} bytes");
    }
    let head = std::str::from_utf8(&buf[..head_end])?;
    let mut lines = head.split("\r\n");
    let start = lines.next().unwrap_or_default();
    let mut parts = start.split(' ');
    let (Some(method), Some(path), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("malformed request line: {start:?}");
    };
    if !version.starts_with("HTTP/") {
        anyhow::bail!("malformed request line: {start:?}");
    }
    let mut headers = Vec::new();
    for line in lines {
        // Never repair a name: a proxy in front of us may have read it
        // differently and let a header through that it should have dropped.
        let Some((k, v)) = line.split_once(':').filter(|(k, _)| is_header_name(k)) else {
            anyhow::bail!("malformed header line: {line:?}");
        };
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    Ok(Some(Head {
        method: method.to_string(),
        path: path.to_string(),
        headers,
        body_start: head_end + 4,
    }))
}

/// Parse one complete request from `buf`. `Ok(None)` means "need more bytes".
pub fn parse_request(buf: &[u8]) -> anyhow::Result<Option<Request>> {
    if buf.len() > MAX_REQUEST_LEN {
        anyhow::bail!("request exceeds {MAX_REQUEST_LEN} bytes");
    }
    let Some(head) = parse_head(buf)? else {
        return Ok(None);
    };
    let len: usize = head
        .headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.parse())
        .transpose()?
        .unwrap_or(0);
    if buf.len() < head.body_start + len {
        return Ok(None);
    }
    Ok(Some(Request {
        method: head.method,
        path: head.path,
        headers: head.headers,
        body: buf[head.body_start..head.body_start + len].to_vec(),
    }))
}

/// Value of cookie `name` in a `Cookie:` header value, if present.
pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k.trim() == name).then_some(v.trim())
    })
}

/// Same-origin check for the WebSocket upgrade (spec §3.5). The tailnet
/// hostname is unknowable here, so the rule is: an `Origin`, if present, must
/// name a host the request was addressed to. A request with no `Origin` is not
/// a browser page (curl, the tests) and is allowed.
///
/// BOTH `Host` and `X-Forwarded-Host` count: `tailscale serve` terminates TLS
/// and proxies to 127.0.0.1, so the real tailnet name may arrive only in
/// `X-Forwarded-Host` (the same header family we already trust for
/// `X-Forwarded-Proto`). Matching just `Host` would 403 every real phone.
/// Erring toward accepting the legitimate tailnet host is the right tradeoff:
/// the cookie is `HttpOnly; SameSite=Strict`, which already blocks a foreign
/// origin from attaching it — this check is defence in depth.
pub fn origin_ok(origin: Option<&str>, host: Option<&str>, fwd_host: Option<&str>) -> bool {
    let Some(origin) = origin else { return true };
    // Strip the scheme; what remains is `host[:port]`.
    let authority = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(origin);
    [host, fwd_host]
        .into_iter()
        .flatten()
        .any(|h| authority.eq_ignore_ascii_case(h))
}

// ---- remote clipboard image paste ----------------------------------------
//
// A browser on another machine holds the image its user just copied, but the
// agents read the HOST clipboard (`xclip`/`wl-paste`) when they see `^V` —
// which has no image, so a remote paste silently does nothing (and xterm's
// own paste handler only reads `text/plain`, ignoring images entirely). Muse
// on Linux does not even attempt a clipboard image read.
//
// The bridge is a file path, not the host clipboard: the browser POSTs the
// bytes to `/api/clipboard-image`, this server writes them to a 0600 host
// temp file after validating magic/size/session, and the renderer pastes the
// returned absolute path as bracketed text. All three agents attach an image
// from a pasted file path — Claude's pasted-path handler, Pi's own paste
// (which inserts a bare path with the comment "attached by path"), and Muse's
// "image data or paths" composer. No daemon change: the path travels the
// existing terminal-input frames, and no X server, PATH shim, or global
// clipboard write is involved, so concurrent pastes cannot race each other.

/// Largest accepted clipboard image upload (matches Pi's per-attachment cap).
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Cap on the HTTP head (request line + headers) when reading any request.
/// Bodies ride past this only on the clipboard-image route, bounded by
/// `MAX_CLIPBOARD_IMAGE_BYTES` via an early `Content-Length` check.
const MAX_HEAD_LEN: usize = 16 * 1024;
// All live daemon terminals accept a pasted file path, regardless of agent
// kind: agents attach images from pasted paths; shells receive the path text.
/// Temp-file prefix for clipboard-image uploads (`amber-clip-<random>.<ext>`).
const CLIPBOARD_IMAGE_PREFIX: &str = "amber-clip-";
/// Best-effort age sweep on every upload (mirrors Pi's 24 h attachment expiry).
const CLIPBOARD_IMAGE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Pending-upload cap (after the sweep): an authed client spamming uploads
/// must not fill the tmp filesystem. Returns 429 past this.
const CLIPBOARD_IMAGE_MAX_FILES: usize = 128;

/// File extension for validated image bytes, from magic — never from the
/// client's `Content-Type`, which is untrusted. `None` for anything else
/// (including BMP: Claude reads it but Pi/Muse attachment of `.bmp` paths is
/// unverified, so it is rejected with a clear error rather than pasted dead).
pub fn image_ext_for_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 6 && (bytes[..6] == *b"GIF87a" || bytes[..6] == *b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && bytes[..4] == *b"RIFF" && bytes[8..12] == *b"WEBP" {
        return Some("webp");
    }
    None
}

/// Directory for clipboard-image temp files. Pure half takes the tmpdir so
/// tests need not touch the process-global `TMPDIR`.
fn clipboard_image_dir_in(tmp: &Path) -> PathBuf {
    // Agent path parsing breaks on spaces; the tmpdir almost never has them,
    // but a `$TMPDIR` with spaces would paste an unusable path.
    #[cfg(unix)]
    {
        if tmp.to_string_lossy().contains(' ') {
            return PathBuf::from("/tmp");
        }
    }
    tmp.to_path_buf()
}

fn clipboard_image_dir() -> PathBuf {
    clipboard_image_dir_in(&std::env::temp_dir())
}

/// Best-effort sweep of our own expired temp files. Bounded and failure-silent:
/// this runs on every upload and must never fail it.
fn sweep_clipboard_images(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    for (i, entry) in entries.flatten().enumerate() {
        if i >= 1024 {
            break;
        }
        if !entry.file_name().to_string_lossy().starts_with(CLIPBOARD_IMAGE_PREFIX) {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= CLIPBOARD_IMAGE_MAX_AGE);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Count of our own pending temp files, stopping past the cap. Bounded: the
/// tmpdir can hold unbounded unrelated entries.
fn count_clipboard_images(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for (i, entry) in entries.flatten().enumerate() {
        if i >= 2048 || n > CLIPBOARD_IMAGE_MAX_FILES {
            break;
        }
        if entry.file_name().to_string_lossy().starts_with(CLIPBOARD_IMAGE_PREFIX) {
            n += 1;
        }
    }
    n
}

/// Write validated image bytes to a 0600 temp file with a random name. The
/// filename carries no client input (extension comes from magic). `create_new`
/// plus a retry makes a random collision harmless instead of a clobber.
fn write_clipboard_image_in(dir: &Path, ext: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    for _ in 0..3 {
        let mut rand = [0u8; 12];
        crate::platform::random_bytes(&mut rand)?;
        let path = dir.join(format!("{CLIPBOARD_IMAGE_PREFIX}{}.{ext}", base64url(&rand)));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut f) => {
                f.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not mint a clipboard image name",
    ))
}

// ---- browser message → daemon control ----------------------------------

/// The complete set of browser-originated control messages (spec §5, widened
/// by the pane-parity pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserMsg {
    Open {
        name: String,
        /// Optional negotiated delta-replay cursor (W1/W2): present only
        /// when the browser explicitly opted in on this `open`. `None`
        /// keeps the legacy full-replay semantics byte-for-byte.
        cursor: Option<BrowserCursor>,
    },
    Close { name: String },
    Focus { name: String },
    Create { name: String, cwd: String, kind: String, title: Option<String> },
    /// Set or clear the daemon-owned friendly title; unlike `Move`, this never
    /// changes the session name or its workspace/tab grouping.
    SetTitle { name: String, title: Option<String> },
    Kill { name: String },
    Move { from: String, to: String },
    Suspend { name: String },
    Resume { name: String },
    SetProtected { name: String, protected: bool },
    /// What to do with a pane that is paused for lack of memory. `since` says
    /// which pause the user was looking at.
    ResolvePause { name: String, action: proto::PauseAction, since: u64 },
    /// A pane's memory limit in MiB, `None` for the default. Untrusted:
    /// [`map_browser_msg`] checks the size.
    SetMemoryLimit { name: String, mb: Option<u64> },
    /// One-shot scrollback dump request (spec §3 "Backlog" row). Reply rides
    /// its own `backlogReply` marker + a binary frame — see [`Hub::on_frame`].
    DumpBacklog { name: String },
    /// The browser resizing its own pty (2026-08-01 decision). `cols`/`rows`
    /// are untrusted wire input — [`map_browser_msg`] is what bounds-checks
    /// them before they can become a [`ControlMsg::Resize`].
    Resize { name: String, cols: u16, rows: u16 },
    /// Open/close an event-only Pi view. This never attaches or resizes a PTY.
    PiOpen { name: String },
    PiClose { name: String },
    PiPrompt { name: String, message: String, delivery: amber_core::proto::PiDelivery },
    PiPromptWithAttachments {
        name: String,
        request_id: String,
        message: String,
        delivery: amber_core::proto::PiDelivery,
        attachments: Vec<String>,
    },
    PiUploadBegin {
        name: String,
        request_id: String,
        filename: String,
        mime_type: String,
        size: u64,
    },
    PiUploadChunk {
        name: String,
        request_id: String,
        attachment_id: String,
        offset: u64,
        data: String,
    },
    PiUploadFinish { name: String, request_id: String, attachment_id: String },
    PiUploadCancel { name: String, request_id: String, attachment_id: String },
    PiSubagentStatus { name: String, request_id: String },
    PiSubagentTranscript { name: String, request_id: String, run_id: String, index: Option<u32> },
    PiSubagentControl {
        name: String,
        request_id: String,
        action: amber_core::proto::PiSubagentAction,
        run_id: String,
        child_id: Option<String>,
        index: Option<u32>,
        message: Option<String>,
    },
    PiAbort { name: String },
    PiThinking { name: String, level: String },
    /// The browser is done looking at its open session (un-zoom, tab hidden,
    /// page unload). Maps to NO daemon control message of its own — it only
    /// tells the [`Hub`] to hand a borrowed pty grid back (spec §2.3).
    Release,
    /// List panes closed on this machine. Valid with an empty live set: the
    /// journal is not a property of the sessions currently open.
    ListClosed,
    ReopenClosed { id: String, name: String },
    ForgetClosed { id: String },
    /// Panes and their processes. `id` is the browser's own number.
    Tasks { id: u64, open: Vec<String>, history: bool },
    TaskAction {
        id: u64,
        name: String,
        pid: u32,
        start_time: u64,
        whole_tree: bool,
        action: TaskSignal,
    },
}

/// The limits a browser may ask for. The daemon has the final say, as it knows
/// how much memory there is and what the pane uses.
const MEMORY_LIMIT_MB: std::ops::RangeInclusive<u64> = 512..=1_048_576;

/// A browser-presented delta-replay watermark: the ring `epoch` (decimal
/// string on the wire, matching the daemon's `AttachResume` encoding) and
/// the absolute byte `offset` the presenter has safely consumed. Only ever
/// meaningful when the presenter opted in by sending it — the server never
/// invents one on a client's behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserCursor {
    pub epoch: u64,
    pub offset: u64,
}

/// Parse an optional `cursor` object from an `open` frame. Anything
/// malformed (epoch not a decimal string/u64, offset not a u64) degrades
/// to `None` — a legacy full replay — rather than failing the open: a
/// hostile or buggy cursor can at worst spend bytes, never lose them,
/// because the daemon falls back to a full replay on any mismatch.
fn parse_browser_cursor(value: Option<&serde_json::Value>) -> Option<BrowserCursor> {
    let value = value?;
    let epoch_value = value.get("epoch")?;
    let epoch = match epoch_value {
        serde_json::Value::String(s) => s.parse::<u64>().ok()?,
        serde_json::Value::Number(n) => n.as_u64()?,
        _ => return None,
    };
    let offset = value.get("offset")?.as_u64()?;
    Some(BrowserCursor { epoch, offset })
}

/// Parse a browser control (JSON text) frame. `None` for malformed JSON, an
/// unknown `t`, or a missing/!string field — the caller ignores it.
pub fn parse_browser_msg(text: &str) -> Option<BrowserMsg> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let f = |k: &str| v.get(k)?.as_str().map(str::to_string);
    let optional_text = |k: &str| match v.get(k) {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(value) => value.as_str().map(|s| Some(s.to_string())),
    };
    let text_array = |k: &str| {
        v.get(k)?.as_array()?.iter().map(|value| value.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()
    };
    match v.get("t")?.as_str()? {
        "open" => Some(BrowserMsg::Open {
            name: f("name")?,
            cursor: parse_browser_cursor(v.get("cursor")),
        }),
        "close" => Some(BrowserMsg::Close { name: f("name")? }),
        "focus" => Some(BrowserMsg::Focus { name: f("name")? }),
        "create" => Some(BrowserMsg::Create {
            name: f("name")?,
            cwd: f("cwd")?,
            kind: f("kind")?,
            title: optional_text("title")?,
        }),
        "set-title" => Some(BrowserMsg::SetTitle { name: f("name")?, title: optional_text("title")? }),
        "kill" => Some(BrowserMsg::Kill { name: f("name")? }),
        "move" => Some(BrowserMsg::Move { from: f("from")?, to: f("to")? }),
        "suspend" => Some(BrowserMsg::Suspend { name: f("name")? }),
        "resume" => Some(BrowserMsg::Resume { name: f("name")? }),
        "set-protected" => Some(BrowserMsg::SetProtected { name: f("name")?, protected: v.get("protected")?.as_bool()? }),
        "resolve-pause" => Some(BrowserMsg::ResolvePause {
            name: f("name")?,
            action: serde_json::from_value(v.get("action")?.clone()).ok()?,
            since: v.get("since")?.as_u64()?,
        }),
        "set-memory-limit" => Some(BrowserMsg::SetMemoryLimit {
            name: f("name")?,
            mb: match v.get("mb")? {
                serde_json::Value::Null => None,
                size => Some(size.as_u64()?),
            },
        }),
        "dumpBacklog" => Some(BrowserMsg::DumpBacklog { name: f("name")? }),
        "piOpen" => Some(BrowserMsg::PiOpen { name: f("name")? }),
        "piClose" => Some(BrowserMsg::PiClose { name: f("name")? }),
        "piPrompt" => Some(BrowserMsg::PiPrompt {
            name: f("name")?,
            message: f("message")?,
            delivery: match f("delivery")?.as_str() {
                "now" => amber_core::proto::PiDelivery::Now,
                "steer" => amber_core::proto::PiDelivery::Steer,
                "follow_up" => amber_core::proto::PiDelivery::FollowUp,
                _ => return None,
            },
        }),
        "piPromptWithAttachments" => Some(BrowserMsg::PiPromptWithAttachments {
            name: f("name")?,
            request_id: f("requestId")?,
            message: f("message")?,
            delivery: match f("delivery")?.as_str() {
                "now" => amber_core::proto::PiDelivery::Now,
                "steer" => amber_core::proto::PiDelivery::Steer,
                "follow_up" => amber_core::proto::PiDelivery::FollowUp,
                _ => return None,
            },
            attachments: text_array("attachments")?,
        }),
        "piUploadBegin" => Some(BrowserMsg::PiUploadBegin {
            name: f("name")?,
            request_id: f("requestId")?,
            filename: f("filename")?,
            mime_type: f("mimeType")?,
            size: v.get("size")?.as_u64()?,
        }),
        "piUploadChunk" => Some(BrowserMsg::PiUploadChunk {
            name: f("name")?,
            request_id: f("requestId")?,
            attachment_id: f("attachmentId")?,
            offset: v.get("offset")?.as_u64()?,
            data: f("data")?,
        }),
        "piUploadFinish" => Some(BrowserMsg::PiUploadFinish {
            name: f("name")?, request_id: f("requestId")?, attachment_id: f("attachmentId")?,
        }),
        "piUploadCancel" => Some(BrowserMsg::PiUploadCancel {
            name: f("name")?, request_id: f("requestId")?, attachment_id: f("attachmentId")?,
        }),
        "piSubagentStatus" => Some(BrowserMsg::PiSubagentStatus {
            name: f("name")?, request_id: f("requestId")?,
        }),
        "piSubagentTranscript" => Some(BrowserMsg::PiSubagentTranscript {
            name: f("name")?,
            request_id: f("requestId")?,
            run_id: f("runId")?,
            index: match v.get("index") {
                None => None,
                Some(value) => Some(u32::try_from(value.as_u64()?).ok()?),
            },
        }),
        "piSubagentControl" => {
            // Snapshot children are display-only until the plugin's canonical
            // child identity resolver is wired through this boundary.
            if v.get("childId").is_some_and(|value| !value.is_null()) || v.get("index").is_some() {
                return None;
            }
            Some(BrowserMsg::PiSubagentControl {
                name: f("name")?,
                request_id: f("requestId")?,
                action: match f("action")?.as_str() {
                    "stop" => amber_core::proto::PiSubagentAction::Stop,
                    "steer" => amber_core::proto::PiSubagentAction::Steer,
                    "interrupt" => amber_core::proto::PiSubagentAction::Interrupt,
                    "resume" => amber_core::proto::PiSubagentAction::Resume,
                    _ => return None,
                },
                run_id: f("runId")?,
                child_id: None,
                index: None,
                message: match v.get("message") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(value.as_str()?.to_string()),
                },
            })
        },
        "piAbort" => Some(BrowserMsg::PiAbort { name: f("name")? }),
        "piThinking" => Some(BrowserMsg::PiThinking { name: f("name")?, level: f("level")? }),
        "release" => Some(BrowserMsg::Release),
        "listClosed" => Some(BrowserMsg::ListClosed),
        "reopenClosed" => Some(BrowserMsg::ReopenClosed { id: f("id")?, name: f("name")? }),
        "forgetClosed" => Some(BrowserMsg::ForgetClosed { id: f("id")? }),
        "tasks" => Some(BrowserMsg::Tasks {
            id: v.get("id")?.as_u64()?,
            open: text_array("open")?,
            history: v.get("history")?.as_bool()?,
        }),
        "task-action" => Some(BrowserMsg::TaskAction {
            id: v.get("id")?.as_u64()?,
            name: f("name")?,
            pid: v.get("pid")?.as_u64().and_then(|n| u32::try_from(n).ok())?,
            start_time: v.get("startTime")?.as_u64()?,
            whole_tree: v.get("wholeTree")?.as_bool()?,
            action: serde_json::from_value(v.get("action")?.clone()).ok()?,
        }),
        "resize" => Some(BrowserMsg::Resize {
            name: f("name")?,
            cols: v.get("cols")?.as_u64().and_then(|n| u16::try_from(n).ok())?,
            rows: v.get("rows")?.as_u64().and_then(|n| u16::try_from(n).ok())?,
        }),
        // Anything else — including a hand-crafted `snapshot`/`reportrunstate`
        // — has no representation here, so it can never reach the daemon.
        _ => None,
    }
}

/// Bounds on a browser-requested pty resize (2026-08-01 decision), enforced in
/// [`map_browser_msg`]. Floor: a browser window crushed to nothing (minimized,
/// a backgrounded/`display:none` tab, a mid-layout transient) must not be able
/// to shrink the pty to something degenerate — 10 cols / 4 rows is comfortably
/// below any real split (the layout's own minimum ratio, 0.05, still leaves
/// far more than this on a normal viewport) but well above a 1x1 that would
/// SIGWINCH every full-screen program into repainting garbage. Ceiling: 1000
/// cols / 300 rows is far beyond any real display, so it only rejects a
/// broken/hostile client rather than a legitimate huge monitor.
const RESIZE_MIN_COLS: u16 = 10;
const RESIZE_MAX_COLS: u16 = 1000;
const RESIZE_MIN_ROWS: u16 = 4;
const RESIZE_MAX_ROWS: u16 = 300;

/// Valid `Create` kinds. A pty runs a shell or `amber run <name> [--kind …]`
/// and nothing else — `Create` carries no argv, so this is the entire surface.
const CREATE_KINDS: [&str; 8] = ["shell", "claude", "grok", "codex", "opencode", "hermes", "pi", "muse"];

/// The ONLY mapping from a browser message to daemon control messages
/// (spec §5, widened by the pane-parity pass). `open` is this connection's
/// currently-open session; `sessions` is the daemon's current session set.
///
/// Every arm CONSTRUCTS its `ControlMsg` from validated parts; nothing from
/// the browser is passed through unchecked. By construction there is no path
/// from any browser input to `Snapshot` or `ReportRunState`; `Resize` IS
/// reachable (2026-08-01 decision) but only for a live session and only
/// within [`RESIZE_MIN_COLS`]..=[`RESIZE_MAX_COLS`] /
/// [`RESIZE_MIN_ROWS`]..=[`RESIZE_MAX_ROWS`].
pub fn map_browser_msg(
    msg: &BrowserMsg,
    open: Option<&str>,
    sessions: &[SessionInfo],
) -> Vec<ControlMsg> {
    let live = |n: &str| sessions.iter().any(|s| s.name == n);
    let is_pi = |n: &str| sessions.iter().any(|s| s.name == n && s.kind == "pi");
    let is_agent = |n: &str| {
        sessions.iter().any(|s| {
            s.name == n
                && (s.kind == "claude"
                    || s.kind == "grok"
                    || s.kind == "codex"
                    || s.kind == "opencode"
                    || s.kind == "hermes"
                    || s.kind == "pi"
                    || s.kind == "muse")
        })
    };
    // Exhaustive match: adding a browser message forces a decision here, so a
    // forbidden control can never become reachable by accident.
    match msg {
        // The hub translates the Attach/Detach this produces into starting
        // and stopping the client's PRIVATE viewer attachment (see
        // `viewer`); they are never written to the shared control link.
        BrowserMsg::Open { name, .. } => {
            if !live(name) {
                return Vec::new();
            }
            let mut out = Vec::new();
            if let Some(prev) = open {
                if prev != name {
                    out.push(ControlMsg::Detach { name: prev.to_string() });
                }
            }
            out.push(ControlMsg::Attach { name: name.clone(), raw_client: false, preview: false, resume: None });
            out
        }
        BrowserMsg::Close { name } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::Detach { name: name.clone() }]
        }
        BrowserMsg::Focus { name } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::Focus { name: name.clone() }]
        }
        BrowserMsg::Create { name, cwd, kind, title } => {
            // Grammar first: a name outside it belongs to no workspace, and
            // `s<n>` would shadow the bare-`amber` CLI namespace.
            if mosaic::parse_pane_name(name).is_none()
                || live(name)
                || !CREATE_KINDS.contains(&kind.as_str())
                || !Path::new(cwd).is_dir()
            {
                return Vec::new();
            }
            vec![ControlMsg::Create {
                name: name.clone(),
                cwd: cwd.clone(),
                kind: kind.clone(),
                title: title.clone(),
            }]
        }
        BrowserMsg::SetTitle { name, title } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::SetTitle { name: name.clone(), title: title.clone() }]
        }
        BrowserMsg::Kill { name } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::Kill { name: name.clone() }]
        }
        BrowserMsg::Move { from, to } => {
            if !live(from) || mosaic::parse_pane_name(to).is_none() || live(to) {
                return Vec::new();
            }
            vec![ControlMsg::Rename { from: from.clone(), to: to.clone() }]
        }
        BrowserMsg::Suspend { name } => {
            if !is_agent(name) {
                return Vec::new();
            }
            vec![ControlMsg::Suspend { name: name.clone() }]
        }
        BrowserMsg::Resume { name } => {
            if !is_agent(name) {
                return Vec::new();
            }
            vec![ControlMsg::Resume { name: name.clone() }]
        }
        BrowserMsg::SetProtected { name, protected } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::SetProtected { name: name.clone(), protected: *protected }]
        }
        BrowserMsg::ResolvePause { name, action, since } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::ResolvePause { name: name.clone(), action: *action, since: *since }]
        }
        BrowserMsg::SetMemoryLimit { name, mb } => {
            if !live(name) || mb.is_some_and(|mb| !MEMORY_LIMIT_MB.contains(&mb)) {
                return Vec::new();
            }
            vec![ControlMsg::SetPaneMemoryLimit { name: name.clone(), mb: *mb }]
        }
        BrowserMsg::DumpBacklog { name } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::DumpBacklog { name: name.clone() }]
        }
        BrowserMsg::PiOpen { name } => {
            if !is_pi(name) {
                return Vec::new();
            }
            let mut out = Vec::new();
            // Semantic and terminal modes are mutually exclusive on one pane
            // WebSocket. A malformed/racing client may still send piOpen while
            // its terminal mode is open; release that subscription before the
            // semantic mode is recorded, without ever attaching the PTY.
            if let Some(previous) = open {
                out.push(ControlMsg::Detach { name: previous.to_string() });
            }
            out.extend([
                ControlMsg::WatchPiEvents { version: 1 },
                ControlMsg::PiBridgeCommand { name: name.clone(), command: amber_core::proto::PiCommand::Snapshot },
            ]);
            out
        }
        BrowserMsg::PiClose { .. } => Vec::new(),
        BrowserMsg::PiPrompt { name, message, delivery } => {
            if !is_pi(name) || message.trim().is_empty() || message.len() > proto::PI_PROMPT_MAX_BYTES {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand {
                name: name.clone(),
                command: amber_core::proto::PiCommand::Prompt {
                    message: message.clone(),
                    delivery: *delivery,
                },
            }]
        }
        BrowserMsg::PiPromptWithAttachments { name, request_id, message, delivery, attachments } => {
            let command = amber_core::proto::PiCommand::PromptWithAttachments {
                request_id: request_id.clone(),
                message: message.clone(),
                delivery: *delivery,
                attachments: attachments.clone(),
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiUploadBegin { name, request_id, filename, mime_type, size } => {
            let command = amber_core::proto::PiCommand::UploadBegin {
                request_id: request_id.clone(), filename: filename.clone(),
                mime_type: mime_type.clone(), size: *size,
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiUploadChunk { name, request_id, attachment_id, offset, data } => {
            let command = amber_core::proto::PiCommand::UploadChunk {
                request_id: request_id.clone(), attachment_id: attachment_id.clone(),
                offset: *offset, data: data.clone(),
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiUploadFinish { name, request_id, attachment_id } => {
            let command = amber_core::proto::PiCommand::UploadFinish {
                request_id: request_id.clone(), attachment_id: attachment_id.clone(),
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiUploadCancel { name, request_id, attachment_id } => {
            let command = amber_core::proto::PiCommand::UploadCancel {
                request_id: request_id.clone(), attachment_id: attachment_id.clone(),
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiSubagentStatus { name, request_id } => {
            let command = amber_core::proto::PiCommand::SubagentStatus { request_id: request_id.clone() };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiSubagentTranscript { name, request_id, run_id, index } => {
            let command = amber_core::proto::PiCommand::SubagentTranscript {
                request_id: request_id.clone(), run_id: run_id.clone(), index: *index,
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiSubagentControl { name, request_id, action, run_id, child_id, index, message } => {
            let command = amber_core::proto::PiCommand::SubagentControl {
                request_id: request_id.clone(), action: *action, run_id: run_id.clone(),
                child_id: child_id.clone(), index: *index, message: message.clone(),
            };
            if !is_pi(name) || proto::validate_pi_command(&command).is_err() {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand { name: name.clone(), command }]
        }
        BrowserMsg::PiAbort { name } => {
            if !is_pi(name) {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand {
                name: name.clone(),
                command: amber_core::proto::PiCommand::Abort,
            }]
        }
        BrowserMsg::PiThinking { name, level } => {
            if !is_pi(name)
                || !matches!(level.as_str(), "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
            {
                return Vec::new();
            }
            vec![ControlMsg::PiBridgeCommand {
                name: name.clone(),
                command: amber_core::proto::PiCommand::SetThinkingLevel { level: level.clone() },
            }]
        }
        // Release carries no authority of its own: the Hub turns it into a
        // restore `Resize` built by this same function, so a browser can never
        // name a geometry through it.
        BrowserMsg::Release => Vec::new(),
        BrowserMsg::ListClosed => vec![ControlMsg::ListClosed],
        BrowserMsg::ReopenClosed { id, name } => {
            if !closed_id_ok(id) || mosaic::parse_pane_name(name).is_none() || live(name) {
                return Vec::new();
            }
            vec![ControlMsg::ReopenClosed { id: id.clone(), name: name.clone() }]
        }
        // The hub puts its own number in: all browsers share one connection.
        BrowserMsg::Tasks { id, open, history } => {
            let listed = sessions.iter().map(|s| &s.name).filter(|name| open.contains(name));
            vec![ControlMsg::GetTasks {
                request_id: *id,
                open: listed.cloned().collect(),
                history: *history,
            }]
        }
        BrowserMsg::TaskAction { id, name, pid, start_time, whole_tree, action } => {
            if !live(name) {
                return Vec::new();
            }
            vec![ControlMsg::TaskAction {
                request_id: *id,
                pane: name.clone(),
                pid: *pid,
                start_time: *start_time,
                whole_tree: *whole_tree,
                action: *action,
            }]
        }
        BrowserMsg::ForgetClosed { id } => {
            if !closed_id_ok(id) {
                return Vec::new();
            }
            vec![ControlMsg::ForgetClosed { id: id.clone() }]
        }
        BrowserMsg::Resize { name, cols, rows } => {
            if !live(name)
                || !(RESIZE_MIN_COLS..=RESIZE_MAX_COLS).contains(cols)
                || !(RESIZE_MIN_ROWS..=RESIZE_MAX_ROWS).contains(rows)
            {
                return Vec::new();
            }
            vec![ControlMsg::Resize { name: name.clone(), cols: *cols, rows: *rows }]
        }
    }
}

/// Archive ids are 16 random bytes, rendered as 32 lowercase hex characters.
/// Anything else, including a path, is not a closed-session id.
fn closed_id_ok(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

// ---- embedded front-end (spec §7) --------------------------------------

const INDEX_HTML: &[u8] = include_bytes!("../assets/index.html");
const APP_JS: &[u8] = include_bytes!("../assets/app.js");
const STYLE_CSS: &[u8] = include_bytes!("../assets/style.css");
const XTERM_JS: &[u8] = include_bytes!("../assets/xterm.js");
const XTERM_UNICODE_GRAPHEMES_JS: &[u8] = include_bytes!("../assets/xterm-unicode-graphemes.js");
const XTERM_CSS: &[u8] = include_bytes!("../assets/xterm.css");

const CT_HTML: &str = "text/html; charset=utf-8";
const CT_JS: &str = "text/javascript; charset=utf-8";
const CT_CSS: &str = "text/css; charset=utf-8";
const CT_JSON: &str = "application/json";
const CT_MANIFEST: &str = "application/manifest+json";
const CT_PNG: &str = "image/png";
const CT_WASM: &str = "application/wasm";

/// Cache policy for everything except content-hashed public bundle assets:
/// HTML, the manifest/icon, legacy embedded pages, cookies, control/API
/// responses and errors must never be cached (the [`respond`] default).
const CACHE_NO_STORE: &str = "no-store";
/// Cache policy for content-hashed public bundle assets only (`/assets/`
/// files whose name carries a Vite content hash): the URL changes whenever
/// the bytes do, so clients and shared caches may keep them for a year and
/// revalidate never. HTML still points at the current hashes on every load.
const CACHE_IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// The static asset for a path, if any. These are **public**: the QR/URL
/// carries the token in the fragment, which the browser never sends, so only
/// JS on the served page can read it and POST it to `/api/auth`. The assets
/// are embedded, inert and hold no secrets; the security boundary is the data
/// surface (`/api/sessions`, `/ws`), which requires the cookie.
fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "/" | "/index.html" => Some((INDEX_HTML, CT_HTML)),
        "/app.js" => Some((APP_JS, CT_JS)),
        "/style.css" => Some((STYLE_CSS, CT_CSS)),
        "/xterm.js" => Some((XTERM_JS, CT_JS)),
        "/xterm-unicode-graphemes.js" => Some((XTERM_UNICODE_GRAPHEMES_JS, CT_JS)),
        "/xterm.css" => Some((XTERM_CSS, CT_CSS)),
        _ => None,
    }
}

// ---- token + cookie session auth (spec §3) -----------------------------

/// Token file name inside the state dir, mode 0600.
pub const TOKEN_FILE: &str = "web-token";
/// Cookie carrying the browser's post-exchange session id.
pub const COOKIE_NAME: &str = "amber_web";
/// Failed `/api/auth` attempts per IP before the endpoint stops answering.
pub const AUTH_MAX_FAILS: u32 = 8;
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const AUTH_FAIL_DELAY: Duration = Duration::from_millis(300);

/// 32 bytes from the platform CSPRNG, encoded for URLs and cookies.
fn random_token() -> std::io::Result<String> {
    let mut buf = [0u8; 32];
    crate::platform::random_bytes(&mut buf)?;
    Ok(base64url(&buf))
}

/// Load the web token from `<root>/web-token`, creating it (mode 0600) if it
/// is missing/empty or `regenerate` is set (`amber web --new-token`).
pub fn load_or_create_token(root: &Path, regenerate: bool) -> anyhow::Result<String> {
    load_or_create_secret(root, TOKEN_FILE, regenerate)
}

/// Mint-or-read a 0600 random token under an arbitrary state-root filename.
///
/// The web token is one caller; the router has its own file with the same
/// discipline, and duplicating this platform dance is how one of the two
/// quietly loses the privacy check.
pub fn load_or_create_secret(
    root: &Path,
    file: &str,
    regenerate: bool,
) -> anyhow::Result<String> {
    let path = root.join(file);
    #[cfg(windows)]
    {
        std::fs::create_dir_all(root)?;
        let candidate = random_token()?;
        let stored = crate::platform::load_or_create_user_private(&path, candidate.as_bytes(), regenerate)?;
        let token = String::from_utf8(stored)?.trim().to_string();
        if token.is_empty() {
            anyhow::bail!("refusing an empty private token at {}", path.display());
        }
        Ok(token)
    }

    #[cfg(unix)]
    {
    if !regenerate {
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let existing = existing.trim().to_string();
            if !existing.is_empty() {
                if !crate::platform::is_user_private(&path)? {
                    anyhow::bail!(
                        "refusing to use {}: it is not private to the current user",
                        path.display()
                    );
                }
                return Ok(existing);
            }
        }
    }
    std::fs::create_dir_all(root)?;
    let token = random_token()?;
    crate::platform::write_user_private(&path, token.as_bytes())?;
    Ok(token)
    }
}


/// Read the token WITHOUT creating one.
///
/// `load_or_create_token` mints a credential as a side effect, which is wrong
/// for a read-only query: `amber ctl web status` must be able to report "no
/// token yet" rather than manufacture one.
pub fn load_token(root: &Path) -> Option<String> {
    read_secret(root, TOKEN_FILE)
}

/// Replace a 0600 state-root secret file.
pub fn write_secret(root: &Path, file: &str, bytes: &[u8]) -> anyhow::Result<()> {
    crate::platform::write_user_private(&root.join(file), bytes)
}

/// Read a 0600 state-root secret without ever creating one.
pub fn read_secret(root: &Path, file: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let raw = crate::platform::read_user_private(&root.join(file)).ok()??;
        let trimmed = std::str::from_utf8(&raw).ok()?.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    #[cfg(unix)]
    {
    let raw = std::fs::read_to_string(root.join(file)).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
    }
}

/// Optional one-to-one binding between an authenticated gateway identity
/// and this daemon's entire workspace. Never infer access from an email domain
/// or from a forwarded username alone.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Gateway {
    host: String,
    user: String,
    key: String,
}

impl Gateway {
    fn load(root: &Path) -> anyhow::Result<Option<Self>> {
        let path = root.join("web-gateway.json");
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let mut file = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err.into()),
            };
            let meta = file.metadata()?;
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            anyhow::ensure!(
                meta.is_file() && meta.uid() == uid && meta.mode() & 0o777 == 0o600,
                "web-gateway.json must be a private regular file"
            );
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            bytes
        };
        #[cfg(windows)]
        let Some(bytes) = crate::platform::read_user_private(&path)? else { return Ok(None) };
        let gateway: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid web-gateway.json"))?;
        anyhow::ensure!(
            !gateway.host.is_empty() && gateway.host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
                && !gateway.user.trim().is_empty() && gateway.user.trim() == gateway.user
                && gateway.key.len() == 64 && gateway.key.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid gateway host, user or key"
        );
        Ok(Some(gateway))
    }

    fn accepts(&self, peer: IpAddr, req: &Request) -> bool {
        let unique = |name: &str| {
            let mut values = req.headers.iter().filter(|(k, _)| k == name);
            let value = values.next()?.1.as_str();
            values.next().is_none().then_some(value)
        };
        peer.is_loopback()
            && unique("host") == Some(self.host.as_str())
            && unique("x-forwarded-host") == Some(self.host.as_str())
            && unique("x-forwarded-proto") == Some("https")
            && unique("remote-user") == Some(self.user.as_str())
            && unique("x-amber-gateway-key").is_some_and(|key| ct_eq(key.as_bytes(), self.key.as_bytes()))
    }
}

struct Auth {
    gateway: Option<Gateway>,
    token: String,
    /// Live cookie session ids (in memory only — restarting `amber web`
    /// invalidates every browser session, which is the desired blast radius).
    sessions: Mutex<Vec<String>>,
    fails: Mutex<HashMap<std::net::IpAddr, (u32, Instant)>>,
}

impl Auth {
    fn new(token: String) -> Self {
        Auth { gateway: None, token, sessions: Mutex::new(Vec::new()), fails: Mutex::new(HashMap::new()) }
    }

    /// Whether this peer has burned through its failure budget (spec §3.6).
    fn throttled(&self, ip: std::net::IpAddr) -> bool {
        let mut fails = self.fails.lock().unwrap();
        match fails.get(&ip) {
            Some(&(n, at)) if n >= AUTH_MAX_FAILS => {
                if at.elapsed() < AUTH_WINDOW {
                    true
                } else {
                    fails.remove(&ip);
                    false
                }
            }
            _ => false,
        }
    }

    /// Exchange a presented token for a cookie session id. Constant-time
    /// comparison; a failure costs a fixed delay and a counter tick.
    fn authenticate(&self, ip: std::net::IpAddr, body: &[u8]) -> Option<String> {
        let presented = std::str::from_utf8(body).unwrap_or_default().trim();
        if ct_eq(presented.as_bytes(), self.token.as_bytes()) {
            let Ok(id) = random_token() else { return None };
            self.sessions.lock().unwrap().push(id.clone());
            self.fails.lock().unwrap().remove(&ip);
            return Some(id);
        }
        {
            let mut fails = self.fails.lock().unwrap();
            let entry = fails.entry(ip).or_insert((0, Instant::now()));
            if entry.1.elapsed() >= AUTH_WINDOW {
                *entry = (0, Instant::now());
            }
            entry.0 += 1;
        }
        thread::sleep(AUTH_FAIL_DELAY);
        None
    }

    /// Constant-time cookie check, required by every data route and the
    /// WebSocket upgrade.
    fn valid_cookie(&self, req: &Request) -> bool {
        let Some(value) = req.header("cookie").and_then(|h| cookie_value(h, COOKIE_NAME)) else {
            return false;
        };
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .fold(false, |ok, s| ct_eq(s.as_bytes(), value.as_bytes()) | ok)
    }

    /// A gateway request must stand on its own, even if an old browser
    /// cookie is still present. Other requests keep their existing login.
    fn gateway_access(&self, peer: IpAddr, req: &Request) -> Option<bool> {
        let gateway = self.gateway.as_ref()?;
        if req.header("x-amber-gateway-key").is_some()
            || req.header("host") == Some(gateway.host.as_str())
            || req.header("x-forwarded-host") == Some(gateway.host.as_str())
        {
            return Some(gateway.accepts(peer, req));
        }
        None
    }

    fn authorized(&self, peer: IpAddr, req: &Request) -> bool {
        self.gateway_access(peer, req)
            .unwrap_or_else(|| self.valid_cookie(req) || serve_identity_ok(peer, req))
    }
}

/// True when this request was proxied by Tailscale Serve from a user-owned
/// tailnet device.
///
/// Serve strips any client `Tailscale-User-*` and injects its own. Funnel
/// (public) and tagged devices do not get a login header — those still use
/// the fragment token. The peer must be loopback because Serve (and only
/// Serve, after the LAN proxy strips these headers) talks to us on
/// 127.0.0.1.
///
/// `Host` must be the tailnet name too. Serve passes on the browser's own, and
/// it is the one header here that a web page can't set: a page whose name was
/// pointed at 127.0.0.1 can send all the others.
pub fn serve_identity_ok(peer: IpAddr, req: &Request) -> bool {
    if !peer.is_loopback() {
        return false;
    }
    let login = req.header("tailscale-user-login").unwrap_or("").trim();
    if login.is_empty() {
        return false;
    }
    if req.header("x-forwarded-proto") != Some("https") {
        return false;
    }
    let host = req.header("host");
    ts_net_host(host) && req.header("x-forwarded-host").is_none_or(|h| Some(h) == host)
}

/// MagicDNS Serve host: `device.tailnet.ts.net`, optional `:port`.
fn ts_net_host(host: Option<&str>) -> bool {
    let Some(raw) = host else { return false };
    let first = raw.trim().split(',').next().unwrap_or("").trim();
    let host = first
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .map(|(h, _)| h)
        .unwrap_or(first);
    let host = match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.len() <= ".ts.net".len() || host.contains('/') || host.contains('\\') || host.contains(' ')
    {
        return false;
    }
    host.ends_with(".ts.net") && !host.starts_with('.')
}

// ---- the daemon-connection hub -----------------------------------------

/// Per-browser-client outbound queue depth. Terminal output is batched (~16 ms)
/// by the daemon, so a client this far behind is wedged, not merely slow — it
/// is evicted (socket closed) and the phone reconnects. Mirrors the
/// `watchers.rs` bounded-queue + laggard-eviction discipline.
const CLIENT_QUEUE_DEPTH: usize = 512;
/// Per-client queued BYTES (W3), counted payload + [`OUT_OVERHEAD`] per
/// frame, including the frame a writer thread is currently blocked sending
/// (released only when that send completes — see [`Hub::note_out_sent`]).
/// 8 MiB fits every legitimate single frame this server forwards — a 2 MiB
/// ring replay, a Pi event at its 4 MiB cap, a 100-pane sessions snapshot —
/// so the lone-oversize allowance in `try_queue_one` is a progress
/// guarantee, not a path real frames take. Accumulation past the cap
/// evicts only the wedged client; everyone else's queues are untouched.
const CLIENT_QUEUE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Process-wide queued bytes across every browser client (W3). A viewer
/// burst cannot starve control for the rest: past this bound the client
/// that would exceed it is evicted and reconnects cleanly.
const GLOBAL_QUEUE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Per-frame accounting overhead (WS framing + queue node), charged on top
/// of payload length so tiny-frame floods also cost budget.
const OUT_OVERHEAD: usize = 64;
const DAEMON_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// A link that dies sooner than this counts toward leaving `WatchSessions`.
/// The daemon watcher-queue eviction repeats every 3 s (sometimes 6 s). One
/// such drop still resubscribes; two in a row latch the unsubscribe for the
/// rest of this process. A link that lasts this long clears the count, so a
/// single blip does not combine with a later one.
const QUICK_LINK_DROP: Duration = Duration::from_secs(10);
const QUICK_DROPS_BEFORE_SESSION_UNSUBSCRIBE: u8 = 2;
/// Cadence of the pty-geometry refresh (see the call site in [`serve`]).
const GEOMETRY_POLL: Duration = Duration::from_secs(1);
/// Agent plan quota refresh — matches the daemon's own poller interval.
const USAGE_POLL: Duration = Duration::from_secs(60);
const TITLE_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// One queued frame for a browser client. `Arc` so a broadcast clones a
/// pointer, not the payload.
#[derive(Clone, Debug)]
enum Out {
    Text(Arc<String>),
    Binary(Arc<Vec<u8>>),
}

impl Out {
    /// Bytes charged against the queue budgets (W3): payload plus a fixed
    /// per-frame overhead. Reserved BEFORE the frame is copied into the
    /// channel (`try_queue_one`) and released when the writer thread
    /// finishes sending it (`Hub::note_out_sent`).
    fn charge(&self) -> usize {
        let payload = match self {
            Out::Text(t) => t.len(),
            Out::Binary(b) => b.len(),
        };
        payload + OUT_OVERHEAD
    }
}

struct PendingTitle {
    client: u64,
    /// A `Create{title}` confirmation is complete only after both Created and
    /// TitleSet have arrived. SetTitle requests do not need a Created frame.
    created: bool,
    since: Instant,
}

/// A request for the task manager that the daemon hasn't answered.
struct TaskRequest {
    client: u64,
    /// The number the browser gave it.
    id: u64,
    is_action: bool,
    since: Instant,
}

/// How many a browser may have open.
const TASK_REQUESTS_PER_BROWSER: usize = 4;
/// Longer than any client waits. The daemon leaves out answers when it has too
/// much to do.
const TASK_ANSWER_WITHIN: Duration = Duration::from_secs(15);

struct Client {
    id: u64,
    /// The one terminal session this WebSocket has open, if any.
    open: Option<String>,
    /// The one semantic Pi session this socket observes, if any.
    pi: Option<String>,
    tx: SyncSender<Out>,
    /// Bytes currently reserved against this client's queue budget:
    /// everything in the channel plus the frame its writer is sending.
    queued_bytes: usize,
    /// Frames currently reserved (same lifetime as `queued_bytes`).
    queued_msgs: usize,
    /// When the oldest reserved frame was queued; `None` iff the queue is
    /// drained. Reported as queue age in `/api/status` (W3 lifetime bound).
    queued_since: Option<Instant>,
}

impl Client {
    fn new(id: u64, tx: SyncSender<Out>) -> Self {
        Client { id, open: None, pi: None, tx, queued_bytes: 0, queued_msgs: 0, queued_since: None }
    }
}

struct HubInner {
    /// Writer for the single shared daemon (control) connection; `None`
    /// while unreachable or after that link's writer failed/was
    /// disconnected. Frames are queued onto it ([`Hub::write_daemon`]);
    /// the socket itself is owned by its writer thread (W3).
    daemon: Option<upstream::Handle>,
    /// Only a complete Sessions frame on THIS daemon link validates the cache.
    /// Deltas, layout changes and a connected writer alone cannot do that.
    snapshot_received: bool,
    sessions: Vec<SessionInfo>,
    file: mosaic::LayoutFile,
    layout: String,
    layout_dirty: bool,
    clients: Vec<Client>,
    /// Sum of every client's `queued_bytes` (W3 global budget). Maintained
    /// incrementally: added on reserve, released on send-completion, and
    /// subtracted wholesale when a client is removed/evicted.
    total_queued_bytes: usize,
    /// Private per-viewer daemon attachments (W1), keyed by browser client
    /// id — a client opens at most one session at a time. This replaces the
    /// old name-keyed `pending_backlog` set, which delivered viewer B's
    /// replay (and its marker) to viewer A as well.
    viewers: HashMap<u64, viewer::Handle>,
    /// Client ids awaiting a `DumpBacklog` reply, keyed by session name (a
    /// `Frame::Backlog` carries no client id, so this is the only way to
    /// route the one-shot reply back to whoever asked).
    dump_pending: HashMap<String, Vec<u64>>,
    /// Browser title requests awaiting a correlated daemon acknowledgement.
    /// The key is the daemon's normalized `(name, title)` pair; entries are
    /// bounded by `TITLE_ACK_TIMEOUT` and removed when their browser closes.
    title_pending: HashMap<(String, Option<String>), Vec<PendingTitle>>,
    /// Open requests by the number the daemon got.
    task_requests: HashMap<u64, TaskRequest>,
    last_task_request: u64,
    /// Whether the daemon on this link has a task manager.
    task_manager: bool,
    /// Last `Usage` reply, already serialized for `GET /api/usage`. Empty
    /// until the 60 s quota tick has been answered once.
    usage: String,
    /// Pty grids a browser client has taken over, keyed by session name
    /// (spec §2.2). A phone reflows an agent pane to a readable width while it
    /// is looking at it, and the desktop's grid is handed back when it stops.
    borrows: HashMap<String, Borrow>,
}

/// One borrowed pty grid.
#[derive(Debug, Clone, Copy)]
struct Borrow {
    /// The browser client holding it. Only this client's release restores.
    client: u64,
    /// The grid to restore: captured when the client OPENED the session, before
    /// it could resize anything (see [`Hub::note_open`] for why not on resize).
    prior: (u16, u16),
    /// The last grid this client applied. A restore is suppressed unless the
    /// session still matches it — if the desktop re-fit in the meantime, the
    /// desktop is the newer writer and we leave it alone.
    set: Option<(u16, u16)>,
}

/// The single shared CONTROL daemon connection, multiplexed across every
/// browser client, plus the registry of private per-viewer data
/// attachments ([`viewer`]).
pub struct Hub {
    socket: PathBuf,
    root: PathBuf,
    inner: Mutex<HubInner>,
    /// Monotonic viewer generation. A forwarding viewer thread must match
    /// the generation registered under its client id or its bytes are
    /// refused as late data for a replaced viewer (W1).
    next_viewer_generation: AtomicU64,
    /// Monotonic generation of the shared control link's upstream writer.
    /// A writer thread's failure callback may invalidate only the
    /// generation it was spawned for, never its replacement (W3).
    next_upstream_generation: AtomicU64,
    /// Sidecar parsing lives on the one-second poll thread. Cache its bounded
    /// fallback by file identity so a malformed/oversized file is not read,
    /// parsed, and dropped every tick.
    layout_cache: Mutex<mosaic::LayoutCache>,
    next_id: AtomicU64,
    /// When this server came up — the only thing `/api/status` reports that is
    /// not derivable from `HubInner`.
    started: Instant,
}

fn session_json(s: &SessionInfo) -> serde_json::Value {
    let mut out = serde_json::json!({
        "name": s.name,
        "kind": s.kind,
        "cwd": s.cwd,
        "run_state": s.run_state,
        "alive": s.alive,
        // The pty's real winsize. The phone renders AT this geometry and never
        // resizes (spec §4) — a guess would corrupt an alt-screen claude TUI.
        "cols": s.cols,
        "rows": s.rows,
        "slot": s.slot,
        // Manual protection from automatic suspension. Always emitted (like
        // slot/cols/rows) so the web UI can label protected panes; the
        // desktop renderer reads the same field off SessionInfo.
        "protected": s.protected,
        "memory_limit_kb": s.memory_limit_kb,
        "memory_limit_custom": s.memory_limit_custom,
    });
    if let Some(paused) = &s.paused {
        out["paused"] = serde_json::json!(paused);
    }
    // Keep the additive field absent for old/untitled sessions rather than
    // emitting a noisy JSON null. This mirrors SessionInfo's wire shape.
    if let Some(title) = s.title.as_deref() {
        out["title"] = serde_json::Value::String(title.to_string());
    }
    // What tells two panes in the SAME repository apart on the phone, where
    // project, kind and slot are identical for both. Absent outside a repo.
    if let Some(branch) = s.branch.as_deref() {
        out["branch"] = serde_json::Value::String(branch.to_string());
    }
    out
}

impl Hub {
    fn new(socket: PathBuf, root: PathBuf) -> Arc<Self> {
        Arc::new(Hub {
            socket,
            root,
            inner: Mutex::new(HubInner {
                daemon: None,
                snapshot_received: false,
                sessions: Vec::new(),
                file: mosaic::LayoutFile::default(),
                layout: String::new(),
                layout_dirty: false,
                clients: Vec::new(),
                total_queued_bytes: 0,
                viewers: HashMap::new(),
                dump_pending: HashMap::new(),
                title_pending: HashMap::new(),
                task_requests: HashMap::new(),
                last_task_request: 0,
                task_manager: false,
                usage: String::new(),
                borrows: HashMap::new(),
            }),
            layout_cache: Mutex::new(mosaic::LayoutCache::default()),
            next_viewer_generation: AtomicU64::new(0),
            next_upstream_generation: AtomicU64::new(0),
            next_id: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    /// JSON body for `GET /api/usage`: the daemon's cached agent plan quota.
    ///
    /// `{"providers":[]}` until the daemon has answered once — an empty list,
    /// never a fabricated zero. Carries no credential: the daemon does the
    /// provider call and the token never leaves it.
    fn usage_json(&self) -> String {
        let inner = self.inner.lock().unwrap();
        if inner.usage.is_empty() {
            r#"{"providers":[]}"#.to_string()
        } else {
            inner.usage.clone()
        }
    }

    /// JSON body for `GET /api/status`: the operator-facing snapshot behind
    /// `amber ctl web status`.
    ///
    /// Deliberately holds NO secret. The token is a full-authority credential
    /// and this payload is polled every few seconds by the desktop dialog,
    /// piped through IPC, logged and pasted — everything a credential must not
    /// travel in. The tokenised URL comes from `amber ctl web url`, on demand.
    fn status_json(&self, port: u16) -> String {
        let inner = self.inner.lock().unwrap();
        let clients: Vec<serde_json::Value> = inner
            .clients
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "open": c.open,
                    "pi": c.pi,
                    // Phase B (spec §2.2) fills this with the borrowed grid.
                    "borrow": serde_json::Value::Null,
                    // W3 queue accounting: reserved frames/bytes and the
                    // age of the oldest one. Zero/`null` age means drained.
                    "queuedMessages": c.queued_msgs,
                    "queuedBytes": c.queued_bytes,
                    "queuedAgeMs": c.queued_since.map(|t| t.elapsed().as_millis() as u64),
                })
            })
            .collect();
        let upstream = inner.daemon.as_ref().map(|h| h.stats());
        serde_json::json!({
            "port": port,
            "uptime_secs": self.started.elapsed().as_secs(),
            "sessions": inner.sessions.len(),
            "viewers": inner.viewers.len(),
            "queuedBytes": inner.total_queued_bytes,
            // W3 upstream queue: frames/bytes reserved on the shared
            // daemon link (in-flight included) and the oldest one's age.
            // Null age means the writer is drained (or no link).
            "upstreamQueuedMessages": upstream.map_or(0, |s| s.msgs),
            "upstreamQueuedBytes": upstream.map_or(0, |s| s.bytes),
            "upstreamQueuedAgeMs": upstream
                .and_then(|s| s.oldest_age)
                .map(|age| age.as_millis() as u64),
            "clients": clients,
        })
        .to_string()
    }

    /// The HTTP list and the first WebSocket push share the same freshness bit.
    fn sessions_json(&self) -> String {
        let inner = self.inner.lock().unwrap();
        Self::session_snapshot(&inner).to_string()
    }

    /// Whether `name` is a live daemon terminal that can receive a file path.
    /// Shells and agent fallback states receive text, not an executed command.
    /// Reads the Hub's cached daemon session list (refreshed on the 1 s poll),
    /// so no daemon round trip happens on the paste path.
    fn image_paste_target(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let inner = self.inner.lock().unwrap();
        inner
            .sessions
            .iter()
            .any(|s| s.name == name && s.alive)
    }

    fn session_snapshot(inner: &HubInner) -> serde_json::Value {
        let sessions: Vec<_> = inner.sessions.iter().map(session_json).collect();
        let layout: serde_json::Value =
            serde_json::from_str(&inner.layout).unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "sessions": sessions,
            "layout": layout,
            "upstreamFresh": Self::daemon_connected(inner) && inner.snapshot_received,
        })
    }

    fn sessions_msg(inner: &HubInner) -> Out {
        let mut payload = Self::session_snapshot(inner);
        payload["t"] = serde_json::json!("sessions");
        Out::Text(Arc::new(payload.to_string()))
    }

    fn render_layout(file: &mosaic::LayoutFile, sessions: &[SessionInfo]) -> String {
        serde_json::to_string(&mosaic::render(file, sessions)).unwrap_or_else(|_| "null".into())
    }

    fn error_msg(msg: &str) -> Out {
        Out::Text(Arc::new(serde_json::json!({ "t": "error", "msg": msg }).to_string()))
    }

    /// Register a browser client. The returned receiver feeds that client's
    /// dedicated writer thread — the ONLY place a WebSocket is written, so a
    /// multi-MiB `Attach` backlog can never stall the daemon read thread.
    fn add_client(&self) -> (u64, Receiver<Out>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
        let mut inner = self.inner.lock().unwrap();
        inner.clients.push(Client::new(id, tx));
        let initial = Self::sessions_msg(&inner);
        Self::try_queue_one(&mut inner, id, initial);
        if !Self::daemon_connected(&inner) {
            // May have just evicted the newborn client if its first frame
            // somehow failed; `try_queue_one` is a no-op for a missing id.
            let err = Self::error_msg("daemon unreachable");
            Self::try_queue_one(&mut inner, id, err);
        }
        (id, rx)
    }

    fn remove_client(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        let Some(pos) = inner.clients.iter().position(|c| c.id == id) else { return };
        Self::evict_client_locked(&mut inner, pos);
    }

    /// Remove the client at `pos` and release everything it held: its
    /// queued-byte reservation, its grid borrows (exactly once — the
    /// borrow map entry is taken, so a later stale release finds nothing),
    /// its pending title acks, and its private viewer attachment. Shared
    /// by socket-close removal and queue-overflow eviction so the two
    /// paths can never drift apart (W3).
    fn evict_client_locked(inner: &mut HubInner, pos: usize) {
        let client = inner.clients.remove(pos);
        inner.total_queued_bytes =
            inner.total_queued_bytes.saturating_sub(client.queued_bytes);
        // A phone that walks out of Wi-Fi range never sends `release`, so the
        // socket dying IS the release. This is the whole reason the borrow map
        // lives server-side rather than in the shim (spec §2.2).
        Self::release_all(inner, client.id);
        Self::forget_title_client(inner, client.id);
        inner.task_requests.retain(|_, request| request.client != client.id);
        Self::stop_viewer(inner, client.id, None);
    }

    /// Stop `client`'s private viewer attachment, optionally only when it
    /// is attached to `name`. Cancels the generation (late frames from
    /// the dying thread are then refused under the lock) and wakes its
    /// reader by shutting the socket down — a quick syscall, safe to do
    /// inline; the thread itself never writes to the browser from here.
    fn stop_viewer(inner: &mut HubInner, client: u64, name: Option<&str>) {
        let wanted = match name {
            Some(name) => inner
                .viewers
                .get(&client)
                .is_some_and(|h| h.name == name),
            None => inner.viewers.contains_key(&client),
        };
        if wanted {
            if let Some(handle) = inner.viewers.remove(&client) {
                handle.cancel_and_shutdown();
            }
        }
    }

    /// Start (or restart) `client`'s private viewer for `name`,
    /// replacing any existing attachment. Spawning happens under the lock
    /// but the thread's first lock acquisition is its first forward, so
    /// this cannot deadlock; the connect itself runs off-lock.
    fn start_viewer(
        self: &Arc<Self>,
        inner: &mut HubInner,
        client: u64,
        name: &str,
        cursor: Option<BrowserCursor>,
    ) {
        Self::stop_viewer(inner, client, None);
        let generation = self.next_viewer_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let negotiated = cursor.map(|c| viewer::Cursor { epoch: c.epoch, offset: c.offset });
        let (handle, spec) = viewer::new_viewer(client, name, generation, negotiated);
        inner.viewers.insert(client, handle);
        let hub = Arc::clone(self);
        thread::spawn(move || viewer::run(hub, spec));
    }

    /// Forward one frame from a viewer thread — only while that exact
    /// generation is still the registered viewer for the client and the
    /// client still has the session open. Returns false when the viewer
    /// was replaced/cancelled/evicted (the thread then stops).
    fn queue_viewer_out(
        &self,
        client: u64,
        generation: u64,
        name: &str,
        msg: Out,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let current = inner
            .viewers
            .get(&client)
            .is_some_and(|h| h.generation == generation && !h.is_cancelled());
        if !current {
            return false;
        }
        let still_open = inner
            .clients
            .iter()
            .any(|c| c.id == client && c.open.as_deref() == Some(name));
        if !still_open {
            return false;
        }
        Self::try_queue_one(&mut inner, client, msg)
    }

    /// Mark a viewer's replay as delivered (frees its initialization slot).
    fn viewer_replay_done(&self, client: u64, generation: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(handle) = inner.viewers.get_mut(&client) {
            if handle.generation == generation {
                handle.initializing = false;
            }
        }
    }

    /// A viewer thread exiting removes its own registry entry if it is
    /// still the registered generation (teardown may have beaten it to
    /// the removal — either way the entry goes exactly once).
    fn viewer_finished(&self, client: u64, generation: u64) {
        let handle = {
            let mut inner = self.inner.lock().unwrap();
            match inner.viewers.get(&client) {
                Some(h) if h.generation == generation => inner.viewers.remove(&client),
                _ => None,
            }
        };
        if let Some(handle) = handle {
            handle.cancel_and_shutdown();
        }
    }

    /// Whether the shared daemon link has a live writer. A handle whose
    /// writer thread already failed (but whose callback has not taken the
    /// hub lock yet) reads as disconnected, so freshness and the mutation
    /// gate never trust a link that is already known-dead.
    fn daemon_connected(inner: &HubInner) -> bool {
        inner.daemon.as_ref().is_some_and(|h| !h.is_closed())
    }

    /// Queue one frame for the daemon on its single ordered writer (W3).
    /// Never writes to the socket and never blocks while `inner` is held:
    /// the frame is encoded, charged against the upstream bounds
    /// (in-flight included), and enqueued in O(1) bookkeeping. On
    /// overload — or if the writer has already died — the link generation
    /// is invalidated *now*: the handle is taken, freshness is withdrawn
    /// and signalled to browsers, pending dump/title correlations are
    /// dropped, and the writer is disconnected (its thread shuts the
    /// socket down to wake the reader, discards everything unsent, and
    /// exits; nothing is joined here and nothing is ever resent on the
    /// replacement link). With no link at all the frame is dropped, as
    /// before: callers that must not lose a mutation are gated on
    /// freshness upstream of this, and polls simply retry next tick.
    fn write_daemon(inner: &mut HubInner, frame: &Frame) {
        let Some(handle) = inner.daemon.clone() else { return };
        match handle.try_send(frame) {
            Ok(()) => {}
            Err(upstream::SendError::Overloaded) => {
                eprintln!(
                    "amber web: daemon upstream queue overloaded; \
                     disconnecting link without resending queued frames"
                );
                Self::invalidate_upstream_locked(inner, handle.generation());
            }
            Err(upstream::SendError::Closed) => {
                Self::invalidate_upstream_locked(inner, handle.generation());
            }
        }
    }

    /// Tear down upstream generation `generation` if it is still the
    /// registered link. Idempotent across its three triggers (writer
    /// failure callback, overload in [`Hub::write_daemon`], reader-loop
    /// exit in `run_daemon_link`): the first wins, later ones find the
    /// generation gone — or replaced — and do nothing, so a stale writer
    /// can never invalidate its successor. Freshness is withdrawn and
    /// signalled before the writer is disconnected, while the hub lock is
    /// held; disconnect itself is queue bookkeeping + a notify (no I/O,
    /// no join), and the writer thread's socket shutdown is what wakes
    /// the reader half sharing this connection.
    fn invalidate_upstream_locked(inner: &mut HubInner, generation: u64) -> bool {
        let current = inner.daemon.as_ref().map(|h| h.generation()) == Some(generation);
        if !current {
            return false;
        }
        let handle = inner.daemon.take();
        if std::mem::take(&mut inner.snapshot_received) {
            let lost = Out::Text(Arc::new(r#"{"t":"upstream","fresh":false}"#.into()));
            Self::queue(inner, |_| true, lost);
        }
        // A DumpBacklog/TitleSet correlation whose reply rode the dead
        // link will never arrive; dropping it here is the bounded hygiene
        // the reader-loop teardown used to do alone. Nothing is retried.
        inner.dump_pending.clear();
        inner.title_pending.clear();
        for request in std::mem::take(&mut inner.task_requests).into_values() {
            if request.is_action {
                let error = "The connection to Amber was lost. Check whether it worked.";
                Self::answer_task_action(inner, request.client, request.id, 0, Some(error));
            }
        }
        if let Some(handle) = handle {
            handle.disconnect();
        }
        true
    }

    fn answer_task_action(
        inner: &mut HubInner,
        client: u64,
        id: u64,
        reached: u32,
        error: Option<&str>,
    ) {
        let answer = serde_json::json!({
            "t": "task-action-done", "id": id, "reached": reached, "error": error,
        });
        Self::queue(inner, |c| c.id == client, Out::Text(Arc::new(answer.to_string())));
    }

    /// Pass a request for the task manager on, or answer it here when the
    /// daemon can't.
    fn forward_task_request(inner: &mut HubInner, client: u64, control: Option<ControlMsg>, id: u64) {
        let is_action = !matches!(control, Some(ControlMsg::GetTasks { .. }));
        let error = if !Self::daemon_connected(inner) || !inner.snapshot_received {
            Some("Amber isn't connected right now. Nothing was done.")
        } else if !inner.task_manager {
            if !is_action {
                let answer = serde_json::json!({ "t": "tasks", "id": id, "unavailable": true });
                Self::queue(inner, |c| c.id == client, Out::Text(Arc::new(answer.to_string())));
            }
            Some("This version of Amber has no task manager yet.")
        } else if control.is_none() {
            Some("That pane is closed.")
        } else {
            None
        };
        let Some(mut control) = control.filter(|_| error.is_none()) else {
            // A list is asked for again anyway.
            if is_action {
                Self::answer_task_action(inner, client, id, 0, error);
            }
            return;
        };
        inner.task_requests.retain(|_, request| request.since.elapsed() < TASK_ANSWER_WITHIN);
        let open = inner.task_requests.values().filter(|request| request.client == client).count();
        if open >= TASK_REQUESTS_PER_BROWSER {
            if is_action {
                let error = Some("Amber is busy right now. Nothing was done.");
                Self::answer_task_action(inner, client, id, 0, error);
            }
            return;
        }
        inner.last_task_request += 1;
        let number = inner.last_task_request;
        if let ControlMsg::GetTasks { request_id, .. } | ControlMsg::TaskAction { request_id, .. } =
            &mut control
        {
            *request_id = number;
        }
        let request = TaskRequest { client, id, is_action, since: Instant::now() };
        inner.task_requests.insert(number, request);
        Self::write_daemon(inner, &Frame::Control(control));
    }

    fn prune_title_pending(inner: &mut HubInner) {
        inner.title_pending.retain(|_, requests| {
            requests.retain(|request| request.since.elapsed() < TITLE_ACK_TIMEOUT);
            !requests.is_empty()
        });
    }

    /// Remember a browser operation that expects a title acknowledgement. The
    /// daemon applies the canonical trim/validation, so correlation uses that
    /// normalized title rather than arbitrary browser whitespace.
    fn track_title_pending(
        inner: &mut HubInner,
        client: u64,
        name: &str,
        title: Option<&String>,
        requires_created: bool,
    ) {
        let Ok(normalized) = SessionManager::validate_title(title.map(String::as_str)) else {
            return;
        };
        Self::prune_title_pending(inner);
        let requests = inner
            .title_pending
            .entry((name.to_string(), normalized))
            .or_default();
        if requests.iter().any(|request| request.client == client) {
            return;
        }
        requests.push(PendingTitle {
            client,
            created: !requires_created,
            since: Instant::now(),
        });
    }

    fn forget_title_client(inner: &mut HubInner, client: u64) {
        inner.title_pending.retain(|_, requests| {
            requests.retain(|request| request.client != client);
            !requests.is_empty()
        });
    }

    /// Forward a Created ack only to title-bearing browser creates. The title
    /// request remains pending until its matching TitleSet arrives.
    fn title_created_ack(inner: &mut HubInner, name: &str) {
        Self::prune_title_pending(inner);
        let mut clients = Vec::new();
        for ((pending_name, _), requests) in &mut inner.title_pending {
            if pending_name != name {
                continue;
            }
            for request in requests.iter_mut().filter(|request| !request.created) {
                request.created = true;
                clients.push(request.client);
            }
        }
        clients.sort_unstable();
        clients.dedup();
        let out = Out::Text(Arc::new(
            serde_json::json!({ "t": "created", "name": name }).to_string(),
        ));
        for client in clients {
            Self::queue(inner, |candidate| candidate.id == client, out.clone());
        }
    }

    /// Forward a TitleSet ack only to clients that submitted the same
    /// normalized `(name, title)` request. A Create title also requires the
    /// preceding Created ack, preserving the daemon's documented order.
    fn title_set_ack(inner: &mut HubInner, name: String, title: Option<String>) {
        Self::prune_title_pending(inner);
        let key = (name.clone(), title.clone());
        let Some(requests) = inner.title_pending.remove(&key) else {
            return;
        };
        let mut remaining = Vec::new();
        let mut clients = Vec::new();
        for request in requests {
            if request.created {
                clients.push(request.client);
            } else {
                remaining.push(request);
            }
        }
        if !remaining.is_empty() {
            inner.title_pending.insert(key, remaining);
        }
        clients.sort_unstable();
        clients.dedup();
        let out = Out::Text(Arc::new(
            serde_json::json!({ "t": "titleSet", "name": name, "title": title }).to_string(),
        ));
        for client in clients {
            Self::queue(inner, |candidate| candidate.id == client, out.clone());
        }
    }

    /// Activity / memory / pressure are chrome for the one control socket.
    /// A pane socket (and a Pi semantic socket) ignores them, but they were
    /// queued there anyway — ~20 small frames a second per open terminal.
    /// That filled the bounded queue on a slow phone and the eviction closed
    /// the socket, which the client treats as a fresh attach and a terminal
    /// reset. The legacy single-socket UI also ignores these `t`s.
    fn wants_ui_telemetry(client: &Client) -> bool {
        client.open.is_none() && client.pi.is_none()
    }

    /// Queue `msg` to every client matching `want`, evicting any whose queue
    /// is full (frames, per-client bytes, or global bytes) or whose writer
    /// thread is gone. Never blocks: the byte budget is RESERVED before
    /// the frame is copied into the channel and released by the writer
    /// thread when its send completes ([`Hub::note_out_sent`]), so a slow
    /// viewer holds budget — and then gets evicted — instead of stalling
    /// the daemon read thread or any other client's queue (W3).
    fn queue(inner: &mut HubInner, want: impl Fn(&Client) -> bool, msg: Out) {
        let ids: Vec<u64> = inner
            .clients
            .iter()
            .filter(|c| want(c))
            .map(|c| c.id)
            .collect();
        for id in ids {
            Self::try_queue_one(inner, id, msg.clone());
        }
    }

    /// Reserve budget for `msg` on client `id` and enqueue it, or evict
    /// that client (releasing its borrow/viewer/reservations exactly once)
    /// when a bound is exceeded. Returns whether the frame was queued.
    /// A single frame larger than the per-client cap is still admitted
    /// onto an EMPTY queue — it is the only way a legitimate maximum-size
    /// frame can make progress, and the NEXT frame will evict if the
    /// client has not drained by then. The global cap has no such
    /// allowance.
    fn try_queue_one(inner: &mut HubInner, id: u64, msg: Out) -> bool {
        let Some(pos) = inner.clients.iter().position(|c| c.id == id) else {
            return false;
        };
        let charge = msg.charge();
        let (reason, admitted) = {
            let c = &inner.clients[pos];
            if c.queued_msgs >= CLIENT_QUEUE_DEPTH {
                ("queue full (messages)", false)
            } else if inner.total_queued_bytes + charge > GLOBAL_QUEUE_MAX_BYTES {
                ("queue full (global bytes)", false)
            } else if c.queued_msgs > 0
                && c.queued_bytes + charge > CLIENT_QUEUE_MAX_BYTES
            {
                ("queue full (client bytes)", false)
            } else {
                ("", true)
            }
        };
        if !admitted {
            eprintln!(
                "amber web: evicting slow client {id}: {reason} \
                 ({} messages, {} bytes queued)",
                inner.clients[pos].queued_msgs, inner.clients[pos].queued_bytes
            );
            Self::evict_client_locked(inner, pos);
            return false;
        }
        match inner.clients[pos].tx.try_send(msg) {
            Ok(()) => {
                let c = &mut inner.clients[pos];
                if c.queued_msgs == 0 {
                    c.queued_since = Some(Instant::now());
                }
                c.queued_msgs += 1;
                c.queued_bytes += charge;
                inner.total_queued_bytes += charge;
                true
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                // Channel accounting disagrees with our counters (writer
                // died): trust the channel and evict.
                eprintln!("amber web: evicting client {id}: writer gone or channel full");
                Self::evict_client_locked(inner, pos);
                false
            }
        }
    }

    /// Release one frame's reservation after its writer-thread send
    /// completed (successfully or not — the client is being torn down
    /// either way after a failed send, and its remaining reservation is
    /// subtracted wholesale at removal). No-op when the client is already
    /// gone: eviction already subtracted its full reservation, so
    /// subtracting again here would underflow the global total.
    fn note_out_sent(&self, id: u64, out: &Out) {
        let charge = out.charge();
        let mut inner = self.inner.lock().unwrap();
        let Some(c) = inner.clients.iter_mut().find(|c| c.id == id) else { return };
        c.queued_bytes = c.queued_bytes.saturating_sub(charge);
        c.queued_msgs = c.queued_msgs.saturating_sub(1);
        if c.queued_msgs == 0 {
            c.queued_since = None;
        }
        inner.total_queued_bytes = inner.total_queued_bytes.saturating_sub(charge);
    }

    /// Record the grid a session had BEFORE a browser client could touch it.
    ///
    /// Called from the `Open` handler, and deliberately NOT from `Resize`
    /// (spec §2.2.1). `HubInner::sessions` refreshes on the 1 s daemon poll
    /// while the browser's own resize debounce is 300 ms, so two resizes fit
    /// inside one poll window: capturing on the second one would record the
    /// PHONE's grid as `prior`, and the restore would silently leave the
    /// desktop at ~46 columns — exactly the failure borrowing exists to
    /// prevent, and one that would present as a test that passes or fails on
    /// timing. A client's `open` is set before any resize can arrive on its
    /// socket, so capturing here removes the race by construction.
    fn note_open(inner: &mut HubInner, id: u64, name: &str) {
        if inner.borrows.contains_key(name) {
            return;
        }
        let Some(info) = inner.sessions.iter().find(|s| s.name == name) else { return };
        if info.cols == 0 || info.rows == 0 {
            return;
        }
        inner
            .borrows
            .insert(name.to_string(), Borrow { client: id, prior: (info.cols, info.rows), set: None });
    }

    /// Note the grid a browser client just applied, so a later restore can tell
    /// "still ours" from "the desktop re-fit since".
    fn note_resize(inner: &mut HubInner, id: u64, name: &str, cols: u16, rows: u16) {
        if let Some(b) = inner.borrows.get_mut(name) {
            if b.client == id {
                b.set = Some((cols, rows));
            }
        }
    }

    /// Hand a borrowed grid back.
    ///
    /// Restores ONLY when the session's current grid still equals what this
    /// client set: if the desktop resized in the meantime it is the newer
    /// writer and keeps its geometry. A borrow that never resized anything is
    /// simply dropped. Last writer wins; a restore never clobbers.
    fn release_borrow(inner: &mut HubInner, id: u64, name: &str) {
        let Some(b) = inner.borrows.get(name).copied() else { return };
        if b.client != id {
            return;
        }
        inner.borrows.remove(name);
        let Some(set) = b.set else { return };
        let Some(info) = inner.sessions.iter().find(|s| s.name == name) else { return };
        if (info.cols, info.rows) != set {
            return;
        }
        if (info.cols, info.rows) == b.prior {
            return;
        }
        let restore = ControlMsg::Resize { name: name.to_string(), cols: b.prior.0, rows: b.prior.1 };
        Self::write_daemon(inner, &Frame::Control(restore));
    }

    /// Release every borrow held by a client (socket closed, or it switched
    /// which session it has open).
    fn release_all(inner: &mut HubInner, id: u64) {
        let names: Vec<String> = inner
            .borrows
            .iter()
            .filter(|(_, b)| b.client == id)
            .map(|(n, _)| n.clone())
            .collect();
        for n in names {
            Self::release_borrow(inner, id, &n);
        }
    }

    /// A browser control (JSON text) frame. The ONLY path from browser input
    /// to daemon control messages, via [`map_browser_msg`].
    fn handle_browser(self: &Arc<Self>, id: u64, text: &str) {
        // Unknown `t` / malformed JSON: ignored, never an error that closes.
        let Some(msg) = parse_browser_msg(text) else { return };
        let mut inner = self.inner.lock().unwrap();
        let Some(pos) = inner.clients.iter().position(|c| c.id == id) else { return };
        let previous = inner.clients[pos].open.clone();
        if let BrowserMsg::Tasks { id: number, .. } | BrowserMsg::TaskAction { id: number, .. } = &msg
        {
            let control = map_browser_msg(&msg, None, &inner.sessions).pop();
            Self::forward_task_request(&mut inner, id, control, *number);
            return;
        }
        // A semantic command may target only the Pi session this WebSocket
        // opened. Authentication grants Amber access, not cross-pane message
        // confusion when several phone panes are connected concurrently.
        let command_name = match &msg {
            BrowserMsg::PiPrompt { name, .. }
            | BrowserMsg::PiPromptWithAttachments { name, .. }
            | BrowserMsg::PiUploadBegin { name, .. }
            | BrowserMsg::PiUploadChunk { name, .. }
            | BrowserMsg::PiUploadFinish { name, .. }
            | BrowserMsg::PiUploadCancel { name, .. }
            | BrowserMsg::PiSubagentStatus { name, .. }
            | BrowserMsg::PiSubagentTranscript { name, .. }
            | BrowserMsg::PiSubagentControl { name, .. }
            | BrowserMsg::PiAbort { name }
            | BrowserMsg::PiThinking { name, .. } => Some(name.as_str()),
            _ => None,
        };
        if command_name.is_some_and(|name| inner.clients[pos].pi.as_deref() != Some(name)) {
            let err = Self::error_msg("Pi command does not match this semantic pane");
            Self::queue(&mut inner, |client| client.id == id, err);
            return;
        }
        // During a reconnect old clients may still send a mutation based on
        // cached rows. Keep subscriptions and grid handback available, but
        // never forward such a command to an unverified replacement link.
        if Self::daemon_connected(&inner)
            && !inner.snapshot_received
            && !matches!(
                msg,
                BrowserMsg::Open { .. }
                    | BrowserMsg::Close { .. }
                    | BrowserMsg::PiOpen { .. }
                    | BrowserMsg::PiClose { .. }
                    | BrowserMsg::Release
            )
        {
            let err = Self::error_msg("daemon unreachable");
            Self::queue(&mut inner, |c| c.id == id, err);
            return;
        }
        let controls = map_browser_msg(&msg, previous.as_deref(), &inner.sessions);
        if controls.is_empty() {
            // `Release` legitimately maps to no control message — it acts on
            // Hub state only (handled below), so it is not "no such session".
            if !matches!(msg, BrowserMsg::Release | BrowserMsg::PiClose { .. }) {
                let refused_size = matches!(&msg, BrowserMsg::SetMemoryLimit { name, .. }
                    if inner.sessions.iter().any(|s| s.name == *name));
                let err = Self::error_msg(if refused_size {
                    "a limit must be between 512 MiB and 1 TiB"
                } else {
                    "no such session"
                });
                Self::queue(&mut inner, |c| c.id == id, err);
                return;
            }
        }
        // Viewer capacity (W1): refuse the NEW attachment visibly instead
        // of evicting anyone else's. The client's previous open/viewer (if
        // it was switching sessions) stays exactly as it was, so a retry
        // `open` after a slot frees works against unchanged state.
        if matches!(msg, BrowserMsg::Open { .. }) && !viewer::can_start(&inner, id) {
            let err = Self::error_msg("too many viewers; retry shortly");
            Self::queue(&mut inner, |c| c.id == id, err);
            return;
        }
        match &msg {
            BrowserMsg::Create { name, title, .. } if title.is_some() => {
                Self::track_title_pending(&mut inner, id, name, title.as_ref(), true);
            }
            BrowserMsg::SetTitle { name, title } => {
                Self::track_title_pending(&mut inner, id, name, title.as_ref(), false);
            }
            _ => {}
        }
        // Borrow bookkeeping (spec §2.2) BEFORE the open field moves: a client
        // changing which session it looks at releases what it held.
        match &msg {
            BrowserMsg::Open { name, .. } => {
                if previous.as_deref() != Some(name.as_str()) {
                    Self::release_all(&mut inner, id);
                }
                Self::note_open(&mut inner, id, name);
            }
            BrowserMsg::Close { name } => Self::release_borrow(&mut inner, id, name),
            BrowserMsg::Release => Self::release_all(&mut inner, id),
            BrowserMsg::Resize { name, cols, rows } => {
                Self::note_resize(&mut inner, id, name, *cols, *rows)
            }
            _ => {}
        }
        inner.clients[pos].pi = match &msg {
            BrowserMsg::PiOpen { name } => Some(name.clone()),
            BrowserMsg::PiClose { name }
                if inner.clients[pos].pi.as_deref() == Some(name.as_str()) => None,
            _ => inner.clients[pos].pi.clone(),
        };
        inner.clients[pos].open = match &msg {
            BrowserMsg::Open { name, .. } => Some(name.clone()),
            BrowserMsg::Close { .. } | BrowserMsg::PiOpen { .. } => None,
            BrowserMsg::Focus { .. }
            | BrowserMsg::Create { .. }
            | BrowserMsg::SetTitle { .. }
            | BrowserMsg::Kill { .. }
            | BrowserMsg::Move { .. }
            | BrowserMsg::Suspend { .. }
            | BrowserMsg::Resume { .. }
            | BrowserMsg::SetProtected { .. }
            | BrowserMsg::ResolvePause { .. }
            | BrowserMsg::SetMemoryLimit { .. }
            | BrowserMsg::DumpBacklog { .. }
            | BrowserMsg::PiClose { .. }
            | BrowserMsg::PiPrompt { .. }
            | BrowserMsg::PiPromptWithAttachments { .. }
            | BrowserMsg::PiUploadBegin { .. }
            | BrowserMsg::PiUploadChunk { .. }
            | BrowserMsg::PiUploadFinish { .. }
            | BrowserMsg::PiUploadCancel { .. }
            | BrowserMsg::PiSubagentStatus { .. }
            | BrowserMsg::PiSubagentTranscript { .. }
            | BrowserMsg::PiSubagentControl { .. }
            | BrowserMsg::PiAbort { .. }
            | BrowserMsg::PiThinking { .. }
            | BrowserMsg::Release
            | BrowserMsg::ListClosed
            | BrowserMsg::ReopenClosed { .. }
            | BrowserMsg::ForgetClosed { .. }
            | BrowserMsg::Tasks { .. }
            | BrowserMsg::TaskAction { .. }
            | BrowserMsg::Resize { .. } => previous,
        };
        for control in controls {
            match control {
                // Terminal attachments are PRIVATE per viewer (W1): an
                // Attach starts this client's own daemon connection and a
                // Detach stops exactly that viewer's — neither is written
                // to the shared control link, and neither can affect any
                // other viewer's stream. The cursor rides along only when
                // the browser negotiated one on this `open`.
                ControlMsg::Attach { name, .. } => {
                    let cursor = match &msg {
                        BrowserMsg::Open { cursor, .. } => *cursor,
                        _ => None,
                    };
                    self.start_viewer(&mut inner, id, &name, cursor);
                }
                ControlMsg::Detach { name } => {
                    Self::stop_viewer(&mut inner, id, Some(&name));
                }
                // Correlate this client to the ONE-SHOT Backlog reply the
                // daemon will send for a DumpBacklog — `on_frame`'s
                // `Frame::Backlog` arm has no other way to know who asked.
                // (Pty `Data` needs no such correlation any more: it only
                // ever arrives on a viewer's own connection now.)
                ControlMsg::DumpBacklog { name } => {
                    inner.dump_pending.entry(name.clone()).or_default().push(id);
                    Self::write_daemon(
                        &mut inner,
                        &Frame::Control(ControlMsg::DumpBacklog { name }),
                    );
                }
                other => Self::write_daemon(&mut inner, &Frame::Control(other)),
            }
        }
    }

    /// A browser BINARY frame: raw input for that client's open session.
    /// Ignored when nothing is open.
    fn input(&self, id: u64, bytes: Vec<u8>) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.snapshot_received {
            return;
        }
        let Some(session) = inner
            .clients
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.open.clone())
        else {
            return;
        };
        Self::write_daemon(&mut inner, &Frame::Data { session, bytes });
    }

    /// One frame from the daemon. Runs on the SHARED read thread, so it only
    /// ever `try_send`s into bounded per-client queues — never a socket write.
    fn on_frame(&self, frame: Frame) {
        let mut inner = self.inner.lock().unwrap();
        match frame {
            // Terminal bytes never arrive on the shared CONTROL link any
            // more: each viewer owns a private daemon connection (`viewer`).
            // A Data frame here would be stray/legacy noise — drop it
            // rather than broadcast it name-wide, which is exactly the
            // cross-viewer leak W1 removes.
            Frame::Data { .. } => {}
            Frame::Backlog { session, bytes } => {
                // Reply to a browser `DumpBacklog` (spec §3 "Backlog" row) —
                // routed back to whichever client id(s) asked, not by `open`
                // (a `DumpBacklog` needs no Attach and this connection may
                // have nothing open at all).
                let Some(ids) = inner.dump_pending.remove(&session) else { return };
                let marker = Out::Text(Arc::new(
                    serde_json::json!({ "t": "backlogReply", "name": session }).to_string(),
                ));
                let payload = Out::Binary(Arc::new(bytes));
                for id in ids {
                    Self::queue(&mut inner, |c| c.id == id, marker.clone());
                    Self::queue(&mut inner, |c| c.id == id, payload.clone());
                }
            }
            Frame::Control(ControlMsg::Created { name }) => {
                Self::title_created_ack(&mut inner, &name);
            }
            Frame::Control(ControlMsg::TitleSet { name, title }) => {
                Self::title_set_ack(&mut inner, name, title);
            }
            Frame::Control(ControlMsg::Sessions { sessions }) => {
                // Unchanged is the common case for the geometry poll — don't
                // churn every browser with an identical push, UNLESS the
                // sidecar changed underneath us (layout_dirty), since the
                // mosaic depends on the session set even when it's identical.
                if inner.snapshot_received && inner.sessions == sessions && !inner.layout_dirty {
                    return;
                }
                inner.snapshot_received = true;
                inner.layout_dirty = false;
                inner.sessions = sessions;
                inner.layout = Self::render_layout(&inner.file, &inner.sessions);
                let msg = Self::sessions_msg(&inner);
                Self::queue(&mut inner, |_| true, msg);
            }
            Frame::Control(ControlMsg::SessionsChanged { added, removed }) => {
                inner.sessions.retain(|s| {
                    !removed.contains(&s.name) && !added.iter().any(|a| a.name == s.name)
                });
                inner.sessions.extend(added);
                inner.layout = Self::render_layout(&inner.file, &inner.sessions);
                let msg = Self::sessions_msg(&inner);
                Self::queue(&mut inner, |_| true, msg);
            }
            // Cached for the authenticated HTTP route, never pushed at a
            // browser: quota moves on a scale of minutes and the mosaic push
            // path is for session truth.
            Frame::Control(ControlMsg::Usage { providers }) => {
                inner.usage = serde_json::json!({ "providers": providers }).to_string();
            }
            Frame::Control(ControlMsg::Exit { name, code }) => {
                let msg = Out::Text(Arc::new(
                    serde_json::json!({ "t": "exit", "name": name, "code": code }).to_string(),
                ));
                Self::queue(&mut inner, |c| c.open.as_deref() == Some(name.as_str()), msg);
            }
            Frame::Control(ControlMsg::Error { msg }) => {
                let out = Self::error_msg(&msg);
                Self::queue(&mut inner, |_| true, out);
            }
            Frame::Control(ControlMsg::PiEvent { name, seq, event }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({ "t": "piEvent", "name": name, "seq": seq, "event": event })
                        .to_string(),
                ));
                Self::queue(&mut inner, |c| c.pi.as_deref() == Some(name.as_str()), out);
            }
            Frame::Control(ControlMsg::PiBridgeStatus { name, available }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({ "t": "piStatus", "name": name, "available": available })
                        .to_string(),
                ));
                Self::queue(&mut inner, |c| c.pi.as_deref() == Some(name.as_str()), out);
            }
            // Control socket only. Pane sockets and Pi semantic sockets ignore
            // these frames, but they were still queued there (~20/s per open
            // terminal). That filled the bounded client queue, the hub closed
            // the socket, and the page treated the reconnect as a fresh attach
            // and reset the terminal. The legacy single-socket UI ignores
            // these `t`s as well. Do not widen this back to every client.
            Frame::Control(ControlMsg::Activity { name }) => {
                let out = Out::Text(Arc::new(serde_json::json!({ "t": "activity", "name": name }).to_string()));
                Self::queue(&mut inner, Self::wants_ui_telemetry, out);
            }
            Frame::Control(ControlMsg::MemoryStat { name, rss_kb, growing }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({ "t": "memory", "name": name, "rss_kb": rss_kb, "growing": growing })
                        .to_string(),
                ));
                Self::queue(&mut inner, Self::wants_ui_telemetry, out);
            }
            Frame::Control(ControlMsg::MemoryPressure {
                level,
                current_kb,
                budget_kb,
                blocked,
            }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({
                        "t": "memoryPressure",
                        "level": level,
                        "current_kb": current_kb,
                        "budget_kb": budget_kb,
                        "blocked": blocked,
                    })
                    .to_string(),
                ));
                Self::queue(&mut inner, Self::wants_ui_telemetry, out);
            }
            Frame::Control(ControlMsg::ResourcePressure {
                level,
                causes,
                blocked,
            }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({
                        "t": "resourcePressure",
                        "level": level,
                        "causes": causes,
                        "blocked": blocked,
                    })
                    .to_string(),
                ));
                Self::queue(&mut inner, Self::wants_ui_telemetry, out);
            }
            Frame::Control(ControlMsg::MemoryGuard { kind, name, job, limit_kb, suggested_limit_kb, at }) => {
                let out = Out::Text(Arc::new(
                    serde_json::json!({
                        "t": "memoryGuard",
                        "kind": kind,
                        "name": name,
                        "job": job,
                        "limit_kb": limit_kb,
                        "suggested_limit_kb": suggested_limit_kb,
                        "at": at,
                    })
                    .to_string(),
                ));
                Self::queue(&mut inner, Self::wants_ui_telemetry, out);
            }
            Frame::Control(ControlMsg::ClosedSessions { sessions }) => {
                let rows: Vec<_> = sessions
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "id": row.id,
                            "closedAt": row.closed_at,
                            "name": row.name,
                            "cwd": row.cwd,
                            "kind": row.kind,
                            "title": row.title,
                            "resumable": row.resumable,
                        })
                    })
                    .collect();
                let out = Out::Text(Arc::new(
                    serde_json::json!({ "t": "closedSessions", "sessions": rows }).to_string(),
                ));
                Self::queue(&mut inner, |_| true, out);
            }
            Frame::Control(ControlMsg::Capabilities { features }) => {
                inner.task_manager = features.iter().any(|f| f == proto::FEATURE_TASK_MANAGER);
            }
            Frame::Control(ControlMsg::Tasks { request_id, report }) => {
                let Some(request) = inner.task_requests.remove(&request_id) else { return };
                let answer = serde_json::json!({ "t": "tasks", "id": request.id, "report": report });
                let answer = Out::Text(Arc::new(answer.to_string()));
                Self::queue(&mut inner, |c| c.id == request.client, answer);
            }
            Frame::Control(ControlMsg::TaskActionDone { request_id, reached, error }) => {
                let Some(request) = inner.task_requests.remove(&request_id) else { return };
                Self::answer_task_action(
                    &mut inner, request.client, request.id, reached, error.as_deref(),
                );
            }
            // Other acks (Killed/SessionList/…): nothing the UI needs.
            _ => {}
        }
    }

    fn read_loop(&self, mut stream: LocalReader) {
        let mut decoder = Decoder::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) => {
                    eprintln!("amber web: daemon link closed");
                    return;
                }
                Err(error) => {
                    eprintln!("amber web: daemon link read failed: {error}");
                    return;
                }
                Ok(n) => n,
            };
            decoder.feed(&buf[..n]);
            loop {
                match decoder.next_decoded() {
                    Ok(Some(Decoded::Frame(frame))) => self.on_frame(frame),
                    Ok(Some(Decoded::UndecodableControl(error))) => {
                        eprintln!("amber web: skipping unknown daemon control: {error}");
                    }
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("amber web: daemon frame decode failed: {e}");
                        return;
                    }
                }
            }
        }
    }
}

/// Keep the single daemon connection up, with the app's reconnect discipline
/// (spec §6). A connect that fails is reported as "daemon unreachable". A
/// link that drops after it was up keeps the last session list: publishing
/// `sessions:[]` remounts the UI. The drop this guards against is the daemon
/// watcher queue overflowing one `MemoryStat` per session. After two links
/// that die within [`QUICK_LINK_DROP`], this process stops sending
/// `WatchSessions` so that sweep cannot evict the socket. Pressure watches
/// and the 1 s session poll stay. The unsubscribe latches until amber-web
/// restarts, which is how activity returns after the daemon queue can hold a
/// sweep. Viewer data attachments are independent connections and are NOT
/// touched by a control-link reconnect: mounted terminals keep streaming
/// (read-only freshness rules still gate input/mutations on the control
/// snapshot, exactly as before), and a viewer whose own link drops
/// reconnects itself in `viewer::run`.
fn run_daemon_link(hub: Arc<Hub>) {
    let mut backoff = RECONNECT_MIN;
    let mut quick_drops: u8 = 0;
    let mut watch_sessions = true;
    loop {
        match transport::connect(&hub.socket) {
            Ok(stream) => {
                backoff = RECONNECT_MIN;
                let Ok((read_half, writer)) = stream.into_split() else { continue };
                let _ = writer.set_write_timeout(Some(DAEMON_WRITE_TIMEOUT));
                let connected_at = Instant::now();
                // One ordered writer thread for this connection (W3). Its
                // failure callback invalidates *this* generation only:
                // by the time a wedged write times out and the callback
                // runs, `run_daemon_link` may already have installed the
                // replacement on a fresh generation. The thread is never
                // joined — here or anywhere — so a replacement installs
                // as soon as the reader half exits, while the old writer
                // finishes its bounded write and shuts its socket down.
                let generation =
                    hub.next_upstream_generation.fetch_add(1, Ordering::Relaxed) + 1;
                let weak_hub = Arc::downgrade(&hub);
                let on_failure: upstream::FailureHook = Arc::new(move || {
                    if let Some(hub) = weak_hub.upgrade() {
                        let mut inner = hub.inner.lock().unwrap();
                        Hub::invalidate_upstream_locked(&mut inner, generation);
                    }
                });
                let handle = upstream::Handle::spawn(
                    writer,
                    generation,
                    upstream::Limits::production(DAEMON_WRITE_TIMEOUT),
                    on_failure,
                );
                {
                    let mut inner = hub.inner.lock().unwrap();
                    inner.daemon = Some(handle);
                    // The next full snapshot must be published even if unchanged.
                    inner.snapshot_received = false;
                    // Answered before the sessions, as it's asked first.
                    inner.task_manager = false;
                    Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::GetCapabilities));
                    if watch_sessions {
                        Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::WatchSessions));
                    }
                    Hub::write_daemon(
                        &mut inner,
                        &Frame::Control(ControlMsg::WatchMemoryPressure { version: 2 }),
                    );
                    Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 }));
                    let mut pi_sessions: Vec<String> =
                        inner.clients.iter().filter_map(|c| c.pi.clone()).collect();
                    pi_sessions.sort();
                    pi_sessions.dedup();
                    if !pi_sessions.is_empty() {
                        Hub::write_daemon(
                            &mut inner,
                            &Frame::Control(ControlMsg::WatchPiEvents { version: 1 }),
                        );
                    }
                    for name in pi_sessions {
                        Hub::write_daemon(
                            &mut inner,
                            &Frame::Control(ControlMsg::PiBridgeCommand {
                                name,
                                command: amber_core::proto::PiCommand::Snapshot,
                            }),
                        );
                    }
                    // No terminal re-attach here (W1): viewers hold their
                    // own daemon connections and survive this reconnect
                    // untouched.
                }
                hub.read_loop(read_half);
                if watch_sessions {
                    if connected_at.elapsed() < QUICK_LINK_DROP {
                        quick_drops = quick_drops.saturating_add(1);
                        if quick_drops >= QUICK_DROPS_BEFORE_SESSION_UNSUBSCRIBE {
                            watch_sessions = false;
                            eprintln!(
                                "amber web: daemon link dropped twice within 10s; leaving WatchSessions off so a per-session memory sweep cannot evict this connection"
                            );
                        }
                    } else {
                        quick_drops = 0;
                    }
                }
                {
                    let mut inner = hub.inner.lock().unwrap();
                    // Invalidate immediately, including a quick reconnect
                    // that succeeds before the first failed connection
                    // attempt. Retain the displayed rows and leave old
                    // clients' list shape intact. If this link's writer
                    // already failed, its callback performed this same
                    // generation-checked teardown and queued the lost
                    // signal; the `None` arm only re-applies the bounded
                    // hygiene below to correlations registered since.
                    // A dropped DumpBacklog is not retried, so its
                    // client-side caller times out on its own. Viewer
                    // registrations deliberately SURVIVE: their
                    // attachments are independent connections recovering
                    // on their own threads. The session list and layout
                    // stay: a transient gap must not publish
                    // `sessions:[]`.
                    match inner.daemon.as_ref().map(|h| h.generation()) {
                        Some(current) => {
                            Hub::invalidate_upstream_locked(&mut inner, current);
                        }
                        None => {
                            inner.dump_pending.clear();
                            inner.title_pending.clear();
                        }
                    }
                }
            }
            Err(_) => {
                let mut inner = hub.inner.lock().unwrap();
                let err = Hub::error_msg("daemon unreachable");
                Hub::queue(&mut inner, |_| true, err);
            }
        }
        thread::sleep(backoff);
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

// ---- HTTP / WebSocket server -------------------------------------------

/// Bind the web port. **127.0.0.1 only** (spec §3.1) — no flag exposes
/// another interface; reaching it from a phone goes through `tailscale serve`.
pub fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// Serve until the listener errors. `daemon_socket` is the amber daemon's unix
/// socket; `root` is the state root the app's `ui-layout.json` sidecar lives
/// in (read-only, polled — never written here); `token` is the shared secret
/// from `<state>/web-token`.
pub fn serve(
    listener: TcpListener,
    daemon_socket: PathBuf,
    root: PathBuf,
    token: String,
) -> anyhow::Result<()> {
    let auth = Arc::new(Auth { gateway: Gateway::load(&root)?, ..Auth::new(token) });
    let hub = Hub::new(daemon_socket, root);
    {
        let hub = Arc::clone(&hub);
        thread::spawn(move || run_daemon_link(hub));
    }
    // Geometry poll. `SessionInfo.cols/rows` is the pty's live winsize, and the
    // phone must render at it (spec §4 — it may never resize). A `Resize` from
    // the desktop app broadcasts NO SessionsChanged, so the cache would go
    // stale and the phone would paint an alt-screen TUI onto the wrong grid.
    // A 1 s `ListSessionsDetailed` (one tiny control frame) refreshes it; the
    // reply only reaches browsers when the set actually changed. The same tick
    // also re-reads the `ui-layout.json` sidecar — file IO happens ONLY here,
    // never on the shared daemon read thread (`on_frame`), which just re-renders
    // the cached `LayoutFile` when the session set changes.
    // ponytail: polling here, not a new daemon broadcast — a divider drag emits
    // resizes far faster than the bounded watcher queue should carry.
    {
        let hub = Arc::clone(&hub);
        thread::spawn(move || loop {
            thread::sleep(GEOMETRY_POLL);
            let file = hub.layout_cache.lock().unwrap().load(&hub.root);
            let mut inner = hub.inner.lock().unwrap();
            Hub::prune_title_pending(&mut inner);
            let rendered = Hub::render_layout(&file, &inner.sessions);
            if rendered != inner.layout {
                inner.layout = rendered;
                inner.layout_dirty = true;
            }
            inner.file = file;
            if Hub::daemon_connected(&inner) {
                Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::ListSessionsDetailed));
            }
        });
    }
    // Agent plan quota. Its own tick, deliberately far slower than the 1 s
    // session poll: the daemon refreshes at 60 s and its answer crosses the
    // network to the providers, so asking faster only re-reads a cache.
    {
        let hub = Arc::clone(&hub);
        thread::spawn(move || loop {
            {
                let mut inner = hub.inner.lock().unwrap();
                if Hub::daemon_connected(&inner) {
                    Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::GetUsage));
                }
            }
            thread::sleep(USAGE_POLL);
        });
    }
    // The honest port is the one actually bound — the tests bind port 0, and a
    // caller-supplied argument would report a lie.
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let hub = Arc::clone(&hub);
        let auth = Arc::clone(&auth);
        thread::spawn(move || {
            if let Err(e) = handle_conn(stream, &hub, &auth, port) {
                eprintln!("amber web: connection error: {e}");
            }
        });
    }
    Ok(())
}

/// Write a complete response and let the connection close (no keep-alive:
/// every browser request here is one-shot, and the WebSocket is the long-lived
/// path).
fn respond(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    extra: &[String],
    body: &[u8],
) -> std::io::Result<()> {
    respond_inner(stream, status, ctype, extra, body, CACHE_NO_STORE, false)
}

/// Write a response with an explicit cache policy and optional HEAD
/// semantics (headers carry the representation length, no body is written).
/// Only the static bundle routes use this; everything else keeps the
/// `no-store` default of [`respond`].
fn respond_inner(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    extra: &[String],
    body: &[u8],
    cache_control: &str,
    head_only: bool,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\
         Cache-Control: {cache_control}\r\nX-Content-Type-Options: nosniff\r\n",
        body.len()
    );
    if !ctype.is_empty() {
        head.push_str(&format!("Content-Type: {ctype}\r\n"));
    }
    for e in extra {
        head.push_str(e);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn browser_err(stream: &mut TcpStream, err: browser_ops::OpsError) -> std::io::Result<()> {
    let status = match err.status {
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        502 => "502 Bad Gateway",
        503 => "503 Service Unavailable",
        _ if err.status >= 500 => "500 Internal Server Error",
        _ => "400 Bad Request",
    };
    let (_, body) = browser_ops::json_err(&err);
    respond(stream, status, CT_JSON, &[], body.as_bytes())
}

fn browser_request_id(hub: &Hub) -> String {
    format!("web-{}", hub.next_id.fetch_add(1, Ordering::Relaxed))
}

fn router_err(stream: &mut TcpStream, err: router_ops::OpsError) -> std::io::Result<()> {
    let status = match err.status {
        400 => "400 Bad Request",
        404 => "404 Not Found",
        501 => "501 Not Implemented",
        502 => "502 Bad Gateway",
        503 => "503 Service Unavailable",
        _ if err.status >= 500 => "500 Internal Server Error",
        _ => "400 Bad Request",
    };
    let body = serde_json::json!({ "ok": false, "error": err.message }).to_string();
    respond(stream, status, CT_JSON, &[], body.as_bytes())
}

/// `POST /api/clipboard-image?name=<session>` — remote clipboard image paste.
///
/// The head was already read (auth, origin, session and `Content-Length` all
/// live there), so every rejection below fires BEFORE the multi-MiB body is
/// read — a phone on a slow tailnet must not upload 16 MiB to learn its
/// cookie expired. `body_prefix` is whatever body bytes already arrived with
/// the head. Responds `{"ok":true,"path":…}` with the 0600 host temp file the
/// renderer pastes as text (see the module section above for why a path).
fn handle_clipboard_image(
    mut stream: TcpStream,
    head: Head,
    body_prefix: &[u8],
    hub: &Arc<Hub>,
    auth: &Arc<Auth>,
    peer: IpAddr,
) -> anyhow::Result<()> {
    let err = |msg: &str| serde_json::json!({ "ok": false, "error": msg }).to_string();
    // `authorized`/`origin_ok` read headers only, so an empty-body probe is
    // an exact early check (the full body is unread by design here).
    let probe = Request {
        method: head.method,
        path: head.path,
        headers: head.headers,
        body: Vec::new(),
    };
    if !auth.authorized(peer, &probe) {
        return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
    }
    if !origin_ok(
        probe.header("origin"),
        probe.header("host"),
        probe.header("x-forwarded-host"),
    ) {
        return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
    }
    let (_, query) = probe.path.split_once('?').unwrap_or((probe.path.as_str(), ""));
    let name = router_ops::query_param(query, "name").unwrap_or("");
    if !hub.image_paste_target(name) {
        let out = err("no such image-paste session");
        return Ok(respond(&mut stream, "404 Not Found", CT_JSON, &[], out.as_bytes())?);
    }
    let content_len: usize = match probe.header("content-length").and_then(|v| v.parse().ok()) {
        Some(n) if n >= 1 => n,
        _ => {
            let out = err("missing or invalid Content-Length");
            return Ok(respond(&mut stream, "400 Bad Request", CT_JSON, &[], out.as_bytes())?);
        }
    };
    if content_len > MAX_CLIPBOARD_IMAGE_BYTES {
        let out = err("image exceeds the 16 MiB limit");
        return Ok(respond(&mut stream, "413 Payload Too Large", CT_JSON, &[], out.as_bytes())?);
    }
    let mut body: Vec<u8> = Vec::with_capacity(content_len);
    body.extend_from_slice(body_prefix.get(..content_len.min(body_prefix.len())).unwrap_or(&[]));
    let mut chunk = [0u8; 8192];
    while body.len() < content_len {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            let out = err("connection closed before the image arrived");
            return Ok(respond(&mut stream, "400 Bad Request", CT_JSON, &[], out.as_bytes())?);
        }
        body.extend_from_slice(&chunk[..n.min(content_len - body.len())]);
    }
    let Some(ext) = image_ext_for_magic(&body) else {
        let out = err("unsupported image type; use PNG, JPEG, GIF or WebP");
        return Ok(respond(&mut stream, "400 Bad Request", CT_JSON, &[], out.as_bytes())?);
    };
    let dir = clipboard_image_dir();
    sweep_clipboard_images(&dir);
    if count_clipboard_images(&dir) >= CLIPBOARD_IMAGE_MAX_FILES {
        let out = err("too many pending clipboard images; try again later");
        return Ok(respond(&mut stream, "429 Too Many Requests", CT_JSON, &[], out.as_bytes())?);
    }
    let path = match write_clipboard_image_in(&dir, ext, &body) {
        Ok(p) => p,
        Err(e) => {
            let out = err(&format!("could not store the image: {e}"));
            return Ok(respond(&mut stream, "500 Internal Server Error", CT_JSON, &[], out.as_bytes())?);
        }
    };
    let Some(path_str) = path.to_str() else {
        let _ = std::fs::remove_file(&path);
        let out = err("could not store the image");
        return Ok(respond(&mut stream, "500 Internal Server Error", CT_JSON, &[], out.as_bytes())?);
    };
    let out = serde_json::json!({ "ok": true, "path": path_str }).to_string();
    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
}

fn handle_conn(
    mut stream: TcpStream,
    hub: &Arc<Hub>,
    auth: &Arc<Auth>,
    port: u16,
) -> anyhow::Result<()> {
    let peer = stream.peer_addr()?.ip();
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    // Authorize uploads from headers before accepting their larger bodies.
    let head = loop {
        if let Some(head) = parse_head(&buf)? {
            break head;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head_path = head.path.split_once('?').map(|(p, _)| p).unwrap_or(head.path.as_str());
    if head.method == "POST" && head_path == "/api/clipboard-image" {
        let prefix = buf.get(head.body_start..).unwrap_or(&[]);
        return handle_clipboard_image(stream, head, prefix, hub, auth, peer);
    }
    let req = loop {
        if let Some(req) = parse_request(&buf)? {
            break req;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let (path, query) = req.path.split_once('?').unwrap_or((req.path.as_str(), ""));
    match (req.method.as_str(), path) {
        ("POST", "/api/auth") => {
            // Old bookmarked fragments are redundant here. Never exchange
            // one for a second, independent browser session on this route.
            if let Some(allowed) = auth.gateway_access(peer, &req) {
                let status = if allowed { "204 No Content" } else { "401 Unauthorized" };
                return Ok(respond(&mut stream, status, "", &[], b"")?);
            }
            if auth.throttled(peer) {
                return Ok(respond(&mut stream, "429 Too Many Requests", "", &[], b"")?);
            }
            match auth.authenticate(peer, &req.body) {
                Some(id) => {
                    // `Secure` only when the hop really was https — that is
                    // exactly when `tailscale serve` terminated TLS for us.
                    let secure = req.header("x-forwarded-proto") == Some("https");
                    let cookie = format!(
                        "Set-Cookie: {COOKIE_NAME}={id}; HttpOnly; SameSite=Strict; Path=/{}",
                        if secure { "; Secure" } else { "" }
                    );
                    respond(&mut stream, "204 No Content", "", &[cookie], b"")?;
                }
                None => respond(&mut stream, "401 Unauthorized", "", &[], b"")?,
            }
            Ok(())
        }
        ("GET", "/api/sessions") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let body = hub.sessions_json();
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        // Agent plan quota (design 2026-09-01 §3). Same cookie boundary as
        // `/api/sessions`. The browser control whitelist is deliberately NOT
        // widened: the server owns this fetch, so no new ControlMsg becomes
        // reachable from a browser socket.
        ("GET" | "POST", "/api/usage") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            {
                let mut inner = hub.inner.lock().unwrap();
                let message = if req.method == "POST" { ControlMsg::RefreshUsage } else { ControlMsg::GetUsage };
                Hub::write_daemon(&mut inner, &Frame::Control(message));
            }
            let body = hub.usage_json();
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        // Operator status for `amber ctl web status` (spec §9.3). Same cookie
        // boundary as `/api/sessions`; carries no secret of its own.
        ("GET", "/api/status") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let body = hub.status_json(port);
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        // Bootstrap for the real-renderer web build (spec 2026-08-01 §3 "Env"
        // row): `homeDir` must be a value, not a probe — a browser has no
        // notion of a server-side home directory. `softwareGl` is NOT served
        // here; the shim probes WebGL support itself (a browser-local fact
        // the server cannot know), unlike Electron's main process which reads
        // its OWN compat marker.
        ("GET", "/api/bootstrap") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            // A boot-managed `amber web` can start with a minimal env (the
            // 2026-07-29 display-env lesson — this repo has been bitten by
            // exactly this class of gap before). An empty `home` would become
            // `cwd: ""` client-side, silently failing `map_browser_msg`'s
            // `Path::new(cwd).is_dir()` gate on every `+ Pane` with no visible
            // error — never serve it empty.
            let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into());
            let body = serde_json::json!({ "home": home }).to_string();
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        // Layout CAS (spec 2026-08-01 §6): the browser and the desktop app
        // are both writers of `ui-layout.json` now, so reads/writes go
        // through `layout_cas`, which re-checks the version under the same
        // call that renames the file into place — never a plain overwrite.
        ("GET", "/api/layout") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let loaded = layout_cas::load(&hub.root);
            let body = serde_json::json!({ "text": loaded.text, "version": loaded.version }).to_string();
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        ("POST", "/api/layout") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let Ok(body) = serde_json::from_slice::<serde_json::Value>(&req.body) else {
                return Ok(respond(&mut stream, "400 Bad Request", "", &[], b"")?);
            };
            let Some(text) = body.get("text").and_then(|v| v.as_str()) else {
                return Ok(respond(&mut stream, "400 Bad Request", "", &[], b"")?);
            };
            let version = body.get("version").and_then(|v| v.as_str());
            match layout_cas::save(&hub.root, text, version) {
                layout_cas::SaveResult::Ok { version } => {
                    let out = serde_json::json!({ "ok": true, "version": version }).to_string();
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                layout_cas::SaveResult::Conflict { text, version } => {
                    let out =
                        serde_json::json!({ "conflict": true, "text": text, "version": version }).to_string();
                    Ok(respond(&mut stream, "409 Conflict", CT_JSON, &[], out.as_bytes())?)
                }
                layout_cas::SaveResult::Error(e) => {
                    let out = serde_json::json!({ "error": e }).to_string();
                    Ok(respond(&mut stream, "500 Internal Server Error", CT_JSON, &[], out.as_bytes())?)
                }
            }
        }
        // Hosted `/app` desktop view: the same pill/dialog as Electron, behind
        // the same cookie as `/api/sessions`. The router's bearer token is
        // loaded here and never sent to the browser. Keys appear only on the
        // explicit reveal GET, never on the polled status.
        ("GET", "/api/router/status") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let body = router_ops::status_json(&hub.root, routerctl::DEFAULT_PORT);
            Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
        }
        ("GET", "/api/router/slots") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            match router_ops::slots_json(&hub.root, routerctl::DEFAULT_PORT) {
                Ok(body) => Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?),
                Err(e) => Ok(router_err(&mut stream, e)?),
            }
        }
        ("PUT", "/api/router/slots") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let text = std::str::from_utf8(&req.body).unwrap_or("");
            match router_ops::set_slots(&hub.root, routerctl::DEFAULT_PORT, text) {
                Ok(body) => Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?),
                Err(e) => Ok(router_err(&mut stream, e)?),
            }
        }
        ("GET", "/api/router/key") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let name = router_ops::query_param(query, "name").unwrap_or("");
            match router_ops::reveal_key(&hub.root, routerctl::DEFAULT_PORT, name) {
                Ok(key) => {
                    let body = serde_json::json!({ "api_key": key }).to_string();
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], body.as_bytes())?)
                }
                Err(e) => Ok(router_err(&mut stream, e)?),
            }
        }
        ("GET", "/api/router/log") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let body = router_ops::log_tail();
            Ok(respond(&mut stream, "200 OK", "text/plain; charset=utf-8", &[], body.as_bytes())?)
        }
        ("POST", "/api/router/action") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            let action = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("action").and_then(|a| a.as_str()).map(str::to_string))
                .unwrap_or_default();
            match router_ops::run_action(&hub.root, routerctl::DEFAULT_PORT, &action) {
                Ok(()) => {
                    let out = serde_json::json!({ "ok": true }).to_string();
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(router_err(&mut stream, e)?),
            }
        }
        ("POST", "/api/browser/context") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let body = serde_json::from_slice::<Value>(&req.body).unwrap_or(Value::Null);
            let request = serde_json::json!({
                "version": 1,
                "requestId": browser_request_id(hub),
                "kind": "context",
                "workspace": body.get("workspace"),
                "tab": body.get("tab"),
                "collapsed": body.get("collapsed"),
            });
            match browser_ops::send(&hub.root, std::slice::from_ref(&request)) {
                Ok(reply) => {
                    let out = browser_ops::json_ok(&reply);
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("POST", "/api/browser/command") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let body = serde_json::from_slice::<Value>(&req.body).unwrap_or(Value::Null);
            let id = browser_request_id(hub);
            let (command, context) = if body.get("command").is_some() {
                (
                    body.get("command").cloned().unwrap_or(Value::Null),
                    body.get("context").cloned().filter(|value| !value.is_null()),
                )
            } else {
                (body, None)
            };
            let mut requests = Vec::new();
            if let Some(ctx) = context {
                requests.push(serde_json::json!({
                    "version": 1,
                    "requestId": format!("{id}-ctx"),
                    "kind": "context",
                    "workspace": ctx.get("workspace"),
                    "tab": ctx.get("tab"),
                    "collapsed": ctx.get("collapsed"),
                }));
            }
            requests.push(serde_json::json!({
                "version": 1,
                "requestId": id,
                "kind": "command",
                "command": command,
            }));
            match browser_ops::send(&hub.root, &requests) {
                Ok(reply) => {
                    let out = browser_ops::json_ok(&reply);
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("POST", "/api/browser/recovery") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let recovery = serde_json::from_slice::<Value>(&req.body).unwrap_or(Value::Null);
            let request = serde_json::json!({
                "version": 1,
                "requestId": browser_request_id(hub),
                "kind": "recovery",
                "recovery": recovery,
            });
            match browser_ops::send(&hub.root, std::slice::from_ref(&request)) {
                Ok(reply) => {
                    let out = browser_ops::json_ok(&reply);
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("GET", "/api/browser/snapshot") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let request = serde_json::json!({
                "version": 1,
                "requestId": browser_request_id(hub),
                "kind": "snapshot",
            });
            match browser_ops::send(&hub.root, std::slice::from_ref(&request)) {
                Ok(reply) => {
                    let out = browser_ops::json_ok(&reply);
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("POST", "/api/browser/import") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let body = serde_json::from_slice::<Value>(&req.body).unwrap_or(Value::Null);
            let request = serde_json::json!({
                "version": 1,
                "requestId": browser_request_id(hub),
                "kind": "import",
                "mode": body.get("mode"),
                "text": body.get("text"),
            });
            match browser_ops::send(&hub.root, std::slice::from_ref(&request)) {
                Ok(reply) => {
                    let out = browser_ops::json_ok(&reply);
                    Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("GET", "/api/browser/frame") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            if !origin_ok(req.header("origin"), req.header("host"), req.header("x-forwarded-host")) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let id = router_ops::query_param(query, "id").unwrap_or("");
            let request = serde_json::json!({
                "version": 1,
                "requestId": browser_request_id(hub),
                "kind": "frame",
                "id": id,
            });
            match browser_ops::send(&hub.root, std::slice::from_ref(&request)) {
                Ok(reply) => {
                    if let Some(bytes) = reply.attachment {
                        let media = reply
                            .value
                            .pointer("/result/mediaType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png");
                        let screenshot = reply
                            .value
                            .pointer("/result/observation/screenshotId")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let generation = reply
                            .value
                            .pointer("/result/generation")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let incarnation = reply
                            .value
                            .pointer("/result/pageIncarnation")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let extra = [
                            format!("X-Amber-Screenshot-Id: {screenshot}"),
                            format!("X-Amber-Generation: {generation}"),
                            format!("X-Amber-Page-Incarnation: {incarnation}"),
                        ];
                        Ok(respond(&mut stream, "200 OK", media, &extra, &bytes)?)
                    } else {
                        let out = browser_ops::json_ok(&reply);
                        Ok(respond(&mut stream, "200 OK", CT_JSON, &[], out.as_bytes())?)
                    }
                }
                Err(e) => Ok(browser_err(&mut stream, e)?),
            }
        }
        ("GET", "/ws") => {
            if !auth.authorized(peer, &req) {
                return Ok(respond(&mut stream, "401 Unauthorized", "", &[], b"")?);
            }
            // Defence in depth (spec §3.5): a malicious page on the phone must
            // not be able to drive this socket with the ambient cookie.
            if !origin_ok(
                req.header("origin"),
                req.header("host"),
                req.header("x-forwarded-host"),
            ) {
                return Ok(respond(&mut stream, "403 Forbidden", "", &[], b"")?);
            }
            let Some(key) = req.header("sec-websocket-key") else {
                return Ok(respond(&mut stream, "400 Bad Request", "", &[], b"")?);
            };
            let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
            stream.write_all(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                     Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                )
                .as_bytes(),
            )?;
            stream.flush()?;
            ws_session(stream, hub)
        }
        // SPIKE ONLY (2026-08-01 webapp-pivot spike, proving-order item 1 in
        // the spec): serves the built bundle off disk, read per-request, from
        // `<state-root>/web/` (installed) or `app/out/web/` (dev). This is NOT
        // the real bundle-serving design (spec §2.3) — that's `build.rs`
        // generating a static `include_bytes!` table so the binary stays
        // self-contained/offline; that's proving-order item 4. Same-origin as
        // everything else in this file on purpose: a cross-origin page would
        // fail both the WS `Origin` check and the `SameSite=Strict` cookie.
        ("GET" | "HEAD", "/app") | ("GET" | "HEAD", "/app/") => {
            let head_only = req.method == "HEAD";
            match web_asset(&hub.root, "index.html") {
                Some((body, ctype)) => Ok(respond_inner(
                    &mut stream, "200 OK", ctype, &[], &body, CACHE_NO_STORE, head_only,
                )?),
                None => Ok(respond_inner(
                    &mut stream,
                    "404 Not Found",
                    "",
                    &[],
                    b"web bundle not built - run `npm run build:web` in app/",
                    CACHE_NO_STORE,
                    head_only,
                )?),
            }
        }
        ("GET" | "HEAD", p) if p.starts_with("/assets/") => {
            let head_only = req.method == "HEAD";
            let accept = accept_encoding_header(&req);
            match web_asset_negotiated(&hub.root, p, accept.as_deref()) {
                Ok(asset) => {
                    let mut extra = Vec::new();
                    if let Some(enc) = asset.encoding {
                        extra.push(format!("Content-Encoding: {}", enc.token()));
                    }
                    let cache = if asset.immutable {
                        // The bytes at this URL depend on Accept-Encoding, so
                        // caches must key on it even for identity responses.
                        extra.push("Vary: Accept-Encoding".to_string());
                        CACHE_IMMUTABLE
                    } else {
                        CACHE_NO_STORE
                    };
                    Ok(respond_inner(
                        &mut stream, "200 OK", asset.ctype, &extra, &asset.body, cache, head_only,
                    )?)
                }
                Err(StaticAssetError::NotAcceptable) => {
                    Ok(respond(&mut stream, "406 Not Acceptable", "", &[], b"")?)
                }
                Err(StaticAssetError::NotFound) => Ok(respond_inner(
                    &mut stream, "404 Not Found", "", &[], b"", CACHE_NO_STORE, head_only,
                )?),
            }
        }
        // PWA install surface (spec §7). Public like the rest of the bundle —
        // the manifest and icon hold no secrets, and the security boundary is
        // still `/api/*` + `/ws`. Without these "Add to Home Screen" gives a
        // browser-chrome window instead of a standalone app, and the URL bar
        // eats ~15% of a phone screen.
        ("GET" | "HEAD", "/manifest.webmanifest") => {
            let head_only = req.method == "HEAD";
            match web_asset(&hub.root, "manifest.webmanifest") {
                Some((body, _)) => Ok(respond_inner(
                    &mut stream, "200 OK", CT_MANIFEST, &[], &body, CACHE_NO_STORE, head_only,
                )?),
                None => Ok(respond_inner(
                    &mut stream, "404 Not Found", "", &[], b"", CACHE_NO_STORE, head_only,
                )?),
            }
        }
        ("GET" | "HEAD", "/icon.png") => {
            let head_only = req.method == "HEAD";
            match web_asset(&hub.root, "icon.png") {
                Some((body, _)) => Ok(respond_inner(
                    &mut stream, "200 OK", CT_PNG, &[], &body, CACHE_NO_STORE, head_only,
                )?),
                None => Ok(respond_inner(
                    &mut stream, "404 Not Found", "", &[], b"", CACHE_NO_STORE, head_only,
                )?),
            }
        }
        ("HEAD", path) if asset(path).is_some() => {
            let (body, ctype) = asset(path).unwrap();
            Ok(respond_inner(
                &mut stream, "200 OK", ctype, &[], body, CACHE_NO_STORE, true,
            )?)
        }
        ("GET", path) => match asset(path) {
            Some((body, ctype)) => Ok(respond(&mut stream, "200 OK", ctype, &[], body)?),
            None => Ok(respond(&mut stream, "404 Not Found", "", &[], b"")?),
        },
        _ => Ok(respond(&mut stream, "405 Method Not Allowed", "", &[], b"")?),
    }
}

/// Serve one file of the built web bundle. `rel` is a request path
/// (`/assets/x.js` or `index.html`), so a leading `/` is stripped and any `..`
/// component is refused.
///
/// Two locations, in order:
///   1. `<state-root>/web/` — the INSTALLED bundle. This is the one that works
///      under systemd, where the service's CWD is `/` and a relative path
///      resolves to nothing.
///   2. `app/out/web/` relative to CWD — the dev path, so `npm run build:web`
///      plus `cargo run` still works from a checkout.
///
/// Still interim with respect to spec §2.3, which wants `build.rs` to generate
/// a static `include_bytes!` table so the binary stays self-contained and
/// offline. That is proving-order item 4. Until then a packaged binary must
/// have the bundle installed alongside it.
fn web_asset(root: &Path, rel: &str) -> Option<(Vec<u8>, &'static str)> {
    if rel.contains("..") {
        return None;
    }
    let rel = rel.trim_start_matches('/');
    let path = web_bundle_path(root, rel);
    let ctype = content_type_for(rel);
    std::fs::read(&path).ok().map(|b| (b, ctype))
}

/// Resolve a bundle-relative path to the file to read: the installed bundle
/// under `<root>/web/` when present, else the dev build at `app/out/web/`.
fn web_bundle_path(root: &Path, rel: &str) -> PathBuf {
    let installed = root.join("web").join(rel);
    if installed.is_file() { installed } else { Path::new("app/out/web").join(rel) }
}

fn content_type_for(rel: &str) -> &'static str {
    if rel.ends_with(".js") {
        CT_JS
    } else if rel.ends_with(".css") {
        CT_CSS
    } else if rel.ends_with(".wasm") {
        CT_WASM
    } else if rel.ends_with(".png") {
        CT_PNG
    } else if rel.ends_with(".webmanifest") {
        CT_MANIFEST
    } else {
        CT_HTML
    }
}

/// Whether `rel` (a request path such as `/assets/index-AbCd1234.js`) names a
/// content-hashed public bundle asset: under `assets/`, a `.js`/`.css`/`.wasm`
/// file whose stem ends `-<hash>` with Vite's 8-character base64url hash.
/// Mirrors the `HASHED` pattern in `app/scripts/precompress-web.mjs`. Only
/// these URLs may carry the immutable cache policy or a precompressed
/// variant; everything else stays `no-store` identity.
fn is_hashed_asset(rel: &str) -> bool {
    let rel = rel.trim_start_matches('/');
    let Some(rest) = rel.strip_prefix("assets/") else { return false };
    let base = rest.rsplit('/').next().unwrap_or(rest);
    let Some((stem, ext)) = base.rsplit_once('.') else { return false };
    if ext != "js" && ext != "css" && ext != "wasm" {
        return false;
    }
    // `<name>-<8-char hash>`: the dash sits exactly 9 bytes before the end
    // of the stem (the hash itself may contain `-`, so anchor on length).
    let bytes = stem.as_bytes();
    bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// A precompressed content encoding the bundle can offer, in server
/// preference order for equal quality weights (Brotli first: it is the
/// smaller representation for JS/CSS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentEncoding {
    Brotli,
    Gzip,
}

impl ContentEncoding {
    fn token(self) -> &'static str {
        match self {
            ContentEncoding::Brotli => "br",
            ContentEncoding::Gzip => "gzip",
        }
    }
    fn suffix(self) -> &'static str {
        match self {
            ContentEncoding::Brotli => ".br",
            ContentEncoding::Gzip => ".gz",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Negotiated {
    Encoding(ContentEncoding),
    Identity,
    NotAcceptable,
}

/// Parse an RFC 9110 `qvalue` (`0`, `0.5`, `1.000`, …). Anything malformed —
/// non-numeric, negative, more than 3 fraction digits, or above 1 — is
/// `None`, and the caller treats the whole encoding token as absent.
fn parse_qvalue(raw: &str) -> Option<f32> {
    let raw = raw.trim();
    let (int, frac) = match raw.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (raw, ""),
    };
    if int.is_empty()
        || !int.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 3
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let value: f32 = raw.parse().ok()?;
    (0.0..=1.0).contains(&value).then_some(value)
}

/// The quality weights carried by one `Accept-Encoding` header value:
/// `(br, gzip, identity, *)`, each `None` when not listed with a valid `q`.
/// The first valid occurrence of a token wins; unknown tokens are ignored.
fn encoding_qualities(header: &str) -> (Option<f32>, Option<f32>, Option<f32>, Option<f32>) {
    let (mut br, mut gzip, mut identity, mut star) = (None, None, None, None);
    for part in header.split(',') {
        let mut pieces = part.split(';');
        let token = pieces.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut quality = Some(1.0f32);
        for param in pieces {
            let Some((name, value)) = param.split_once('=') else { continue };
            if name.trim().eq_ignore_ascii_case("q") {
                quality = parse_qvalue(value);
                break;
            }
        }
        let Some(q) = quality else { continue };
        let slot = match token.as_str() {
            "br" => &mut br,
            "gzip" => &mut gzip,
            "identity" => &mut identity,
            "*" => &mut star,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(q);
        }
    }
    (br, gzip, identity, star)
}

/// Negotiate one representation for an `Accept-Encoding` header. The
/// highest-quality available encoding wins, Brotli breaking ties; an
/// encoding the client did not list counts only via `*`. Identity is the
/// fallback unless the client excluded it (`identity;q=0`, or `*;q=0`
/// without an explicit identity entry) — then, with nothing acceptable
/// left, the answer is `NotAcceptable` rather than bytes the client
/// refused. No header at all means identity only.
fn negotiate_encoding(
    accept: Option<&str>,
    has_br: bool,
    has_gzip: bool,
) -> Negotiated {
    let Some(accept) = accept else { return Negotiated::Identity };
    let (br, gzip, identity, star) = encoding_qualities(accept);
    let effective = |q: Option<f32>| q.or(star);
    let mut best: Option<(ContentEncoding, f32)> = None;
    for (enc, available, listed) in [
        (ContentEncoding::Brotli, has_br, effective(br)),
        (ContentEncoding::Gzip, has_gzip, effective(gzip)),
    ] {
        let Some(q) = listed.filter(|q| *q > 0.0 && available) else { continue };
        // Brotli is considered first and only a strictly higher quality
        // displaces it, so equal weights keep the server preference.
        if best.is_none_or(|(_, best_q)| q > best_q) {
            best = Some((enc, q));
        }
    }
    if let Some((enc, _)) = best {
        return Negotiated::Encoding(enc);
    }
    match effective(identity) {
        Some(0.0) => Negotiated::NotAcceptable,
        _ => Negotiated::Identity,
    }
}

/// Join every `Accept-Encoding` header line (HTTP allows repeating the
/// header; [`Request::header`] alone would see only the first).
fn accept_encoding_header(req: &Request) -> Option<String> {
    let mut values = req
        .headers
        .iter()
        .filter(|(k, _)| k == "accept-encoding")
        .map(|(_, v)| v.as_str());
    let first = values.next()?;
    let mut joined = first.to_string();
    for value in values {
        joined.push(',');
        joined.push_str(value);
    }
    Some(joined)
}

struct StaticAsset {
    body: Vec<u8>,
    ctype: &'static str,
    encoding: Option<ContentEncoding>,
    immutable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaticAssetError {
    NotFound,
    NotAcceptable,
}

/// Load one `/assets/…` file, negotiating a precompressed sibling when the
/// asset is content-hashed JS/CSS and the client accepts an available
/// variant. Direct requests for a `.gz`/`.br` sibling are refused — the
/// suffixes are an internal representation detail, never addressable, so a
/// request can only ever name the original file. Variants are read from the
/// same directory the original resolved to (installed bundle or dev build).
fn web_asset_negotiated(
    root: &Path,
    rel: &str,
    accept_encoding: Option<&str>,
) -> Result<StaticAsset, StaticAssetError> {
    if rel.contains("..") || rel.ends_with(".gz") || rel.ends_with(".br") {
        return Err(StaticAssetError::NotFound);
    }
    let rel = rel.trim_start_matches('/');
    let immutable = is_hashed_asset(rel);
    let compressible =
        immutable && (rel.ends_with(".js") || rel.ends_with(".css"));
    let path = web_bundle_path(root, rel);
    if !path.is_file() {
        return Err(StaticAssetError::NotFound);
    }
    let sibling = |enc: ContentEncoding| {
        let mut os = path.as_os_str().to_owned();
        os.push(enc.suffix());
        PathBuf::from(os)
    };
    let has_br = compressible && sibling(ContentEncoding::Brotli).is_file();
    let has_gzip = compressible && sibling(ContentEncoding::Gzip).is_file();
    let ctype = content_type_for(rel);
    let read = |p: &Path| std::fs::read(p).map_err(|_| StaticAssetError::NotFound);
    match negotiate_encoding(accept_encoding, has_br, has_gzip) {
        Negotiated::NotAcceptable => Err(StaticAssetError::NotAcceptable),
        Negotiated::Identity => Ok(StaticAsset {
            body: read(&path)?,
            ctype,
            encoding: None,
            immutable,
        }),
        Negotiated::Encoding(enc) => {
            let variant = sibling(enc);
            // A variant that vanished between the existence check and the
            // read falls back to the original bytes, still labelled with
            // the negotiated encoding only when the variant was served.
            match std::fs::read(&variant) {
                Ok(body) => Ok(StaticAsset { body, ctype, encoding: Some(enc), immutable }),
                Err(_) => Ok(StaticAsset {
                    body: read(&path)?,
                    ctype,
                    encoding: None,
                    immutable,
                }),
            }
        }
    }
}

/// Pump one browser WebSocket. Reads happen here; ALL writes happen on a
/// dedicated writer thread fed by the hub's bounded queue, so a slow phone can
/// never stall the daemon read thread (the backlog head-of-line lesson).
fn ws_session(stream: TcpStream, hub: &Arc<Hub>) -> anyhow::Result<()> {
    use tungstenite::protocol::{Message, Role, WebSocket};

    stream.set_read_timeout(None)?;
    let write_stream = stream.try_clone()?;
    write_stream.set_write_timeout(Some(WS_WRITE_TIMEOUT))?;
    let shutdown = stream.try_clone()?;
    let (id, rx) = hub.add_client();

    let hub_writer = Arc::clone(hub);
    let writer = thread::spawn(move || {
        let mut ws = WebSocket::from_raw_socket(write_stream, Role::Server, None);
        while let Ok(out) = rx.recv() {
            let msg = match &out {
                Out::Text(t) => Message::text(t.as_str()),
                Out::Binary(b) => Message::binary(b.as_slice().to_vec()),
            };
            let sent = ws.send(msg);
            // Release this frame's W3 byte reservation whether the send
            // worked or not: a failed send ends the connection and the
            // reader's remove_client subtracts whatever else remains.
            hub_writer.note_out_sent(id, &out);
            if sent.is_err() {
                break;
            }
        }
        let _ = ws.close(None);
        let _ = ws.flush();
        // Unblocks the reader below, whatever ended this connection.
        let _ = shutdown.shutdown(Shutdown::Both);
    });

    // ponytail: this reader instance and the writer thread's instance share
    // one fd. Safe because the browser WebSocket API cannot send Ping, so the
    // reader never has an auto-Pong to write; if that ever changes, route the
    // pong through the hub queue instead.
    let mut reader = WebSocket::from_raw_socket(stream, Role::Server, None);
    loop {
        match reader.read() {
            Ok(Message::Text(t)) => hub.handle_browser(id, &t),
            Ok(Message::Binary(b)) => hub.input(id, b.to_vec()),
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    hub.remove_client(id); // drops the queue -> the writer exits and closes
    let _ = writer.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use amber_core::proto::{JobInfo, MemoryGuardKind, PauseAction, PauseInfo};

    #[test]
    fn ui_telemetry_stays_on_the_control_socket() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let control = Client::new(1, tx.clone());
        let mut pane = Client::new(2, tx.clone());
        pane.open = Some("amber-1-1-0-a".into());
        let mut pi = Client::new(3, tx);
        pi.pi = Some("amber-1-1-0-p".into());
        assert!(Hub::wants_ui_telemetry(&control));
        assert!(!Hub::wants_ui_telemetry(&pane));
        assert!(!Hub::wants_ui_telemetry(&pi));
    }

    #[test]
    fn ui_telemetry_frames_do_not_reach_pane_or_pi_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (_control, rx_control) = hub.add_client();
        let (pane_id, rx_pane) = hub.add_client();
        let (pi_id, rx_pi) = hub.add_client();
        for rx in [&rx_control, &rx_pane, &rx_pi] {
            let _ = recv_out(rx);
            let _ = recv_out(rx);
        }
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.clients.iter_mut().find(|c| c.id == pane_id).unwrap().open =
                Some("amber-1-1-0-a".into());
            inner.clients.iter_mut().find(|c| c.id == pi_id).unwrap().pi =
                Some("amber-1-1-0-p".into());
        }

        hub.on_frame(Frame::Control(ControlMsg::Activity { name: "amber-1-1-0-a".into() }));
        hub.on_frame(Frame::Control(ControlMsg::MemoryStat {
            name: "amber-1-1-0-a".into(),
            rss_kb: 512_000,
            growing: false,
        }));
        hub.on_frame(Frame::Control(ControlMsg::MemoryPressure {
            level: "warning".into(),
            current_kb: 22_940_536,
            budget_kb: 29_360_128,
            blocked: false,
        }));
        hub.on_frame(Frame::Control(ControlMsg::ResourcePressure {
            level: amber_core::proto::ResourcePressureLevel::Normal,
            causes: Vec::new(),
            blocked: false,
        }));
        hub.on_frame(Frame::Control(ControlMsg::MemoryGuard {
            kind: MemoryGuardKind::JobKilled,
            name: Some("amber-1-1-0-a".into()),
            job: Some(JobInfo { label: "node".into(), rss_kb: 5, certain: false }),
            limit_kb: 8,
            suggested_limit_kb: 16,
            at: 1,
        }));

        let mut kinds = Vec::new();
        let mut last = serde_json::Value::Null;
        while let Ok(Out::Text(text)) = rx_control.try_recv() {
            last = serde_json::from_str(&text).unwrap();
            kinds.push(last["t"].as_str().unwrap().to_string());
        }
        assert_eq!(
            kinds,
            vec!["activity", "memory", "memoryPressure", "resourcePressure", "memoryGuard"]
        );
        assert_eq!(
            last,
            serde_json::json!({
                "t": "memoryGuard", "kind": "job-killed", "name": "amber-1-1-0-a",
                "job": { "label": "node", "rss_kb": 5, "certain": false },
                "limit_kb": 8, "suggested_limit_kb": 16, "at": 1,
            })
        );
        assert!(rx_pane.try_recv().is_err(), "pane socket took chrome telemetry");
        assert!(rx_pi.try_recv().is_err(), "pi socket took chrome telemetry");
    }

    #[cfg(unix)]
    #[test]
    fn gateway_requires_private_and_valid_configuration() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("web-gateway.json");
        assert!(Gateway::load(root).unwrap().is_none());
        for (user, key) in [("", "a".repeat(64)), ("owner", String::new())] {
            let config = serde_json::json!({"host":"amber.example.test", "user":user, "key":key});
            crate::platform::write_user_private(&path, config.to_string().as_bytes()).unwrap();
            assert!(Gateway::load(root).is_err());
        }
        let config = serde_json::json!({"host":"amber.example.test", "user":"owner", "key":"a".repeat(64)});
        crate::platform::write_user_private(&path, config.to_string().as_bytes()).unwrap();
        assert!(Gateway::load(root).unwrap().is_some());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Gateway::load(root).is_err());
    }

    #[test]
    fn ct_eq_matches_semantics_of_equality() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn base64url_is_unpadded_rfc4648() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foob"), "Zm9vYg");
        assert_eq!(base64url(b"foobar"), "Zm9vYmFy");
        // url-safe alphabet: no '+' or '/'
        assert_eq!(base64url(&[0xfb, 0xff, 0xfe]), "-__-");
    }

    #[test]
    fn parse_request_needs_full_head_and_body() {
        assert_eq!(parse_request(b"GET / HT").unwrap(), None);
        assert_eq!(parse_request(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap(), None);
        let req = parse_request(b"GET /app.js HTTP/1.1\r\nHost: x\r\nCookie: a=b\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/app.js");
        assert_eq!(req.header("host"), Some("x"));
        assert_eq!(req.header("cookie"), Some("a=b"));
        assert!(req.body.is_empty());
        // Header names are matched case-insensitively (browsers vary).
        let req = parse_request(b"GET / HTTP/1.1\r\nHOST: y\r\n\r\n").unwrap().unwrap();
        assert_eq!(req.header("host"), Some("y"));
    }

    #[test]
    fn parse_request_waits_for_content_length_body() {
        let head = b"POST /api/auth HTTP/1.1\r\nContent-Length: 5\r\n\r\nab";
        assert_eq!(parse_request(head).unwrap(), None);
        let full = b"POST /api/auth HTTP/1.1\r\nContent-Length: 5\r\n\r\nabcde";
        let req = parse_request(full).unwrap().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.body, b"abcde");
    }

    #[test]
    fn parse_request_rejects_oversize_and_malformed() {
        let big = vec![b'x'; MAX_REQUEST_LEN + 1];
        assert!(parse_request(&big).is_err());
        assert!(parse_request(b"GARBAGE\r\n\r\n").is_err());
    }

    /// A proxy that strips a header by name must see the same name as we do:
    /// trimming one it reads as something else would let the header through.
    #[test]
    fn parse_request_rejects_a_header_name_that_is_not_plain() {
        for name in [
            "\u{85}Tailscale-User-Login",
            "\u{3000}Tailscale-User-Login",
            "Tailscale-User-Login\u{a0}",
            " Tailscale-User-Login",
            "Tailscale-User-Login ",
            "\tHost",
            "Ho st",
            "H\u{f6}st",
            "Host\n",
            "(Host)",
            "",
        ] {
            let request = format!("GET / HTTP/1.1\r\nA: b\r\n{name}: x\r\n\r\n");
            assert!(parse_request(request.as_bytes()).is_err(), "{name:?}");
        }
        let odd = parse_request(b"GET / HTTP/1.1\r\n!#$%&'*+-.^_`|~09aZ: x\r\n\r\n").unwrap().unwrap();
        assert_eq!(odd.header("!#$%&'*+-.^_`|~09az"), Some("x"));
    }

    #[test]
    fn parse_head_reads_headers_without_the_body() {
        assert!(parse_head(b"POST /x HT").unwrap().is_none());
        let head = parse_head(b"POST /api/clipboard-image?name=a HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nab")
            .unwrap()
            .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/api/clipboard-image?name=a");
        assert_eq!(head.headers.iter().find(|(k, _)| k == "content-length").map(|(_, v)| v.as_str()), Some("10"));
        // The two body bytes already arrived with the head.
        assert_eq!(&b"POST /api/clipboard-image?name=a HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\nab"[head.body_start..], b"ab");
        // Garbage with no terminator past the head cap is an error, not a wait.
        let big = vec![b'x'; MAX_HEAD_LEN + 1];
        assert!(parse_head(&big).is_err());
        assert!(parse_head(b"GARBAGE\r\n\r\n").is_err());
    }

    #[test]
    fn image_magic_maps_to_an_extension_and_rejects_the_rest() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        assert_eq!(image_ext_for_magic(&png), Some("png"));
        assert_eq!(image_ext_for_magic(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_ext_for_magic(b"GIF89a...."), Some("gif"));
        assert_eq!(image_ext_for_magic(b"GIF87a...."), Some("gif"));
        assert_eq!(image_ext_for_magic(b"RIFF\x00\x00\x00\x00WEBP"), Some("webp"));
        assert_eq!(image_ext_for_magic(b""), None);
        assert_eq!(image_ext_for_magic(b"hello world, this is text"), None);
        // Truncated magic is not an image.
        assert_eq!(image_ext_for_magic(&[0x89, b'P', b'N']), None);
        assert_eq!(image_ext_for_magic(b"RIFF\x00\x00"), None);
        // BMP is deliberately unsupported (unverified agent attach).
        assert_eq!(image_ext_for_magic(b"BM\x00\x00\x00\x00\x00\x00"), None);
    }

    #[test]
    fn clipboard_image_dir_falls_back_when_tmp_has_spaces() {
        assert_eq!(clipboard_image_dir_in(Path::new("/tmp")), PathBuf::from("/tmp"));
        #[cfg(unix)]
        assert_eq!(
            clipboard_image_dir_in(Path::new("/odd dir/tmp")),
            PathBuf::from("/tmp")
        );
    }

    #[test]
    fn clipboard_image_write_sweep_and_count_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        let first = write_clipboard_image_in(dir.path(), "png", &bytes).unwrap();
        let second = write_clipboard_image_in(dir.path(), "png", &bytes).unwrap();
        assert_ne!(first, second, "random names must not collide");
        for path in [&first, &second] {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(CLIPBOARD_IMAGE_PREFIX), "{name}");
            assert!(name.ends_with(".png"), "{name}");
            assert!(!name.contains(' '), "{name}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&first).unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(count_clipboard_images(dir.path()), 2);
        // Unrelated tmp files are neither counted nor swept.
        std::fs::write(dir.path().join("other.txt"), b"x").unwrap();
        assert_eq!(count_clipboard_images(dir.path()), 2);
        sweep_clipboard_images(dir.path());
        assert!(first.exists(), "fresh files survive the sweep");
        assert!(dir.path().join("other.txt").exists());
    }

    #[test]
    fn image_paste_target_accepts_all_live_terminal_kinds() {
        let mut dead = s("dead", "shell");
        dead.alive = false;
        let hub = borrow_hub(vec![
            dead,
            s("amber-1-1-5-codex", "codex"),
            s("amber-1-1-6-opencode", "opencode"),
            s("amber-1-1-7-hermes", "hermes"),
            s("amber-1-1-0-claude", "claude"),
            s("amber-1-1-1-pi", "pi"),
            s("amber-1-1-2-muse", "muse"),
            s("amber-1-1-3-shell", "shell"),
            s("amber-1-1-4-grok", "grok"),
        ]);
        assert!(hub.image_paste_target("amber-1-1-0-claude"));
        assert!(hub.image_paste_target("amber-1-1-1-pi"));
        assert!(hub.image_paste_target("amber-1-1-2-muse"));
        assert!(hub.image_paste_target("amber-1-1-3-shell"));
        assert!(hub.image_paste_target("amber-1-1-4-grok"));
        for name in ["amber-1-1-5-codex", "amber-1-1-6-opencode", "amber-1-1-7-hermes"] {
            assert!(hub.image_paste_target(name));
        }
        assert!(!hub.image_paste_target("dead"));
        assert!(!hub.image_paste_target("amber-1-1-9-ghost"));
        assert!(!hub.image_paste_target(""));
    }

    /// Drive `handle_conn` over loopback with a raw clipboard-image POST.
    /// Returns the full response bytes. The client half runs on a thread so a
    /// head-only 413 (server replies before any body exists) cannot deadlock.
    fn clipboard_post(
        hub: &Arc<Hub>,
        auth: &Arc<Auth>,
        head: &[u8],
        body_chunks: &[&[u8]],
    ) -> Vec<u8> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let head = head.to_vec();
        let chunks: Vec<Vec<u8>> = body_chunks.iter().map(|c| c.to_vec()).collect();
        let client = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            s.write_all(&head).unwrap();
            s.flush().unwrap();
            for c in &chunks {
                // A breath between head and body exercises the server's
                // prefix-plus-read loop instead of one coalesced packet.
                thread::sleep(Duration::from_millis(20));
                s.write_all(c).unwrap();
                s.flush().unwrap();
            }
            let mut out = Vec::new();
            s.read_to_end(&mut out).unwrap();
            out
        });
        let (server, _) = listener.accept().unwrap();
        handle_conn(server, hub, auth, 0).unwrap();
        client.join().unwrap()
    }

    fn authed(auth: &Arc<Auth>) -> String {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let token = auth.token.clone();
        let id = auth.authenticate(ip, token.as_bytes()).unwrap();
        format!("{COOKIE_NAME}={id}")
    }

    /// Minimal PNG: real 8-byte magic plus filler (the server validates magic,
    /// not decodability — the agents decode on attach).
    fn png_bytes(n: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.resize(n.max(8), 0xAB);
        v
    }

    #[test]
    fn clipboard_image_round_trip_writes_a_private_host_file() {
        let hub = borrow_hub(vec![s("amber-1-1-0-aa", "shell")]);
        let auth = Arc::new(Auth::new("test-token".into()));
        let cookie = authed(&auth);
        let body = png_bytes(300);
        let head = format!(
            "POST /api/clipboard-image?name=amber-1-1-0-aa HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        // Split body across two writes to cover the read loop, not just the
        // already-arrived prefix.
        let (a, b) = body.split_at(100);
        let res = clipboard_post(&hub, &auth, head.as_bytes(), &[a, b]);
        let text = String::from_utf8_lossy(&res);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(text.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(json["ok"], true);
        let path = json["path"].as_str().unwrap().to_string();
        assert!(path.ends_with(".png"), "{path}");
        assert!(Path::new(&path).is_absolute(), "{path}");
        assert!(Path::new(&path).starts_with(clipboard_image_dir()), "{path}");
        assert!(!path.contains(' '), "{path}");
        assert_eq!(std::fs::read(&path).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn clipboard_image_rejects_before_reading_the_body() {
        let hub = borrow_hub(vec![
            s("amber-1-1-0-aa", "pi"),
            s("amber-1-1-1-bb", "shell"),
        ]);
        let auth = Arc::new(Auth::new("test-token".into()));
        let cookie = authed(&auth);
        let body = png_bytes(64);

        // No cookie: 401 without the body ever being sent.
        let head = format!(
            "POST /api/clipboard-image?name=amber-1-1-0-aa HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let res = clipboard_post(&hub, &auth, head.as_bytes(), &[]);
        assert!(String::from_utf8_lossy(&res).starts_with("HTTP/1.1 401"), "{}",
            String::from_utf8_lossy(&res));

        // Unknown session: 404, body unsent. Shells now accept path paste.
        for name in ["amber-9-9-9-ghost", ""] {
            let head = format!(
                "POST /api/clipboard-image?name={name} HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let res = clipboard_post(&hub, &auth, head.as_bytes(), &[]);
            assert!(String::from_utf8_lossy(&res).starts_with("HTTP/1.1 404"), "name={name}: {}",
                String::from_utf8_lossy(&res));
        }

        // Oversize declared length: 413 from the head alone (no 16 MiB sent).
        let head = format!(
            "POST /api/clipboard-image?name=amber-1-1-0-aa HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_CLIPBOARD_IMAGE_BYTES + 1
        );
        let res = clipboard_post(&hub, &auth, head.as_bytes(), &[]);
        assert!(String::from_utf8_lossy(&res).starts_with("HTTP/1.1 413"), "{}",
            String::from_utf8_lossy(&res));

        // Non-image bytes with an honest length: 400 after the body arrives.
        let text = b"just some pasted text, not an image";
        let head = format!(
            "POST /api/clipboard-image?name=amber-1-1-0-aa HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            text.len()
        );
        let res = clipboard_post(&hub, &auth, head.as_bytes(), &[text]);
        let res_text = String::from_utf8_lossy(&res);
        assert!(res_text.starts_with("HTTP/1.1 400"), "{res_text}");
        assert!(res_text.contains("PNG"), "{res_text}");
    }

    #[test]
    fn cookie_value_extracts_the_named_cookie() {
        assert_eq!(cookie_value("amber_web=abc", "amber_web"), Some("abc"));
        assert_eq!(cookie_value("x=1; amber_web=abc; y=2", "amber_web"), Some("abc"));
        assert_eq!(cookie_value("x=1;amber_web=abc", "amber_web"), Some("abc"));
        assert_eq!(cookie_value("x=1", "amber_web"), None);
        // A cookie whose name merely ends with ours must not match.
        assert_eq!(cookie_value("not_amber_web=abc", "amber_web"), None);
        assert_eq!(cookie_value("", "amber_web"), None);
    }

    #[test]
    fn origin_ok_requires_same_host() {
        assert!(origin_ok(Some("https://box.tailnet.ts.net"), Some("box.tailnet.ts.net"), None));
        assert!(origin_ok(Some("http://127.0.0.1:7717"), Some("127.0.0.1:7717"), None));
        // Cross-origin page on the phone driving the socket via the cookie.
        assert!(!origin_ok(Some("https://evil.example"), Some("box.tailnet.ts.net"), None));
        // No Origin at all: not a browser page (curl / tests) — allowed.
        assert!(origin_ok(None, Some("127.0.0.1:7717"), None));
        // An Origin with no host at all to compare against is refused.
        assert!(!origin_ok(Some("https://evil.example"), None, None));

        // Behind `tailscale serve`: Host is rewritten to the backend and the
        // real tailnet name arrives in X-Forwarded-Host. Matching Host alone
        // would 403 every real phone — the headline use case.
        assert!(origin_ok(Some("https://box.ts.net"), Some("127.0.0.1:7717"), Some("box.ts.net")));
        assert!(!origin_ok(
            Some("https://evil.example"),
            Some("127.0.0.1:7717"),
            Some("box.ts.net")
        ));
    }

    fn serve_req(extra: &[u8]) -> Request {
        // Serve passes on the Host the browser asked for.
        serve_req_to("teapot-dev.tail3d57b4.ts.net", extra)
    }

    fn serve_req_to(host: &str, extra: &[u8]) -> Request {
        let mut buf = format!("GET /api/sessions HTTP/1.1\r\nHost: {host}\r\n").into_bytes();
        buf.extend_from_slice(extra);
        buf.extend_from_slice(b"\r\n");
        parse_request(&buf).unwrap().unwrap()
    }

    #[test]
    fn serve_identity_ok_accepts_a_real_serve_hop() {
        let req = serve_req(
            b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
              Tailscale-User-Login: alice@github\r\n",
        );
        assert!(serve_identity_ok("127.0.0.1".parse().unwrap(), &req));
        assert!(serve_identity_ok("::1".parse().unwrap(), &req));
    }

    #[test]
    fn serve_identity_ok_rejects_funnel_lan_and_spoofs() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let real = serve_req(
            b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
              Tailscale-User-Login: alice@github\r\n",
        );
        assert!(!serve_identity_ok("8.8.8.8".parse().unwrap(), &real));

        let funnel = serve_req(
            b"X-Forwarded-Proto: https\r\nX-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n",
        );
        assert!(!serve_identity_ok(loopback, &funnel));

        let http = serve_req(
            b"X-Forwarded-Proto: http\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
              Tailscale-User-Login: alice@github\r\n",
        );
        assert!(!serve_identity_ok(loopback, &http));

        let evil = serve_req(
            b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: evil.example\r\n\
              Tailscale-User-Login: alice@github\r\n",
        );
        assert!(!serve_identity_ok(loopback, &evil));

        let empty = serve_req(
            b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
              Tailscale-User-Login:   \r\n",
        );
        assert!(!serve_identity_ok(loopback, &empty));
    }

    /// A web page whose name is pointed at 127.0.0.1 may set every header here
    /// except `Host`, which the browser fills in itself.
    #[test]
    fn serve_identity_ok_needs_the_tailnet_name_in_host() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let hop = b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net\r\n\
              Tailscale-User-Login: alice@github\r\n";
        for host in [
            "evil.example",
            "evil.example:7717",
            "127.0.0.1:7717",
            "localhost:7717",
            "other.tail3d57b4.ts.net",
            "teapot-dev.tail3d57b4.ts.net.evil.example",
        ] {
            assert!(!serve_identity_ok(loopback, &serve_req_to(host, hop)), "{host}");
        }
        let no_host = [b"GET / HTTP/1.1\r\n".as_slice(), hop, b"\r\n"].concat();
        assert!(!serve_identity_ok(loopback, &parse_request(&no_host).unwrap().unwrap()));

        let port = serve_req_to(
            "teapot-dev.tail3d57b4.ts.net:8443",
            b"X-Forwarded-Proto: https\r\n\
              X-Forwarded-Host: teapot-dev.tail3d57b4.ts.net:8443\r\n\
              Tailscale-User-Login: alice@github\r\n",
        );
        assert!(serve_identity_ok(loopback, &port));
    }

    /// Build a `SessionInfo` for the tests below with only the fields the
    /// mapping logic reads set meaningfully.
    fn s(name: &str, kind: &str) -> SessionInfo {
        SessionInfo {
            branch: None,
            name: name.into(),
            cwd: "/tmp".into(),
            kind: kind.into(),
            alive: true,
            updated: 0,
            title: None,
            run_state: None,
            claude_id: None,
            cols: 80,
            rows: 24,
            slot: 1,
            protected: false,
            memory_limit_kb: 0,
            memory_limit_custom: false,
            paused: None,
        }
    }

    #[test]
    fn embedded_mobile_client_handles_title_ack_and_bounded_timeout() {
        let source = include_str!("../assets/app.js");
        assert!(source.contains("msg.t === 'titleSet'"));
        assert!(source.contains("daemon does not support session titles; restart/update amber"));
        assert!(source.contains("pendingTitle"));
        assert!(source.contains("titleKey(name, normalized)"));
        assert!(source.contains("TITLE_ACK_TIMEOUT_MS"));
    }

    #[test]
    fn title_ack_routes_only_to_the_correlated_browser_request() {
        let hub = borrow_hub(vec![s("amber-1-1-0-title", "shell")]);
        let (requester, requester_rx) = hub.add_client();
        let (_other, other_rx) = hub.add_client();
        let _ = recv_out(&requester_rx);
        let _ = recv_out(&requester_rx);
        let _ = recv_out(&other_rx);
        let _ = recv_out(&other_rx);

        hub.handle_browser(requester, r#"{"t":"set-title","name":"amber-1-1-0-title","title":"  Build  "}"#);
        hub.on_frame(Frame::Control(ControlMsg::TitleSet {
            name: "amber-1-1-0-title".into(),
            title: Some("Build".into()),
        }));

        let Out::Text(text) = recv_out(&requester_rx) else { panic!("expected title acknowledgement") };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({ "t": "titleSet", "name": "amber-1-1-0-title", "title": "Build" }),
        );
        assert!(other_rx.try_recv().is_err(), "title ack leaked to another browser client");
    }

    #[test]
    fn title_bearing_create_forwards_created_then_title_ack() {
        let hub = borrow_hub(vec![]);
        let (requester, requester_rx) = hub.add_client();
        let _ = recv_out(&requester_rx);
        let _ = recv_out(&requester_rx);
        hub.handle_browser(requester, r#"{"t":"create","name":"amber-1-1-0-created","cwd":"/tmp","kind":"shell","title":"Build"}"#);

        hub.on_frame(Frame::Control(ControlMsg::Created { name: "amber-1-1-0-created".into() }));
        hub.on_frame(Frame::Control(ControlMsg::TitleSet {
            name: "amber-1-1-0-created".into(),
            title: Some("Build".into()),
        }));

        let Out::Text(created) = recv_out(&requester_rx) else { panic!("expected Created acknowledgement") };
        assert_eq!(serde_json::from_str::<serde_json::Value>(&created).unwrap(), serde_json::json!({
            "t": "created", "name": "amber-1-1-0-created",
        }));
        let Out::Text(title) = recv_out(&requester_rx) else { panic!("expected TitleSet acknowledgement") };
        assert_eq!(serde_json::from_str::<serde_json::Value>(&title).unwrap(), serde_json::json!({
            "t": "titleSet", "name": "amber-1-1-0-created", "title": "Build",
        }));
    }

    #[test]
    fn embedded_mobile_client_keeps_a_live_apps_mouse_protocol() {
        // A replayed window can re-execute a dead program's mouse-tracking
        // enable, which a shell must not keep — but a full-screen app owns its
        // protocol: Pi/claude negotiate it once, at startup, and clearing it
        // turns the wheel into up/down arrows. Same rule as the desktop
        // client's `settleReplayedModes`, and the daemon now leads a full
        // replay with the app's real modes for exactly this reason.
        let source = include_str!("../assets/app.js");
        assert!(source.contains("if (!altScreen()) term.write(MOUSE_RESET);"));
    }

    #[test]
    fn embedded_mobile_client_pastes_text_and_agent_images() {
        let js = include_str!("../assets/app.js");
        let html = include_str!("../assets/index.html");
        // Key bar entry wired before the generic keyBytes path.
        assert!(html.contains(r#"data-key="paste""#), "key bar needs a Paste button");
        assert!(js.contains("if (key === 'paste')"), "key bar must route paste off the byte path");
        // Text goes through xterm so bracketed-paste negotiation is honored,
        // with an explicit frame for a Pi pane that lost its mode on a cold
        // attach (same case terminalClipboard.ts handles for the React client).
        assert!(js.contains("function pasteText(text)"));
        assert!(js.contains("term.paste(text)"));
        assert!(js.contains("bracketWrap(text)"));
        // Images ride the existing host-path bridge, attempted for any live
        // pane the server accepts (all-terminal image paste) — the server 404s
        // anything else, and the button surfaces that error.
        assert!(js.contains("/api/clipboard-image?name="));
        assert!(js.contains(".readText()"));
        // Prompt fallback keeps paste usable where the async clipboard API is
        // unavailable or denied (plain http, permissions).
        assert!(js.contains("Paste text to send:"));
    }

    #[test]
    fn encoding_negotiation_prefers_quality_then_brotli() {
        use ContentEncoding::{Brotli, Gzip};
        let both = |h: Option<&str>| negotiate_encoding(h, true, true);
        assert_eq!(both(None), Negotiated::Identity);
        assert_eq!(both(Some("")), Negotiated::Identity);
        assert_eq!(both(Some("gzip")), Negotiated::Encoding(Gzip));
        assert_eq!(both(Some("br")), Negotiated::Encoding(Brotli));
        // Equal weights: server preference (Brotli), listed in any order.
        assert_eq!(both(Some("gzip, br")), Negotiated::Encoding(Brotli));
        assert_eq!(both(Some("br, gzip")), Negotiated::Encoding(Brotli));
        assert_eq!(both(Some("*")), Negotiated::Encoding(Brotli));
        // Quality wins over preference; q=0 refuses that encoding only.
        assert_eq!(both(Some("br;q=0.2, gzip;q=0.9")), Negotiated::Encoding(Gzip));
        assert_eq!(both(Some("br;q=0, gzip")), Negotiated::Encoding(Gzip));
        assert_eq!(both(Some("BR;q=1.0, GZip;q=0.5")), Negotiated::Encoding(Brotli));
        assert_eq!(both(Some("gzip;q=0, br;q=0")), Negotiated::Identity);
        assert_eq!(both(Some("zstd")), Negotiated::Identity);
        // Wildcard quality applies to unlisted encodings; explicit wins.
        assert_eq!(both(Some("*;q=0.4, gzip;q=0.9")), Negotiated::Encoding(Gzip));
        assert_eq!(both(Some("*;q=0.4, br;q=0")), Negotiated::Encoding(Gzip));
    }

    #[test]
    fn encoding_negotiation_identity_exclusion_and_missing_variants() {
        use ContentEncoding::{Brotli, Gzip};
        // Identity explicitly or implicitly refused, nothing acceptable left.
        assert_eq!(
            negotiate_encoding(Some("identity;q=0"), true, true),
            Negotiated::NotAcceptable
        );
        assert_eq!(
            negotiate_encoding(Some("gzip;q=0, br;q=0, identity;q=0"), true, true),
            Negotiated::NotAcceptable
        );
        assert_eq!(
            negotiate_encoding(Some("*;q=0"), true, true),
            Negotiated::NotAcceptable
        );
        // …but an acceptable variant still serves.
        assert_eq!(
            negotiate_encoding(Some("identity;q=0, gzip"), true, true),
            Negotiated::Encoding(Gzip)
        );
        assert_eq!(
            negotiate_encoding(Some("*;q=0, br"), true, true),
            Negotiated::Encoding(Brotli)
        );
        // Missing variant: the wanted encoding is absent on disk, the other
        // is unlisted (not acceptable), so identity serves instead of 406 —
        // unless identity was refused too.
        assert_eq!(negotiate_encoding(Some("br"), false, true), Negotiated::Identity);
        assert_eq!(negotiate_encoding(Some("br, gzip"), false, true), Negotiated::Encoding(Gzip));
        assert_eq!(negotiate_encoding(Some("br"), false, false), Negotiated::Identity);
        assert_eq!(
            negotiate_encoding(Some("identity;q=0, br"), false, true),
            Negotiated::NotAcceptable
        );
        assert_eq!(
            negotiate_encoding(Some("*;q=0"), false, false),
            Negotiated::NotAcceptable
        );
    }

    #[test]
    fn encoding_negotiation_malformed_quality_never_selects_the_token() {
        use ContentEncoding::Gzip;
        for bad in ["gzip;q=banana", "gzip;q=2", "gzip;q=1.5", "gzip;q=", "gzip;q=-0.5", "gzip;q=0.1234"] {
            assert_eq!(
                negotiate_encoding(Some(bad), true, true),
                Negotiated::Identity,
                "{bad} must not select gzip"
            );
        }
        // A malformed token does not poison the rest of the header.
        assert_eq!(
            negotiate_encoding(Some("gzip;q=banana, br"), true, true),
            Negotiated::Encoding(ContentEncoding::Brotli)
        );
        assert_eq!(negotiate_encoding(Some(" gzip ; q=0.5 "), true, true), Negotiated::Encoding(Gzip));
        assert_eq!(parse_qvalue("1.000"), Some(1.0));
        assert_eq!(parse_qvalue("0."), Some(0.0));
        assert_eq!(parse_qvalue(".5"), None);
    }

    #[test]
    fn hashed_asset_detection_matches_vite_names() {
        assert!(is_hashed_asset("/assets/index-387GNbBU.js"));
        assert!(is_hashed_asset("assets/main-Cf-fR41v.js")); // dash inside the hash
        assert!(is_hashed_asset("/assets/Editor-BfMUHmOH.css"));
        assert!(is_hashed_asset("/assets/index-Bl9UDbUr.css"));
        assert!(!is_hashed_asset("/assets/plain.js"));
        assert!(!is_hashed_asset("/assets/some-long-name.js"));
        assert!(!is_hashed_asset("/index-387GNbBU.js")); // not under assets/
        assert!(!is_hashed_asset("/assets/index-387GNbBU.js.gz")); // variant, not an asset
        assert!(!is_hashed_asset("/assets/index-387GNb.js")); // short hash
        assert!(!is_hashed_asset("/assets/index-387GNbBUX.js")); // long hash
        assert!(!is_hashed_asset("/assets/index-387GNbBU.png"));
    }

    #[test]
    fn embedded_mobile_client_has_sticky_shift() {
        let js = include_str!("../assets/app.js");
        let html = include_str!("../assets/index.html");
        assert!(html.contains(r#"data-key="shift""#), "key bar needs a Shift button");
        assert!(js.contains("if (key === 'shift')"), "key bar must latch shift");
        assert!(js.contains("function keyBytes(key, appMode, ctrl, shift)"));
    }

    #[test]
    fn mobile_flat_list_uses_the_actual_session_kind_for_every_agent() {
        let source = include_str!("../assets/app.js");
        assert!(source.contains("function sessionKindLabel"));
        assert!(source.contains("sessionKindLabel(s.kind)"));
        assert!(!source.contains("s.kind === 'claude' ? 'claude' : 'shell'"));
    }

    #[test]
    fn session_json_omits_unset_title_and_emits_set_title() {
        let plain = session_json(&s("amber-1-1-0-a", "shell"));
        assert!(plain.get("title").is_none());
        let mut titled = s("amber-1-1-0-a", "shell");
        titled.title = Some("Build monitor".into());
        assert_eq!(session_json(&titled)["title"], "Build monitor");
    }

    #[test]
    fn session_json_emits_the_limit_and_the_pause() {
        let plain = session_json(&s("amber-1-1-0-a", "pi"));
        assert_eq!(plain["memory_limit_kb"], 0);
        assert_eq!(plain["memory_limit_custom"], false);
        assert!(plain.get("paused").is_none());
        let mut paused = s("amber-1-1-0-a", "pi");
        paused.memory_limit_kb = 8 << 20;
        paused.memory_limit_custom = true;
        paused.paused = Some(PauseInfo {
            since: 1,
            grew_kb: 2,
            over_ms: 3,
            current_kb: 4,
            biggest: Some(JobInfo { label: "node".into(), rss_kb: 5, certain: true }),
            can_freeze: true,
            auto_resume: false,
        });
        let json = session_json(&paused);
        assert_eq!(json["memory_limit_kb"], 8 << 20);
        assert_eq!(json["memory_limit_custom"], true);
        assert_eq!(
            json["paused"],
            serde_json::json!({
                "since": 1, "grew_kb": 2, "over_ms": 3, "current_kb": 4,
                "biggest": { "label": "node", "rss_kb": 5, "certain": true },
                "can_freeze": true, "auto_resume": false,
            })
        );
    }

    #[test]
    fn pause_and_limit_messages_need_a_live_session_and_a_sane_value() {
        let live = [s("s", "shell")];
        let map = |text: &str| {
            parse_browser_msg(text).map_or(Vec::new(), |msg| map_browser_msg(&msg, None, &live))
        };
        for (text, action) in [
            ("continue", PauseAction::Continue),
            ("stop-biggest-job", PauseAction::StopBiggestJob),
            ("freeze", PauseAction::Freeze),
        ] {
            assert_eq!(
                map(&format!(r#"{{"t":"resolve-pause","name":"s","action":"{text}","since":7}}"#)),
                [ControlMsg::ResolvePause { name: "s".into(), action, since: 7 }]
            );
        }
        for (text, mb) in [("null", None), ("512", Some(512)), ("1048576", Some(1_048_576))] {
            assert_eq!(
                map(&format!(r#"{{"t":"set-memory-limit","name":"s","mb":{text}}}"#)),
                [ControlMsg::SetPaneMemoryLimit { name: "s".into(), mb }]
            );
        }
        for refused in [
            r#"{"t":"resolve-pause","name":"ghost","action":"continue","since":7}"#,
            r#"{"t":"resolve-pause","name":"s","action":"kill-everything","since":7}"#,
            r#"{"t":"resolve-pause","name":"s","since":7}"#,
            r#"{"t":"resolve-pause","name":"s","action":"continue"}"#,
            r#"{"t":"resolve-pause","name":"s","action":"continue","since":-7}"#,
            r#"{"t":"set-memory-limit","name":"ghost","mb":600}"#,
            r#"{"t":"set-memory-limit","name":"ghost","mb":null}"#,
            // Leaving the size out must not mean "back to the default".
            r#"{"t":"set-memory-limit","name":"s"}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":"600"}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":0}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":511}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":1048577}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":-600}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":600.5}"#,
            // Only for the daemon's own helpers.
            r#"{"t":"agent-turn","name":"s","state":"idle"}"#,
            r#"{"t":"watch-memory-guard","version":1}"#,
        ] {
            assert_eq!(map(refused), [], "{refused}");
        }
    }

    #[test]
    fn a_refused_limit_is_not_reported_as_a_missing_session() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "shell")]);
        let (id, rx) = hub.add_client();
        while rx.try_recv().is_ok() {}
        for (name, answer) in [
            ("amber-1-1-0-a", "a limit must be between 512 MiB and 1 TiB"),
            ("amber-1-1-0-gone", "no such session"),
        ] {
            hub.handle_browser(id, &format!(r#"{{"t":"set-memory-limit","name":"{name}","mb":100}}"#));
            let Out::Text(text) = recv_out(&rx) else { panic!("expected a refusal") };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                serde_json::json!({ "t": "error", "msg": answer })
            );
        }
    }

    #[test]
    fn embedded_mobile_client_says_paused_and_can_continue() {
        let js = include_str!("../assets/app.js");
        let html = include_str!("../assets/index.html");
        assert!(html.contains("Paused: low memory"));
        assert!(html.contains(r#"id="pause-continue""#));
        assert!(js.contains("if (s.paused) return 'Paused: low memory';"));
        assert!(js.contains("{ t: 'resolve-pause', name: open, action: 'continue', since: "));
        // Nothing can be typed into a paused program.
        assert!(js.contains("|| !!row.paused"));
    }

    #[test]
    fn embedded_mobile_client_lists_tasks_and_acts_on_them() {
        let js = include_str!("../assets/app.js");
        let html = include_str!("../assets/index.html");
        for id in ["tasks-open", "view-tasks", "task-list", "task-sheet", "task-tree-on"] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "the page needs #{id}");
        }
        assert_eq!(js.matches("t: 'tasks'").count(), 1);
        assert_eq!(js.matches("t: 'task-action'").count(), 1);
        for field in ["startTime: ", "wholeTree: ", "action: "] {
            assert!(js.contains(field));
        }
        for (action, label) in [
            ("interrupt", "Interrupt"),
            ("pause", "Pause"),
            ("continue", "Continue"),
            ("end", "End"),
            ("force-end", "Force end"),
        ] {
            assert!(js.contains(&format!("'{action}', '{label}'")), "no {label}");
        }
        assert!(js.contains("document.hidden"), "nobody sees the list then");
        // Programs choose their own names.
        for unsafe_way in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write"] {
            assert!(!js.contains(unsafe_way), "{unsafe_way} would run what a name contains");
        }
    }

    #[test]
    fn session_json_emits_protection_for_the_web_ui() {
        let mut guarded = s("amber-1-1-0-a", "pi");
        guarded.protected = true;
        assert_eq!(session_json(&guarded)["protected"], true);
        assert_eq!(session_json(&s("amber-1-1-0-b", "pi"))["protected"], false);
    }

    // ---- grid borrowing (spec §2.2) -----------------------------------

    /// A hub whose session list the test controls, with no daemon attached
    /// (writes are dropped — these tests assert on Hub STATE, which is what a
    /// restore decision is actually made from).
    fn borrow_hub(sessions: Vec<SessionInfo>) -> std::sync::Arc<Hub> {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("d.sock"), dir.path().to_path_buf());
        hub.inner.lock().unwrap().sessions = sessions;
        std::mem::forget(dir);
        hub
    }

    fn grid(hub: &Hub, name: &str) -> Option<(u16, u16)> {
        let inner = hub.inner.lock().unwrap();
        inner.sessions.iter().find(|s| s.name == name).map(|s| (s.cols, s.rows))
    }

    /// Pretend the daemon applied a resize (the geometry poll would refresh
    /// `sessions` in the real thing).
    fn set_grid(hub: &Hub, name: &str, cols: u16, rows: u16) {
        let mut inner = hub.inner.lock().unwrap();
        if let Some(s) = inner.sessions.iter_mut().find(|s| s.name == name) {
            s.cols = cols;
            s.rows = rows;
        }
    }

    #[test]
    fn prior_is_captured_on_open_never_on_resize() {
        // THE regression test for spec §2.2.1. `sessions` refreshes on a 1 s
        // poll while the browser's resize debounce is 300 ms, so two resizes
        // fit inside one poll window. If `prior` were captured on the first
        // RESIZE instead of on `Open`, the second resize inside the same
        // window would record the PHONE's own grid, and the restore would
        // silently leave the desktop at phone width.
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (id, _rx) = hub.add_client();
        // Desktop grid at the moment this client opens the session.
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-0-a"}"#);

        // Now the cached session list catches up to a PHONE-sized grid before
        // this client's first resize is seen. That happens for real: the pane
        // mounts and its FitAddon resize is debounced 300 ms while the poll
        // refreshes every 1 s, and a reconnecting client meets a pty that is
        // already phone-sized. If `prior` were captured on the first RESIZE,
        // it would record 46x40 here — the phone's own grid — and the restore
        // would be a silent no-op that leaves the desktop at phone width.
        set_grid(&hub, "amber-1-1-0-a", 46, 40);
        hub.handle_browser(id, r#"{"t":"resize","name":"amber-1-1-0-a","cols":48,"rows":41}"#);

        let b = hub.inner.lock().unwrap().borrows["amber-1-1-0-a"];
        assert_eq!(b.prior, (80, 24), "prior must be the grid at OPEN, not whatever the poll last saw");
        assert_eq!(b.set, Some((48, 41)));
    }

    #[test]
    fn release_restores_the_prior_grid() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (id, _rx) = hub.add_client();
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-0-a"}"#);
        hub.handle_browser(id, r#"{"t":"resize","name":"amber-1-1-0-a","cols":46,"rows":40}"#);
        set_grid(&hub, "amber-1-1-0-a", 46, 40);

        hub.handle_browser(id, r#"{"t":"release"}"#);
        assert!(hub.inner.lock().unwrap().borrows.is_empty(), "borrow must be dropped");
        // With no daemon attached the restore frame is dropped, so assert the
        // decision state rather than the wire: the borrow is gone, and the
        // suppression tests below prove the decision itself.
        assert_eq!(grid(&hub, "amber-1-1-0-a"), Some((46, 40)));
    }

    #[test]
    fn release_is_suppressed_when_the_desktop_refit_since() {
        // Last writer wins: a restore must never clobber a newer desktop fit.
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (id, _rx) = hub.add_client();
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-0-a"}"#);
        hub.handle_browser(id, r#"{"t":"resize","name":"amber-1-1-0-a","cols":46,"rows":40}"#);
        // The DESKTOP resized after the phone did.
        set_grid(&hub, "amber-1-1-0-a", 200, 60);

        hub.handle_browser(id, r#"{"t":"release"}"#);
        assert!(hub.inner.lock().unwrap().borrows.is_empty());
        assert_eq!(grid(&hub, "amber-1-1-0-a"), Some((200, 60)), "desktop geometry kept");
    }

    #[test]
    fn a_socket_close_releases_the_borrow() {
        // A phone that leaves Wi-Fi never sends `release`. This is why the
        // borrow map lives in the Hub and not in the browser shim.
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (id, _rx) = hub.add_client();
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-0-a"}"#);
        hub.handle_browser(id, r#"{"t":"resize","name":"amber-1-1-0-a","cols":46,"rows":40}"#);
        assert_eq!(hub.inner.lock().unwrap().borrows.len(), 1);

        hub.remove_client(id);
        assert!(hub.inner.lock().unwrap().borrows.is_empty());
    }

    /// Drain every already-queued frame for `id`, releasing each frame's
    /// reservation exactly as the ws writer thread does after its send.
    fn drain_and_release(hub: &Hub, id: u64, rx: &Receiver<Out>) {
        while let Ok(out) = rx.try_recv() {
            hub.note_out_sent(id, &out);
        }
    }

    #[test]
    fn queued_bytes_return_to_zero() {
        let hub = borrow_hub(vec![s("a", "shell")]);
        let (id, rx) = hub.add_client();
        drain_and_release(&hub, id, &rx);
        {
            let inner = hub.inner.lock().unwrap();
            assert_eq!(inner.clients[0].queued_bytes, 0);
            assert_eq!(inner.clients[0].queued_msgs, 0);
            assert!(inner.clients[0].queued_since.is_none());
            assert_eq!(inner.total_queued_bytes, 0);
        }
        // Reserve one payload + overhead, in-flight included, then release.
        {
            let mut inner = hub.inner.lock().unwrap();
            Hub::queue(
                &mut inner,
                |c| c.id == id,
                Out::Binary(Arc::new(vec![7u8; 100])),
            );
        }
        {
            let inner = hub.inner.lock().unwrap();
            assert_eq!(inner.clients[0].queued_bytes, 100 + OUT_OVERHEAD);
            assert_eq!(inner.clients[0].queued_msgs, 1);
            assert!(inner.clients[0].queued_since.is_some());
            assert_eq!(inner.total_queued_bytes, 100 + OUT_OVERHEAD);
        }
        let sent = recv_out(&rx);
        hub.note_out_sent(id, &sent);
        let inner = hub.inner.lock().unwrap();
        assert_eq!(inner.clients[0].queued_bytes, 0, "reservation leaked after send");
        assert_eq!(inner.clients[0].queued_msgs, 0);
        assert!(inner.clients[0].queued_since.is_none());
        assert_eq!(inner.total_queued_bytes, 0, "global reservation leaked after send");
    }

    #[test]
    fn slow_viewer_cannot_block_controls() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (slow, rx_slow) = hub.add_client();
        let (fast, rx_fast) = hub.add_client();
        drain_and_release(&hub, slow, &rx_slow);
        drain_and_release(&hub, fast, &rx_fast);
        // The slow client holds a grid borrow, as after `open` + `resize`.
        {
            let mut inner = hub.inner.lock().unwrap();
            let pos = inner.clients.iter().position(|c| c.id == slow).unwrap();
            inner.clients[pos].open = Some("amber-1-1-0-a".into());
            inner.borrows.insert(
                "amber-1-1-0-a".into(),
                Borrow { client: slow, prior: (80, 24), set: Some((46, 40)) },
            );
        }
        // A lone maximum-size frame is admitted onto the empty queue; the
        // next byte of backlog then evicts ONLY the slow client.
        {
            let mut inner = hub.inner.lock().unwrap();
            Hub::queue(
                &mut inner,
                |c| c.id == slow,
                Out::Binary(Arc::new(vec![0u8; CLIENT_QUEUE_MAX_BYTES])),
            );
            assert!(inner.clients.iter().any(|c| c.id == slow), "lone frame must be admitted");
            Hub::queue(
                &mut inner,
                |c| c.id == slow,
                Out::Binary(Arc::new(vec![1u8; 1])),
            );
        }
        let inner = hub.inner.lock().unwrap();
        assert!(!inner.clients.iter().any(|c| c.id == slow), "wedged client not evicted");
        assert!(inner.clients.iter().any(|c| c.id == fast), "healthy client was evicted too");
        assert!(inner.borrows.is_empty(), "evicted client's borrow leaked");
        assert_eq!(inner.total_queued_bytes, 0, "evicted reservation not released");
        drop(inner);
        // Control still flows to the healthy client afterwards.
        hub.on_frame(Frame::Control(ControlMsg::Sessions {
            sessions: vec![s("amber-1-1-0-a", "claude")],
        }));
        let mut saw_sessions = false;
        while let Ok(out) = rx_fast.try_recv() {
            if let Out::Text(t) = out {
                if t.contains("\"t\":\"sessions\"") {
                    saw_sessions = true;
                }
            }
        }
        assert!(saw_sessions, "control push never reached the healthy client");
    }

    #[test]
    fn disconnect_frees_borrow_once_and_cancels_the_viewer() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (id, rx) = hub.add_client();
        // Register a viewer exactly as `start_viewer` would (no thread:
        // the registry entry is what teardown must release), plus the
        // borrow `open`+`resize` would have recorded.
        let (handle, _spec) = viewer::new_viewer(id, "amber-1-1-0-a", 7, None);
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.viewers.insert(id, handle);
            inner.borrows.insert(
                "amber-1-1-0-a".into(),
                Borrow { client: id, prior: (80, 24), set: Some((46, 40)) },
            );
            let pos = inner.clients.iter().position(|c| c.id == id).unwrap();
            inner.clients[pos].open = Some("amber-1-1-0-a".into());
        }
        hub.remove_client(id);
        {
            let inner = hub.inner.lock().unwrap();
            assert!(inner.borrows.is_empty(), "borrow not freed on disconnect");
            assert!(inner.viewers.is_empty(), "viewer registration leaked on disconnect");
            assert_eq!(inner.total_queued_bytes, 0, "queue reservation leaked on disconnect");
        }
        // Exactly once: a stale second removal (reader thread finally
        // noticing) finds nothing and changes nothing.
        hub.remove_client(id);
        let inner = hub.inner.lock().unwrap();
        assert!(inner.borrows.is_empty());
        assert!(inner.viewers.is_empty());
        assert_eq!(inner.total_queued_bytes, 0);
        drop(inner);
        let _ = rx;
    }

    #[test]
    fn opening_another_session_releases_the_first() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude"), s("amber-1-1-1-b", "shell")]);
        let (id, _rx) = hub.add_client();
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-0-a"}"#);
        hub.handle_browser(id, r#"{"t":"resize","name":"amber-1-1-0-a","cols":46,"rows":40}"#);
        hub.handle_browser(id, r#"{"t":"open","name":"amber-1-1-1-b"}"#);

        let inner = hub.inner.lock().unwrap();
        assert!(!inner.borrows.contains_key("amber-1-1-0-a"), "first borrow released");
        assert!(inner.borrows.contains_key("amber-1-1-1-b"), "second recorded");
    }

    #[test]
    fn another_clients_release_cannot_take_a_borrow() {
        let hub = borrow_hub(vec![s("amber-1-1-0-a", "claude")]);
        let (a, _ra) = hub.add_client();
        let (b, _rb) = hub.add_client();
        hub.handle_browser(a, r#"{"t":"open","name":"amber-1-1-0-a"}"#);
        hub.handle_browser(a, r#"{"t":"resize","name":"amber-1-1-0-a","cols":46,"rows":40}"#);

        hub.handle_browser(b, r#"{"t":"release"}"#);
        assert_eq!(hub.inner.lock().unwrap().borrows.len(), 1, "not client b's to release");
    }

    #[test]
    fn release_maps_to_no_daemon_control_message() {
        // It acts on Hub state only; the restore Resize it triggers is built by
        // `map_browser_msg` itself, so a browser can never name a geometry
        // through `release`.
        let live = vec![s("amber-1-1-0-a", "claude")];
        assert!(map_browser_msg(&BrowserMsg::Release, Some("amber-1-1-0-a"), &live).is_empty());
    }

    #[test]
    fn parse_browser_msg_accepts_the_whole_whitelist() {
        assert_eq!(
            parse_browser_msg(r#"{"t":"open","name":"amber-1-1-0-a"}"#),
            Some(BrowserMsg::Open { name: "amber-1-1-0-a".into(), cursor: None })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"close","name":"s"}"#),
            Some(BrowserMsg::Close { name: "s".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"focus","name":"s"}"#),
            Some(BrowserMsg::Focus { name: "s".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"create","name":"s","cwd":"/tmp","kind":"shell"}"#),
            Some(BrowserMsg::Create { name: "s".into(), cwd: "/tmp".into(), kind: "shell".into(), title: None })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"set-title","name":"s","title":"Build"}"#),
            Some(BrowserMsg::SetTitle { name: "s".into(), title: Some("Build".into()) })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"set-title","name":"s","title":null}"#),
            Some(BrowserMsg::SetTitle { name: "s".into(), title: None })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"kill","name":"s"}"#),
            Some(BrowserMsg::Kill { name: "s".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"move","from":"s","to":"t"}"#),
            Some(BrowserMsg::Move { from: "s".into(), to: "t".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"suspend","name":"s"}"#),
            Some(BrowserMsg::Suspend { name: "s".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"resume","name":"s"}"#),
            Some(BrowserMsg::Resume { name: "s".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"set-protected","name":"s","protected":true}"#),
            Some(BrowserMsg::SetProtected { name: "s".into(), protected: true })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"resize","name":"s","cols":80,"rows":24}"#),
            Some(BrowserMsg::Resize { name: "s".into(), cols: 80, rows: 24 })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piOpen","name":"pi"}"#),
            Some(BrowserMsg::PiOpen { name: "pi".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piPrompt","name":"pi","message":"hi","delivery":"follow_up"}"#),
            Some(BrowserMsg::PiPrompt {
                name: "pi".into(),
                message: "hi".into(),
                delivery: amber_core::proto::PiDelivery::FollowUp,
            })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piPromptWithAttachments","name":"pi","requestId":"req-1","message":"","delivery":"now","attachments":["att-1"]}"#),
            Some(BrowserMsg::PiPromptWithAttachments {
                name: "pi".into(), request_id: "req-1".into(), message: "".into(),
                delivery: amber_core::proto::PiDelivery::Now, attachments: vec!["att-1".into()],
            })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piUploadChunk","name":"pi","requestId":"req-2","attachmentId":"att-1","offset":0,"data":"YWJj"}"#),
            Some(BrowserMsg::PiUploadChunk {
                name: "pi".into(), request_id: "req-2".into(), attachment_id: "att-1".into(), offset: 0,
                data: "YWJj".into(),
            })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piUploadFinish","name":"pi","requestId":"req-3","attachmentId":"att-1"}"#),
            Some(BrowserMsg::PiUploadFinish { name: "pi".into(), request_id: "req-3".into(), attachment_id: "att-1".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piSubagentStatus","name":"pi","requestId":"status-1"}"#),
            Some(BrowserMsg::PiSubagentStatus { name: "pi".into(), request_id: "status-1".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piSubagentTranscript","name":"pi","requestId":"transcript-1","runId":"run-1","index":2}"#),
            Some(BrowserMsg::PiSubagentTranscript {
                name: "pi".into(), request_id: "transcript-1".into(), run_id: "run-1".into(), index: Some(2),
            })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piSubagentControl","name":"pi","requestId":"control-1","action":"steer","runId":"run-1","message":"continue"}"#),
            Some(BrowserMsg::PiSubagentControl {
                name: "pi".into(), request_id: "control-1".into(),
                action: amber_core::proto::PiSubagentAction::Steer, run_id: "run-1".into(),
                child_id: None, index: None, message: Some("continue".into()),
            })
        );
        assert!(parse_browser_msg(r#"{"t":"piSubagentControl","name":"pi","requestId":"indexed","action":"steer","runId":"run-1","index":2,"message":"continue"}"#).is_none());
        assert!(parse_browser_msg(r#"{"t":"piSubagentControl","name":"pi","requestId":"child","action":"stop","runId":"run-1","childId":"child-1"}"#).is_none());
        assert_eq!(
            parse_browser_msg(r#"{"t":"piAbort","name":"pi"}"#),
            Some(BrowserMsg::PiAbort { name: "pi".into() })
        );
        assert_eq!(
            parse_browser_msg(r#"{"t":"piThinking","name":"pi","level":"high"}"#),
            Some(BrowserMsg::PiThinking { name: "pi".into(), level: "high".into() })
        );
        for junk in [
            "",
            "not json",
            "[]",
            r#"{"t":"rename","from":"s","to":"t"}"#,
            r#"{"t":"snapshot"}"#,
            r#"{"t":"dumpbacklog","name":"s"}"#,
            r#"{"t":"reportrunstate","name":"s","state":"claude"}"#,
            r#"{"t":"open"}"#,
            r#"{"t":"open","name":123}"#,
            r#"{"name":"s"}"#,
            // resize with a non-numeric or out-of-u16-range cols/rows must
            // not parse at all (never a BrowserMsg carrying garbage that
            // `map_browser_msg` then has to bounds-check).
            r#"{"t":"resize","name":"s","cols":"wide","rows":24}"#,
            r#"{"t":"resize","name":"s","cols":999999,"rows":24}"#,
            r#"{"t":"resize","name":"s","rows":24}"#,
            r#"{"t":"piPrompt","name":"pi","message":"hi","delivery":"later"}"#,
            r#"{"t":"piSubagentControl","name":"pi","requestId":"x","action":"spawn","runId":"run"}"#,
            r#"{"t":"piSubagentTranscript","name":"pi","requestId":"x","runId":"run","index":-1}"#,
            r#"{"t":"tasks","open":[],"history":true}"#,
            r#"{"t":"tasks","id":-1,"open":[],"history":true}"#,
            r#"{"t":"tasks","id":1,"open":[1],"history":true}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":-1,"startTime":7,"wholeTree":false,"action":"end"}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":"1","startTime":7,"wholeTree":false,"action":"end"}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":4294967337,"startTime":7,"wholeTree":false,"action":"end"}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":41,"wholeTree":false,"action":"end"}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":41,"startTime":7,"action":"end"}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":41,"startTime":7,"wholeTree":false,"action":"kill"}"#,
            r#"{"t":"task-action","name":"s","pid":41,"startTime":7,"wholeTree":false,"action":"end"}"#,
        ] {
            assert_eq!(parse_browser_msg(junk), None, "must ignore {junk:?}");
        }
    }

    /// Every control message the browser must never be able to cause (spec §4,
    /// widened by the pane-parity pass and the 2026-08-01 resize reversal).
    /// `Snapshot`/`ReportRunState` are daemon/supervisor-internal; `Resize` is
    /// deliberately NOT here any more — it is validated (live + bounds), not
    /// forbidden — see `map_browser_msg_resize_validates_session_and_bounds`.
    fn is_forbidden(msg: &ControlMsg) -> bool {
        // `DumpBacklog` is deliberately NOT here: the 2026-08-01 webapp pivot
        // widened the whitelist to include it (spec §3 "Backlog" row) behind
        // its own `live(name)` gate in `map_browser_msg`. `Resize` is
        // deliberately NOT here either, as of the 2026-08-01 resize reversal:
        // it is validated (live + bounds), not forbidden.
        matches!(
            msg,
            ControlMsg::Snapshot
                | ControlMsg::ReportRunState { .. }
                | ControlMsg::SupervisorHello { .. }
                | ControlMsg::SupervisorCommand { .. }
                | ControlMsg::WatchMemoryGuard { .. }
        )
    }

    #[test]
    fn pi_browser_commands_are_pi_only_bounded_and_never_attach_the_pty() {
        let live = [s("pi", "pi"), s("shell", "shell")];
        assert_eq!(
            map_browser_msg(&BrowserMsg::PiOpen { name: "pi".into() }, None, &live),
            vec![
                ControlMsg::WatchPiEvents { version: 1 },
                ControlMsg::PiBridgeCommand {
                    name: "pi".into(),
                    command: amber_core::proto::PiCommand::Snapshot,
                },
            ]
        );
        assert_eq!(
            map_browser_msg(&BrowserMsg::PiOpen { name: "pi".into() }, Some("pi"), &live),
            vec![
                ControlMsg::Detach { name: "pi".into() },
                ControlMsg::WatchPiEvents { version: 1 },
                ControlMsg::PiBridgeCommand {
                    name: "pi".into(),
                    command: amber_core::proto::PiCommand::Snapshot,
                },
            ]
        );
        assert!(map_browser_msg(&BrowserMsg::PiOpen { name: "shell".into() }, None, &live).is_empty());
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiPrompt {
                    name: "pi".into(), message: "hello".into(),
                    delivery: amber_core::proto::PiDelivery::Now,
                },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::Prompt {
                    message: "hello".into(), delivery: amber_core::proto::PiDelivery::Now,
                },
            }]
        );
        assert!(map_browser_msg(
            &BrowserMsg::PiPrompt {
                name: "pi".into(), message: " ".into(),
                delivery: amber_core::proto::PiDelivery::Now,
            },
            None,
            &live,
        ).is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::PiPrompt {
                name: "pi".into(), message: "x".repeat(64 * 1024 + 1),
                delivery: amber_core::proto::PiDelivery::Now,
            },
            None,
            &live,
        ).is_empty());
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiPromptWithAttachments {
                    name: "pi".into(), request_id: "req-1".into(), message: "".into(),
                    delivery: amber_core::proto::PiDelivery::Now, attachments: vec!["att-1".into()],
                },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::PromptWithAttachments {
                    request_id: "req-1".into(), message: "".into(),
                    delivery: amber_core::proto::PiDelivery::Now, attachments: vec!["att-1".into()],
                },
            }]
        );
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiSubagentStatus { name: "pi".into(), request_id: "status-1".into() },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::SubagentStatus { request_id: "status-1".into() },
            }]
        );
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiSubagentTranscript {
                    name: "pi".into(), request_id: "transcript-1".into(), run_id: "run-1".into(), index: Some(2),
                },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::SubagentTranscript {
                    request_id: "transcript-1".into(), run_id: "run-1".into(), index: Some(2),
                },
            }]
        );
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiSubagentControl {
                    name: "pi".into(), request_id: "control-1".into(),
                    action: amber_core::proto::PiSubagentAction::Steer, run_id: "run-1".into(),
                    child_id: None, index: None, message: Some("continue".into()),
                },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::SubagentControl {
                    request_id: "control-1".into(), action: amber_core::proto::PiSubagentAction::Steer,
                    run_id: "run-1".into(), child_id: None, index: None, message: Some("continue".into()),
                },
            }]
        );
        assert!(map_browser_msg(
            &BrowserMsg::PiSubagentControl {
                name: "pi".into(), request_id: "indexed".into(),
                action: amber_core::proto::PiSubagentAction::Steer, run_id: "run-1".into(),
                child_id: None, index: Some(2), message: Some("continue".into()),
            },
            None,
            &live,
        ).is_empty(), "browser index controls remain unsupported");
        assert!(map_browser_msg(
            &BrowserMsg::PiSubagentControl {
                name: "pi".into(), request_id: "child".into(),
                action: amber_core::proto::PiSubagentAction::Stop, run_id: "run-1".into(),
                child_id: Some("child-1".into()), index: None, message: None,
            },
            None,
            &live,
        ).is_empty(), "browser child controls remain unsupported");
        assert!(map_browser_msg(
            &BrowserMsg::PiSubagentControl {
                name: "pi".into(), request_id: "bad".into(),
                action: amber_core::proto::PiSubagentAction::Steer, run_id: "fleet-1".into(),
                child_id: Some("child-1".into()), index: None, message: Some("continue".into()),
            },
            None,
            &live,
        ).is_empty(), "fleet keys and child ids must not be interchangeable with steer targets");
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::PiUploadChunk {
                    name: "pi".into(), request_id: "req-2".into(), attachment_id: "att-1".into(),
                    offset: 0, data: "YWJj".into(),
                },
                None,
                &live,
            ),
            vec![ControlMsg::PiBridgeCommand {
                name: "pi".into(),
                command: amber_core::proto::PiCommand::UploadChunk {
                    request_id: "req-2".into(), attachment_id: "att-1".into(), offset: 0,
                    data: "YWJj".into(),
                },
            }]
        );
        assert!(map_browser_msg(
            &BrowserMsg::PiPromptWithAttachments {
                name: "shell".into(), request_id: "req".into(), message: "x".into(),
                delivery: amber_core::proto::PiDelivery::Now, attachments: vec!["att".into()],
            },
            None,
            &live,
        ).is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::PiThinking { name: "pi".into(), level: "extreme".into() },
            None,
            &live,
        ).is_empty());
    }

    #[test]
    fn pi_commands_require_the_same_clients_semantic_open() {
        let hub = borrow_hub(vec![s("pi", "pi")]);
        let (id, rx) = hub.add_client();
        let _ = recv_out(&rx);
        let _ = recv_out(&rx);

        hub.handle_browser(id, r#"{"t":"piPrompt","name":"pi","message":"hi","delivery":"now"}"#);
        let Out::Text(error) = recv_out(&rx) else { panic!("expected text error") };
        assert!(error.contains("does not match"), "{error}");

        hub.handle_browser(id, r#"{"t":"piOpen","name":"pi"}"#);
        let inner = hub.inner.lock().unwrap();
        let client = inner.clients.iter().find(|client| client.id == id).unwrap();
        assert_eq!(client.pi.as_deref(), Some("pi"));
        assert!(client.open.is_none(), "semantic Pi open attached the PTY");
    }

    #[test]
    fn map_browser_msg_attaches_and_detaches_only() {
        let live = [s("s", "shell"), s("t", "shell")];
        // open with nothing open -> just Attach.
        assert_eq!(
            map_browser_msg(&BrowserMsg::Open { name: "s".into(), cursor: None }, None, &live),
            vec![ControlMsg::Attach { name: "s".into(), raw_client: false, preview: false, resume: None }]
        );
        // open while another is open -> switch (Detach old, Attach new).
        assert_eq!(
            map_browser_msg(&BrowserMsg::Open { name: "t".into(), cursor: None }, Some("s"), &live),
            vec![
                ControlMsg::Detach { name: "s".into() },
                ControlMsg::Attach { name: "t".into(), raw_client: false, preview: false, resume: None },
            ]
        );
        // re-open the same session -> no churn.
        assert_eq!(
            map_browser_msg(&BrowserMsg::Open { name: "s".into(), cursor: None }, Some("s"), &live),
            vec![ControlMsg::Attach { name: "s".into(), raw_client: false, preview: false, resume: None }]
        );
        // close -> Detach.
        assert_eq!(
            map_browser_msg(&BrowserMsg::Close { name: "s".into() }, Some("s"), &live),
            vec![ControlMsg::Detach { name: "s".into() }]
        );
    }

    #[test]
    fn map_browser_msg_ignores_names_not_in_the_live_set() {
        // A browser naming a session the daemon does not have must not reach
        // the daemon at all (spec §5: "only for a name currently in the live
        // session list").
        let live = [s("s", "shell")];
        assert!(map_browser_msg(&BrowserMsg::Open { name: "ghost".into(), cursor: None }, None, &live).is_empty());
        assert!(map_browser_msg(&BrowserMsg::Close { name: "ghost".into() }, None, &live)
            .is_empty());
        assert!(map_browser_msg(&BrowserMsg::Focus { name: "ghost".into() }, None, &live)
            .is_empty());
    }

    #[test]
    fn browser_focus_reaches_only_live_sessions() {
        let live = [s("live", "shell")];
        assert_eq!(
            map_browser_msg(&BrowserMsg::Focus { name: "live".into() }, None, &live),
            vec![ControlMsg::Focus { name: "live".into() }]
        );
        assert!(map_browser_msg(&BrowserMsg::Focus { name: "missing".into() }, None, &live)
            .is_empty());
    }

    #[test]
    fn set_title_reaches_only_a_known_session() {
        let live = [s("amber-1-1-0-aa", "shell")];
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::SetTitle { name: "amber-1-1-0-aa".into(), title: Some("Build".into()) },
                None,
                &live,
            ),
            vec![ControlMsg::SetTitle { name: "amber-1-1-0-aa".into(), title: Some("Build".into()) }],
        );
        assert!(map_browser_msg(
            &BrowserMsg::SetTitle { name: "missing".into(), title: None }, None, &live,
        ).is_empty());
    }

    #[test]
    fn create_requires_the_pane_grammar_and_a_known_kind() {
        let live = [s("amber-1-1-0-aa", "shell")];
        let mk = |name: &str, kind: &str| {
            map_browser_msg(
                &BrowserMsg::Create { name: name.into(), cwd: "/tmp".into(), kind: kind.into(), title: None },
                None,
                &live,
            )
        };
        assert_eq!(mk("amber-1-1-1-bb", "shell").len(), 1);
        assert_eq!(mk("amber-1-1-1-bb", "grok").len(), 1);
        assert_eq!(mk("amber-1-1-1-bb", "opencode").len(), 1);
        // Outside the pane grammar: no pane could ever show it, and `s<n>`
        // would shadow the bare-`amber` CLI namespace.
        assert!(mk("s3", "shell").is_empty());
        assert!(mk("amber-1-1-1-bb!", "shell").is_empty());
        assert!(mk("browser-1-1-1-bb", "shell").is_empty());
        // Unknown kind.
        assert!(mk("amber-1-1-1-bb", "bash").is_empty());
        // A name that is already live.
        assert!(mk("amber-1-1-0-aa", "shell").is_empty());
    }

    #[test]
    fn create_requires_an_existing_cwd() {
        let live: [SessionInfo; 0] = [];
        let out = map_browser_msg(
            &BrowserMsg::Create {
                name: "amber-1-1-0-aa".into(),
                cwd: "/definitely/not/a/real/dir".into(),
                kind: "shell".into(),
                title: None,
            },
            None,
            &live,
        );
        assert!(out.is_empty(), "a non-existent cwd must be refused: {out:?}");
    }

    #[test]
    fn kill_and_move_only_touch_live_sessions_and_valid_targets() {
        let live = [s("amber-1-1-0-aa", "shell")];
        assert!(matches!(
            map_browser_msg(&BrowserMsg::Kill { name: "amber-1-1-0-aa".into() }, None, &live)
                .as_slice(),
            [ControlMsg::Kill { .. }]
        ));
        assert!(map_browser_msg(&BrowserMsg::Kill { name: "nope".into() }, None, &live).is_empty());

        assert!(matches!(
            map_browser_msg(
                &BrowserMsg::Move { from: "amber-1-1-0-aa".into(), to: "amber-2-1-0-aa".into() },
                None,
                &live
            )
            .as_slice(),
            [ControlMsg::Rename { .. }]
        ));
        // Target outside the grammar.
        assert!(map_browser_msg(
            &BrowserMsg::Move { from: "amber-1-1-0-aa".into(), to: "s9".into() },
            None,
            &live
        )
        .is_empty());
        // Source not live.
        assert!(map_browser_msg(
            &BrowserMsg::Move { from: "ghost".into(), to: "amber-2-1-0-aa".into() },
            None,
            &live
        )
        .is_empty());
    }

    #[test]
    fn suspend_and_resume_are_refused_for_non_agent_sessions() {
        let live = [
            s("amber-1-1-0-aa", "shell"),
            s("amber-1-1-1-bb", "claude"),
            s("amber-1-1-2-cc", "grok"),
            s("amber-1-1-3-dd", "opencode"),
        ];
        for kind_name in ["amber-1-1-1-bb", "amber-1-1-2-cc", "amber-1-1-3-dd"] {
            assert_eq!(
                map_browser_msg(&BrowserMsg::Suspend { name: kind_name.into() }, None, &live).len(),
                1,
                "agent {kind_name} should suspend"
            );
            assert_eq!(
                map_browser_msg(&BrowserMsg::Resume { name: kind_name.into() }, None, &live).len(),
                1,
                "agent {kind_name} should resume"
            );
        }
        // A shell has no supervisor to signal — refuse before the daemon has to.
        assert!(
            map_browser_msg(&BrowserMsg::Suspend { name: "amber-1-1-0-aa".into() }, None, &live)
                .is_empty()
        );
        assert!(
            map_browser_msg(&BrowserMsg::Resume { name: "amber-1-1-0-aa".into() }, None, &live)
                .is_empty()
        );
    }

    #[test]
    fn dump_backlog_is_gated_on_liveness_like_kill() {
        let live = [s("amber-1-1-0-aa", "shell")];
        assert_eq!(
            parse_browser_msg(r#"{"t":"dumpBacklog","name":"amber-1-1-0-aa"}"#),
            Some(BrowserMsg::DumpBacklog { name: "amber-1-1-0-aa".into() })
        );
        assert!(matches!(
            map_browser_msg(
                &BrowserMsg::DumpBacklog { name: "amber-1-1-0-aa".into() },
                None,
                &live
            )
            .as_slice(),
            [ControlMsg::DumpBacklog { name }] if name == "amber-1-1-0-aa"
        ));
        assert!(
            map_browser_msg(&BrowserMsg::DumpBacklog { name: "ghost".into() }, None, &live).is_empty(),
            "a dump request for a dead/unknown session must not reach the daemon"
        );
    }

    #[test]
    fn snapshot_and_reportrunstate_remain_unreachable() {
        // There is no BrowserMsg that parses to them, so no mapping exists.
        // (`resize` used to be in this list — it now parses, see
        // `map_browser_msg_resize_validates_session_and_bounds` for its gate.)
        for text in [
            r#"{"t":"snapshot"}"#,
            r#"{"t":"dumpbacklog","name":"amber-1-1-0-aa"}"#,
            r#"{"t":"reportrunstate","name":"amber-1-1-0-aa","state":"claude"}"#,
        ] {
            assert!(parse_browser_msg(text).is_none(), "{text} parsed");
        }
    }

    #[test]
    fn map_browser_msg_resize_validates_session_and_bounds() {
        let live = [s("s", "shell")];
        // Live session, in-bounds size -> reaches the daemon, constructed
        // (not passed through) from the validated name/cols/rows.
        assert_eq!(
            map_browser_msg(&BrowserMsg::Resize { name: "s".into(), cols: 80, rows: 24 }, None, &live),
            vec![ControlMsg::Resize { name: "s".into(), cols: 80, rows: 24 }]
        );
        // Dead/unknown session -> nothing reaches the daemon.
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "ghost".into(), cols: 80, rows: 24 },
            None,
            &live
        )
        .is_empty());
        // Below the floor (a crushed/backgrounded browser window) -> rejected,
        // never clamped up to something plausible-looking.
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "s".into(), cols: 1, rows: 1 },
            None,
            &live
        )
        .is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "s".into(), cols: RESIZE_MIN_COLS - 1, rows: 24 },
            None,
            &live
        )
        .is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "s".into(), cols: 80, rows: RESIZE_MIN_ROWS - 1 },
            None,
            &live
        )
        .is_empty());
        // Above the ceiling -> rejected.
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "s".into(), cols: RESIZE_MAX_COLS + 1, rows: 24 },
            None,
            &live
        )
        .is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::Resize { name: "s".into(), cols: 80, rows: RESIZE_MAX_ROWS + 1 },
            None,
            &live
        )
        .is_empty());
        // Exactly at the floor/ceiling -> accepted (inclusive bounds).
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::Resize { name: "s".into(), cols: RESIZE_MIN_COLS, rows: RESIZE_MIN_ROWS },
                None,
                &live
            ),
            vec![ControlMsg::Resize { name: "s".into(), cols: RESIZE_MIN_COLS, rows: RESIZE_MIN_ROWS }]
        );
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::Resize { name: "s".into(), cols: RESIZE_MAX_COLS, rows: RESIZE_MAX_ROWS },
                None,
                &live
            ),
            vec![ControlMsg::Resize { name: "s".into(), cols: RESIZE_MAX_COLS, rows: RESIZE_MAX_ROWS }]
        );
    }

    #[test]
    fn no_browser_input_can_reach_a_forbidden_control_message() {
        // Exhaustive over the parseable surface: every JSON the browser could
        // send, crossed with every open-state and live-set, must never produce
        // Snapshot/ReportRunState, and every message it DOES produce is one of
        // the widened whitelist's variants — Resize included, but ONLY within
        // `map_browser_msg`'s bounds (checked in the loop below).
        let live = [s("s", "shell"), s("t", "shell"), s("pi", "pi")];
        let texts = [
            r#"{"t":"open","name":"s"}"#,
            r#"{"t":"open","name":"ghost"}"#,
            r#"{"t":"close","name":"s"}"#,
            r#"{"t":"close","name":"ghost"}"#,
            r#"{"t":"focus","name":"s"}"#,
            r#"{"t":"resize","name":"s","cols":80,"rows":24}"#,
            r#"{"t":"kill","name":"s"}"#,
            r#"{"t":"create","name":"s","cwd":"/tmp","kind":"shell"}"#,
            r#"{"t":"rename","from":"s","to":"t"}"#,
            r#"{"t":"move","from":"s","to":"amber-1-1-0-aa"}"#,
            r#"{"t":"suspend","name":"s"}"#,
            r#"{"t":"resume","name":"s"}"#,
            r#"{"t":"dumpbacklog","name":"s"}"#,
            r#"{"t":"dumpBacklog","name":"s"}"#,
            r#"{"t":"piOpen","name":"pi"}"#,
            r#"{"t":"piPrompt","name":"pi","message":"hi","delivery":"now"}"#,
            r#"{"t":"piAbort","name":"pi"}"#,
            r#"{"t":"piThinking","name":"pi","level":"high"}"#,
            r#"{"t":"resolve-pause","name":"s","action":"stop-biggest-job","since":7}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":600}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":9000000}"#,
            r#"{"t":"set-memory-limit","name":"s","mb":null}"#,
            r#"{"t":"tasks","id":1,"open":["s","ghost"],"history":true}"#,
            r#"{"t":"task-action","id":2,"name":"s","pid":41,"startTime":7,"wholeTree":true,"action":"force-end"}"#,
            r#"{"t":"task-action","id":2,"name":"ghost","pid":41,"startTime":7,"wholeTree":true,"action":"end"}"#,
            r#"{"t":"agent-turn","name":"s"}"#,
            r#"{"t":"watch-memory-guard","version":1}"#,
            r#"{"t":"snapshot"}"#,
            r#"{"t":"input","name":"s","data":"eA=="}"#,
            "garbage",
        ];
        for text in texts {
            let Some(msg) = parse_browser_msg(text) else { continue };
            for open in [None, Some("s"), Some("t")] {
                for set in [&live[..], &[][..]] {
                    for out in map_browser_msg(&msg, open, set) {
                        assert!(!is_forbidden(&out), "{text:?} produced {out:?}");
                        assert!(
                            matches!(
                                out,
                                ControlMsg::Attach { .. }
                                    | ControlMsg::Detach { .. }
                                    | ControlMsg::Focus { .. }
                                    | ControlMsg::Create { .. }
                                    | ControlMsg::Kill { .. }
                                    | ControlMsg::Rename { .. }
                                    | ControlMsg::Suspend { .. }
                                    | ControlMsg::Resume { .. }
                                    | ControlMsg::DumpBacklog { .. }
                                    | ControlMsg::Resize { .. }
                                    | ControlMsg::WatchPiEvents { .. }
                                    | ControlMsg::PiBridgeCommand { .. }
                                    | ControlMsg::ResolvePause { .. }
                                    | ControlMsg::SetPaneMemoryLimit { mb: None | Some(512..=1_048_576), .. }
                                    | ControlMsg::GetTasks { .. }
                                    | ControlMsg::TaskAction { .. }
                            ),
                            "{text:?} produced non-whitelisted {out:?}"
                        );
                        // A Resize that DID make it out must be within bounds —
                        // the whitelist match above only checks the variant,
                        // not that map_browser_msg actually enforced its gate.
                        if let ControlMsg::Resize { cols, rows, .. } = out {
                            assert!(
                                (RESIZE_MIN_COLS..=RESIZE_MAX_COLS).contains(&cols)
                                    && (RESIZE_MIN_ROWS..=RESIZE_MAX_ROWS).contains(&rows),
                                "{text:?} produced an out-of-bounds Resize {cols}x{rows}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn status_json_lists_open_sessions_per_client() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (id, _rx) = hub.add_client();
        hub.inner.lock().unwrap().clients[0].open = Some("amber-1-1-0-ab".into());

        let body = hub.status_json(7717);
        let v: serde_json::Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["port"], 7717);
        assert_eq!(v["clients"][0]["id"], id);
        assert_eq!(v["clients"][0]["open"], "amber-1-1-0-ab");
        // Phase B (spec §2.2) fills this; the field exists now so the payload
        // shape does not change under the app when it lands.
        assert!(v["clients"][0]["borrow"].is_null());
        assert!(v["uptime_secs"].is_number());
        assert!(v["sessions"].is_number());
    }

    #[test]
    fn status_json_never_carries_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let body = hub.status_json(7717);
        // The desktop dialog polls this every 3 s. A token here would sit in
        // renderer memory and every IPC trace continuously.
        assert!(!body.contains("t="), "{body}");
        assert!(!body.contains("token"), "{body}");
    }

    #[test]
    fn load_token_reads_but_never_creates() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_token(dir.path()), None);
        // The read must not have minted one — that is the whole point.
        assert!(!dir.path().join(TOKEN_FILE).exists());

        let made = load_or_create_token(dir.path(), false).unwrap();
        assert_eq!(load_token(dir.path()).as_deref(), Some(made.as_str()));
    }

    #[test]
    fn token_creation_uses_platform_private_file() {
        let root = tempfile::tempdir().unwrap();
        let token = load_or_create_token(root.path(), false).unwrap();

        assert_eq!(token.len(), 43);
        assert!(crate::platform::is_user_private(&root.path().join(TOKEN_FILE)).unwrap());
    }

    #[test]
    fn pi_events_are_routed_only_to_the_matching_semantic_socket() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (a, rx_a) = hub.add_client();
        let (b, rx_b) = hub.add_client();
        for rx in [&rx_a, &rx_b] {
            let _ = recv_out(rx);
            let _ = recv_out(rx);
        }
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.clients.iter_mut().find(|c| c.id == a).unwrap().pi = Some("pi-a".into());
            inner.clients.iter_mut().find(|c| c.id == b).unwrap().pi = Some("pi-b".into());
        }

        hub.on_frame(Frame::Control(ControlMsg::PiEvent {
            name: "pi-a".into(),
            seq: 3,
            event: serde_json::json!({"kind":"agent_start"}),
        }));

        let Out::Text(text) = recv_out(&rx_a) else { panic!("expected text event") };
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["t"], "piEvent");
        assert_eq!(json["name"], "pi-a");
        assert!(rx_b.try_recv().is_err(), "event leaked to another Pi pane");
    }

    #[test]
    fn memory_pressure_reaches_control_sockets_only() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (_a, rx_a) = hub.add_client();
        let (_b, rx_b) = hub.add_client();
        let (pane_id, rx_pane) = hub.add_client();
        for rx in [&rx_a, &rx_b, &rx_pane] {
            let _ = recv_out(rx);
            let _ = recv_out(rx);
        }
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.clients.iter_mut().find(|c| c.id == pane_id).unwrap().open =
                Some("amber-1-1-0-a".into());
        }

        hub.on_frame(Frame::Control(ControlMsg::MemoryPressure {
            level: "critical".into(),
            current_kb: 7_000_000,
            budget_kb: 8_000_000,
            blocked: false,
        }));

        for rx in [&rx_a, &rx_b] {
            let Out::Text(text) = recv_out(rx) else { panic!("expected pressure text") };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                serde_json::json!({
                    "t": "memoryPressure",
                    "level": "critical",
                    "current_kb": 7_000_000,
                    "budget_kb": 8_000_000,
                    "blocked": false,
                })
            );
        }
        assert!(rx_pane.try_recv().is_err(), "pane socket took memory pressure");
    }

    #[test]
    fn resource_pressure_reaches_control_sockets_only() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (_a, rx_a) = hub.add_client();
        let (_b, rx_b) = hub.add_client();
        let (pane_id, rx_pane) = hub.add_client();
        for rx in [&rx_a, &rx_b, &rx_pane] {
            let _ = recv_out(rx);
            let _ = recv_out(rx);
        }
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.clients.iter_mut().find(|c| c.id == pane_id).unwrap().open =
                Some("amber-1-1-0-a".into());
        }

        hub.on_frame(Frame::Control(ControlMsg::ResourcePressure {
            level: amber_core::proto::ResourcePressureLevel::Critical,
            causes: vec![amber_core::proto::ResourcePressureCause::Cpu],
            blocked: false,
        }));

        for rx in [&rx_a, &rx_b] {
            let Out::Text(text) = recv_out(rx) else { panic!("expected resource-pressure text") };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).unwrap(),
                serde_json::json!({
                    "t": "resourcePressure",
                    "level": "critical",
                    "causes": ["cpu"],
                    "blocked": false,
                })
            );
        }
        assert!(rx_pane.try_recv().is_err(), "pane socket took resource pressure");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_link_subscribes_to_sessions_pressure_and_the_memory_guard() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-daemon.sock");
        let listener = transport::bind(&sock).unwrap();
        let hub = Hub::new(sock, dir.path().to_path_buf());
        {
            let hub = Arc::clone(&hub);
            thread::spawn(move || run_daemon_link(hub));
        }

        let conn = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut conn_read, _conn_write) = conn.into_split().unwrap();
        let mut reader = FrameReader::new(&mut conn_read);
        let frames = [reader.next(), reader.next(), reader.next(), reader.next()];
        // Asked first, so that its answer is there before the sessions are.
        assert_eq!(frames[0], Frame::Control(ControlMsg::GetCapabilities));
        for wanted in [
            ControlMsg::WatchSessions,
            ControlMsg::WatchMemoryPressure { version: 2 },
            ControlMsg::WatchMemoryGuard { version: 1 },
        ] {
            assert!(frames.contains(&Frame::Control(wanted.clone())), "no {wanted:?} in {frames:?}");
        }
    }

    #[test]
    fn task_messages_reach_only_live_sessions() {
        let live = [s("a", "shell"), s("b", "claude")];
        let ask = |text: &str| map_browser_msg(&parse_browser_msg(text).unwrap(), None, &live);
        assert_eq!(
            ask(r#"{"t":"tasks","id":1,"open":["b","ghost","b"],"history":true}"#),
            [ControlMsg::GetTasks { request_id: 1, open: vec!["b".into()], history: true }]
        );
        assert_eq!(
            ask(r#"{"t":"task-action","id":2,"name":"a","pid":41,"startTime":7,"wholeTree":true,"action":"force-end"}"#),
            [ControlMsg::TaskAction {
                request_id: 2,
                pane: "a".into(),
                pid: 41,
                start_time: 7,
                whole_tree: true,
                action: amber_core::tasks::TaskSignal::ForceEnd,
            }]
        );
        let ghost = r#"{"t":"task-action","id":2,"name":"ghost","pid":41,"startTime":7,"wholeTree":true,"action":"end"}"#;
        assert!(ask(ghost).is_empty());
    }

    /// A hub with a daemon that the test plays.
    #[cfg(unix)]
    struct PlayedDaemon {
        hub: Arc<Hub>,
        frames: Receiver<Frame>,
        out: LocalWriter,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl PlayedDaemon {
        /// One session, `a`, which every browser already knows about.
        fn with_features(features: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("fake-daemon.sock");
            let listener = transport::bind(&sock).unwrap();
            let hub = Hub::new(sock, dir.path().to_path_buf());
            {
                let hub = Arc::clone(&hub);
                thread::spawn(move || run_daemon_link(hub));
            }
            let (mut read, mut out) = listener.accept().unwrap().into_split().unwrap();
            let (tx, frames) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let (mut dec, mut buf) = (Decoder::new(), [0u8; 4096]);
                loop {
                    match read.read_with_timeout(&mut buf, Duration::from_secs(60)) {
                        Ok(n @ 1..) => dec.feed(&buf[..n]),
                        _ => return,
                    }
                    while let Some(frame) = dec.next_frame().unwrap() {
                        let _ = tx.send(frame);
                    }
                }
            });
            let features = features.iter().map(|f| f.to_string()).collect();
            conn_write(&mut out, &Frame::Control(ControlMsg::Capabilities { features }));
            conn_write(&mut out, &Frame::Control(ControlMsg::Sessions { sessions: vec![s("a", "shell")] }));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !hub.inner.lock().unwrap().snapshot_received {
                assert!(Instant::now() < deadline, "the hub never got the sessions");
                thread::sleep(Duration::from_millis(5));
            }
            Self { hub, frames, out, _dir: dir }
        }

        fn browser(&self) -> (u64, Receiver<Out>) {
            let (id, rx) = self.hub.add_client();
            let _sessions = recv_out(&rx);
            (id, rx)
        }

        /// The number of the next request for the task manager.
        fn next_request(&self) -> u64 {
            loop {
                let frame = self.frames.recv_timeout(Duration::from_secs(5)).expect("no request came");
                if let Frame::Control(
                    ControlMsg::GetTasks { request_id, .. } | ControlMsg::TaskAction { request_id, .. },
                ) = frame
                {
                    return request_id;
                }
            }
        }

        fn requests_so_far(&self) -> usize {
            thread::sleep(Duration::from_millis(100));
            let is_request = |frame: &Frame| {
                matches!(
                    frame,
                    Frame::Control(ControlMsg::GetTasks { .. } | ControlMsg::TaskAction { .. })
                )
            };
            self.frames.try_iter().filter(is_request).count()
        }

        fn list(&mut self, request_id: u64, source: &str) {
            let report = amber_core::tasks::TasksReport { source: source.into(), ..Default::default() };
            conn_write(&mut self.out, &Frame::Control(ControlMsg::Tasks { request_id, report }));
        }
    }

    fn json_out(rx: &Receiver<Out>) -> serde_json::Value {
        let Out::Text(text) = recv_out(rx) else { panic!("expected text") };
        serde_json::from_str(&text).unwrap()
    }

    const ASK_TASKS: &str = r#"{"t":"tasks","id":1,"open":["a"],"history":false}"#;
    const END_TASK: &str = r#"{"t":"task-action","id":1,"name":"a","pid":41,"startTime":7,"wholeTree":false,"action":"end"}"#;

    #[cfg(unix)]
    #[test]
    fn each_browser_gets_only_its_own_task_answers() {
        let mut daemon = PlayedDaemon::with_features(&[proto::FEATURE_TASK_MANAGER]);
        let ((one, one_rx), (two, two_rx), (gone, gone_rx)) =
            (daemon.browser(), daemon.browser(), daemon.browser());
        // All of them use the same number.
        daemon.hub.handle_browser(one, ASK_TASKS);
        let first = daemon.next_request();
        daemon.hub.handle_browser(two, ASK_TASKS);
        let second = daemon.next_request();
        daemon.hub.handle_browser(gone, ASK_TASKS);
        let third = daemon.next_request();
        daemon.hub.remove_client(gone);

        daemon.list(third, "for nobody");
        daemon.list(second, "for two");
        daemon.list(first, "for one");
        for (rx, source) in [(&one_rx, "for one"), (&two_rx, "for two")] {
            let answer = json_out(rx);
            assert_eq!((&answer["t"], &answer["id"]), (&"tasks".into(), &1.into()));
            assert_eq!(answer["report"]["source"], source);
            assert!(rx.try_recv().is_err(), "someone else's answer");
        }
        assert!(gone_rx.try_recv().is_err());

        daemon.hub.handle_browser(two, END_TASK);
        let request_id = daemon.next_request();
        let done = ControlMsg::TaskActionDone { request_id, reached: 1, error: None };
        conn_write(&mut daemon.out, &Frame::Control(done));
        assert_eq!(
            json_out(&two_rx),
            serde_json::json!({ "t": "task-action-done", "id": 1, "reached": 1, "error": null })
        );
        assert!(one_rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_browser_has_at_most_four_task_requests_open() {
        let mut daemon = PlayedDaemon::with_features(&[proto::FEATURE_TASK_MANAGER]);
        let ((busy, busy_rx), (other, _other_rx)) = (daemon.browser(), daemon.browser());
        let first = {
            daemon.hub.handle_browser(busy, ASK_TASKS);
            daemon.next_request()
        };
        for _ in 0..5 {
            daemon.hub.handle_browser(busy, ASK_TASKS);
        }
        assert_eq!(daemon.requests_so_far(), 3);
        // Nobody is left to wonder whether an action happened.
        daemon.hub.handle_browser(busy, END_TASK);
        assert_eq!(json_out(&busy_rx)["error"], "Amber is busy right now. Nothing was done.");
        assert_eq!(daemon.requests_so_far(), 0);
        daemon.hub.handle_browser(other, ASK_TASKS);
        assert_eq!(daemon.requests_so_far(), 1, "others aren't held up");
        daemon.list(first, "x");
        json_out(&busy_rx);
        daemon.hub.handle_browser(busy, ASK_TASKS);
        assert_eq!(daemon.requests_so_far(), 1, "an answer makes room");

        // So does time: the daemon leaves out answers when it has too much to do.
        for request in daemon.hub.inner.lock().unwrap().task_requests.values_mut() {
            request.since = Instant::now().checked_sub(TASK_ANSWER_WITHIN).unwrap();
        }
        daemon.hub.handle_browser(busy, ASK_TASKS);
        assert_eq!(daemon.requests_so_far(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_without_a_task_manager_is_not_asked() {
        let daemon = PlayedDaemon::with_features(&["capabilities"]);
        let (browser, rx) = daemon.browser();
        daemon.hub.handle_browser(browser, ASK_TASKS);
        assert_eq!(json_out(&rx), serde_json::json!({ "t": "tasks", "id": 1, "unavailable": true }));
        daemon.hub.handle_browser(browser, END_TASK);
        assert_eq!(json_out(&rx)["error"], "This version of Amber has no task manager yet.");
        assert_eq!(daemon.requests_so_far(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn an_action_is_answered_when_the_daemon_goes_away() {
        let mut daemon = PlayedDaemon::with_features(&[proto::FEATURE_TASK_MANAGER]);
        let (browser, rx) = daemon.browser();
        daemon.hub.handle_browser(browser, END_TASK.replace(r#""name":"a""#, r#""name":"closed""#).as_str());
        assert_eq!(json_out(&rx)["error"], "That pane is closed.");

        daemon.hub.handle_browser(browser, ASK_TASKS);
        daemon.next_request();
        daemon.hub.handle_browser(browser, END_TASK);
        daemon.next_request();
        daemon.out.shutdown().unwrap();
        assert_eq!(json_out(&rx), serde_json::json!({ "t": "upstream", "fresh": false }));
        assert_eq!(
            json_out(&rx),
            serde_json::json!({
                "t": "task-action-done",
                "id": 1,
                "reached": 0,
                "error": "The connection to Amber was lost. Check whether it worked.",
            })
        );
        // Nothing is sent while there is no connection, and that is said.
        daemon.hub.handle_browser(browser, END_TASK);
        assert_eq!(json_out(&rx)["error"], "Amber isn't connected right now. Nothing was done.");
        assert!(daemon.hub.inner.lock().unwrap().task_requests.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn quick_daemon_drops_keep_sessions_and_drop_watch_sessions() {
        // Two links that die immediately are the live watcher-queue eviction.
        // The browser must not see `sessions:[]` or "daemon unreachable" from
        // those drops, the cached list must stay, and the third link must
        // stop sending WatchSessions so the sweep cannot evict it again.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-daemon.sock");
        let listener = transport::bind(&sock).unwrap();
        let hub = Hub::new(sock, dir.path().to_path_buf());
        {
            let hub = Arc::clone(&hub);
            thread::spawn(move || run_daemon_link(hub));
        }

        let conn = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut conn_read, mut daemon_tx) = conn.into_split().unwrap();
        let mut reader = FrameReader::new(&mut conn_read);
        let _ = reader.next();
        let _ = reader.next();
        let _ = reader.next();
        conn_write(
            &mut daemon_tx,
            &Frame::Control(ControlMsg::Sessions {
                sessions: vec![s("amber-1-1-0-a", "shell")],
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.inner.lock().unwrap().sessions.is_empty() {
            assert!(Instant::now() < deadline, "hub never learned the session");
            thread::sleep(Duration::from_millis(10));
        }
        let (_id, rx) = hub.add_client();
        match recv_out(&rx) {
            Out::Text(text) => {
                assert!(text.contains("amber-1-1-0-a"), "{text}");
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["upstreamFresh"], true);
            }
            other => panic!("expected the initial sessions push, got {other:?}"),
        }
        drop(reader);
        daemon_tx.shutdown().unwrap();

        let conn2 = listener.accept().unwrap();
        conn2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut conn2_read, mut conn2_write) = conn2.into_split().unwrap();
        let mut reader2 = FrameReader::new(&mut conn2_read);
        let mut saw_watch = false;
        let mut saw_pressure = false;
        for _ in 0..4 {
            match reader2.next() {
                Frame::Control(ControlMsg::GetCapabilities) => {}
                Frame::Control(ControlMsg::WatchSessions) => saw_watch = true,
                Frame::Control(ControlMsg::WatchMemoryPressure { version: 2 }) => saw_pressure = true,
                Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 }) => {}
                other => panic!("unexpected second-link frame: {other:?}"),
            }
        }
        assert!(saw_watch && saw_pressure, "one quick drop must still watch sessions");
        drop(reader2);
        let Out::Text(lost) = recv_out(&rx) else { panic!("expected stale signal") };
        let status: serde_json::Value = serde_json::from_str(&lost).unwrap();
        assert_eq!(status, serde_json::json!({ "t": "upstream", "fresh": false }));

        // The replacement writer is connected, but hasn't sent a full list.
        let (joining, joining_rx) = hub.add_client();
        let Out::Text(cached) = recv_out(&joining_rx) else { panic!("expected cached sessions") };
        let cached: serde_json::Value = serde_json::from_str(&cached).unwrap();
        assert_eq!(cached["upstreamFresh"], false);
        assert_eq!(cached["sessions"][0]["name"], "amber-1-1-0-a");
        let http: serde_json::Value = serde_json::from_str(&hub.sessions_json()).unwrap();
        assert_eq!(http["upstreamFresh"], false);
        hub.handle_browser(joining, r#"{"t":"kill","name":"amber-1-1-0-a"}"#);
        let Out::Text(rejected) = recv_out(&joining_rx) else { panic!("expected write rejection") };
        assert!(rejected.contains("daemon unreachable"));
        // The list doubles as recovery confirmation after a reported outage.
        // Even unchanged sessions must reach clients on the new connection.
        conn_write(
            &mut conn2_write,
            &Frame::Control(ControlMsg::Sessions {
                sessions: vec![s("amber-1-1-0-a", "shell")],
            }),
        );
        match recv_out(&rx) {
            Out::Text(text) => {
                assert!(text.contains("amber-1-1-0-a"), "{text}");
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["upstreamFresh"], true);
            }
            other => panic!("expected the recovered sessions push, got {other:?}"),
        }
        let Out::Text(fresh) = recv_out(&joining_rx) else { panic!("expected fresh sessions") };
        let fresh: serde_json::Value = serde_json::from_str(&fresh).unwrap();
        assert_eq!(fresh["upstreamFresh"], true);
        let http: serde_json::Value = serde_json::from_str(&hub.sessions_json()).unwrap();
        assert_eq!(http["upstreamFresh"], true);
        conn2_write.shutdown().unwrap();

        let conn3 = listener.accept().unwrap();
        conn3.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
        let (mut conn3_read, _conn3_write) = conn3.into_split().unwrap();
        let frames = read_frames_for(&mut conn3_read, Duration::from_millis(700));
        assert!(
            frames.iter().any(|frame| matches!(
                frame,
                Frame::Control(ControlMsg::WatchMemoryPressure { version: 2 })
            )),
            "third link dropped pressure watch: {frames:?}"
        );
        assert!(frames.contains(&Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 })), "{frames:?}");
        assert!(
            !frames.iter().any(|frame| matches!(frame, Frame::Control(ControlMsg::WatchSessions))),
            "third link still subscribed to session events: {frames:?}"
        );

        let quiet_until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < quiet_until {
            match rx.try_recv() {
                Ok(Out::Text(text)) => {
                    assert!(!text.contains("daemon unreachable"), "{text}");
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["t"] == "sessions" {
                        let count = value["sessions"].as_array().map(|rows| rows.len()).unwrap_or(0);
                        assert!(count > 0, "daemon drop published an empty session list: {text}");
                    }
                }
                Ok(other) => panic!("unexpected frame after daemon drop: {other:?}"),
                Err(std::sync::mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(20)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("browser queue closed"),
            }
        }
        assert_eq!(hub.inner.lock().unwrap().sessions.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn failed_daemon_write_wakes_reader_and_reconnects() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("failed-write-reconnect.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let hub = Hub::new(sock, dir.path().to_path_buf());
        {
            let hub = Arc::clone(&hub);
            thread::spawn(move || run_daemon_link(hub));
        }

        let (mut first, _) = listener.accept().unwrap();
        first
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut decoder = Decoder::new();
        let mut buf = [0_u8; 4096];
        let mut frames = 0;
        while frames < 2 {
            while decoder.next_frame().unwrap().is_some() {
                frames += 1;
            }
            if frames < 2 {
                let read = first.read(&mut buf).unwrap();
                assert_ne!(read, 0, "daemon link closed during initial subscription");
                decoder.feed(&buf[..read]);
            }
        }

        first.shutdown(Shutdown::Read).unwrap();
        {
            let mut inner = hub.inner.lock().unwrap();
            assert!(inner.daemon.is_some());
            Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::WatchSessions));
        }
        // The writer is asynchronous now (W3): the enqueued frame fails
        // on its writer thread, whose callback then drops the daemon
        // handle and shuts the socket down to wake the reader. The
        // contract is unchanged — the handle goes away and the link
        // reconnects — only the timing moved off the caller's lock.
        let deadline = Instant::now() + Duration::from_secs(2);
        while hub.inner.lock().unwrap().daemon.is_some() {
            assert!(
                Instant::now() < deadline,
                "failed upstream writer never dropped the daemon handle"
            );
            thread::sleep(Duration::from_millis(10));
        }

        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match listener.accept() {
                Ok((_second, _)) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon reader stayed blocked after its writer failed"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("second daemon accept failed: {error}"),
            }
        }
    }

    /// W3: a wedged upstream writer (daemon not reading) must not stall
    /// unrelated hub work, overload must invalidate freshness
    /// immediately, and nothing queued behind the stuck frame may ever
    /// be sent after the link is torn down.
    #[test]
    fn backpressured_upstream_never_blocks_hub_and_overload_invalidates() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let (client_id, rx) = hub.add_client();
        let _ = recv_out(&rx);
        let _ = recv_out(&rx);
        hub.on_frame(Frame::Control(ControlMsg::Sessions {
            sessions: vec![s("amber-1-1-0-a", "shell")],
        }));
        let _ = recv_out(&rx);
        {
            let mut inner = hub.inner.lock().unwrap();
            inner
                .clients
                .iter_mut()
                .find(|c| c.id == client_id)
                .unwrap()
                .open = Some("amber-1-1-0-a".into());
        }

        let (sink, control) = upstream::StallSink::new();
        let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook: upstream::FailureHook = {
            let failures = Arc::clone(&failures);
            Arc::new(move || {
                failures.fetch_add(1, Ordering::SeqCst);
            })
        };
        let handle = upstream::Handle::spawn(
            sink,
            77,
            upstream::Limits {
                max_msgs: 2,
                max_bytes: 1 << 20,
                max_age: Duration::from_secs(30),
                write_timeout: Duration::from_millis(200),
            },
            hook,
        );
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.daemon = Some(handle.clone());
            inner.snapshot_received = true;
        }

        hub.input(client_id, vec![b'a'; 8]);
        hub.input(client_id, vec![b'b'; 8]);
        control.wait_entered(1);
        assert_eq!(handle.stats().msgs, 2, "in-flight + queued, both charged");

        // Unrelated hub work completes while the writer is wedged — run
        // it under a timeout so a regression fails instead of hanging.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let hub2 = Arc::clone(&hub);
        thread::spawn(move || {
            let _ = done_tx.send(hub2.sessions_json());
        });
        let body = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hub blocked behind the wedged upstream writer");
        assert!(body.contains("amber-1-1-0-a"), "{body}");
        assert!(body.contains("\"upstreamFresh\":true"), "{body}");

        // The next input overloads the tiny queue: explicit disconnect.
        // Freshness is withdrawn while the writer is still stalled.
        hub.input(client_id, vec![b'c'; 8]);
        {
            let inner = hub.inner.lock().unwrap();
            assert!(inner.daemon.is_none(), "overloaded upstream must leave the hub now");
            assert!(!inner.snapshot_received, "freshness must invalidate promptly");
        }
        let stale: serde_json::Value =
            serde_json::from_str(&hub.sessions_json()).unwrap();
        assert_eq!(stale["upstreamFresh"], false);
        let Out::Text(lost) = recv_out(&rx) else { panic!("expected the lost-upstream signal") };
        let lost: serde_json::Value = serde_json::from_str(&lost).unwrap();
        assert_eq!(lost, serde_json::json!({ "t": "upstream", "fresh": false }));

        // Input on a stale link is gated off entirely, never queued.
        hub.input(client_id, vec![b'd'; 8]);

        control.release();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_done() {
            assert!(Instant::now() < deadline, "writer thread never exited");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            control.written(),
            proto::encode(&Frame::Data {
                session: "amber-1-1-0-a".into(),
                bytes: vec![b'a'; 8]
            }),
            "only the frame already in flight may complete; queued input is discarded, not resent"
        );
        assert_eq!(control.shutdowns(), 1);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert_eq!(
            handle.stats(),
            upstream::Stats { msgs: 0, bytes: 0, oldest_age: None },
            "overload must release every upstream reservation"
        );
    }

    /// W3: disconnecting a link's writer wakes its blocked reader half,
    /// the failure hook invalidates the hub generation, and a
    /// replacement writer serves only new frames — nothing from the dead
    /// link is replayed onto it.
    #[cfg(unix)]
    #[test]
    fn upstream_disconnect_wakes_reader_and_replacement_writer_serves() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(dir.path().join("daemon.sock"), dir.path().to_path_buf());
        let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_for = |generation: u64| -> upstream::FailureHook {
            let weak = Arc::downgrade(&hub);
            let failures = Arc::clone(&failures);
            Arc::new(move || {
                failures.fetch_add(1, Ordering::SeqCst);
                if let Some(hub) = weak.upgrade() {
                    let mut inner = hub.inner.lock().unwrap();
                    Hub::invalidate_upstream_locked(&mut inner, generation);
                }
            })
        };

        let (peer, web_end) = transport::test_pair().unwrap();
        let (mut peer_read, _peer_write) = peer.into_split().unwrap();
        let (web_read, web_write) = web_end.into_split().unwrap();
        let handle1 = upstream::Handle::spawn(
            web_write,
            41,
            upstream::Limits::production(Duration::from_secs(1)),
            hook_for(41),
        );
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.daemon = Some(handle1.clone());
            inner.snapshot_received = true;
        }
        let (reader_done_tx, reader_done_rx) = std::sync::mpsc::channel();
        let reader_hub = Arc::clone(&hub);
        thread::spawn(move || {
            reader_hub.read_loop(web_read);
            let _ = reader_done_tx.send(());
        });
        {
            let mut inner = hub.inner.lock().unwrap();
            Hub::write_daemon(&mut inner, &Frame::Control(ControlMsg::WatchSessions));
        }
        let mut peer_reader = FrameReader::new(&mut peer_read);
        assert_eq!(peer_reader.next(), Frame::Control(ControlMsg::WatchSessions));
        drop(peer_reader);

        handle1.disconnect();
        reader_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader half stayed blocked after upstream disconnect");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle1.is_done() || hub.inner.lock().unwrap().daemon.is_some() {
            assert!(Instant::now() < deadline, "writer/hook teardown never settled");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert!(!hub.inner.lock().unwrap().snapshot_received);

        let (peer2, web_end2) = transport::test_pair().unwrap();
        let (mut peer2_read, _peer2_write) = peer2.into_split().unwrap();
        let (_web_read2, web_write2) = web_end2.into_split().unwrap();
        let handle2 = upstream::Handle::spawn(
            web_write2,
            42,
            upstream::Limits::production(Duration::from_secs(1)),
            hook_for(42),
        );
        {
            let mut inner = hub.inner.lock().unwrap();
            inner.daemon = Some(handle2.clone());
        }
        {
            let mut inner = hub.inner.lock().unwrap();
            Hub::write_daemon(
                &mut inner,
                &Frame::Control(ControlMsg::WatchMemoryPressure { version: 2 }),
            );
        }
        let mut peer2_reader = FrameReader::new(&mut peer2_read);
        assert_eq!(
            peer2_reader.next(),
            Frame::Control(ControlMsg::WatchMemoryPressure { version: 2 })
        );
        drop(peer2_reader);
        let extra = read_frames_for(&mut peer2_read, Duration::from_millis(300));
        assert!(extra.is_empty(), "dead link's frames must not replay: {extra:?}");

        handle2.disconnect();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle2.is_done() {
            assert!(Instant::now() < deadline, "replacement writer never exited");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_link_skips_unknown_control_and_keeps_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Arc::new(Hub::new(
            dir.path().join("daemon.sock"),
            dir.path().to_path_buf(),
        ));
        let (peer, web_end) = transport::test_pair().unwrap();
        let (_peer_read, mut peer_write) = peer.into_split().unwrap();
        let (web_read, _web_write) = web_end.into_split().unwrap();
        let reader_hub = Arc::clone(&hub);
        let reader = std::thread::spawn(move || reader_hub.read_loop(web_read));

        let json = br#"{"FutureDaemonEvent":{"version":2}}"#;
        let mut unknown_body = vec![0u8];
        unknown_body.extend_from_slice(json);
        let mut unknown = (unknown_body.len() as u32).to_be_bytes().to_vec();
        unknown.extend_from_slice(&unknown_body);
        peer_write.write_all(&unknown).unwrap();
        peer_write.write_all(&proto::encode(&Frame::Control(ControlMsg::Sessions {
            sessions: vec![s("still-connected", "shell")],
        })))
        .unwrap();
        peer_write.shutdown().unwrap();
        reader.join().unwrap();

        assert_eq!(hub.inner.lock().unwrap().sessions[0].name, "still-connected");
    }

    /// Reads whole `Frame`s off a raw fake-daemon connection, keeping the
    /// `Decoder`'s state across calls (two frames can arrive in one `read()`).
    #[cfg(unix)]
    struct FrameReader<'a> {
        stream: &'a mut LocalReader,
        dec: Decoder,
    }
    #[cfg(unix)]
    impl<'a> FrameReader<'a> {
        fn new(stream: &'a mut LocalReader) -> Self {
            Self { stream, dec: Decoder::new() }
        }
        fn next(&mut self) -> Frame {
            let mut buf = [0u8; 4096];
            // Accepted sockets carry a 5 s read timeout, so a single
            // `read` expiry surfaces as WouldBlock — under heavy parallel
            // test load the hub/viewer threads may legitimately need
            // longer than that to produce the next frame. Retry those
            // expiries until a generous deadline instead of panicking on
            // the timeout itself; EOF and real errors still fail at once,
            // and a frame that genuinely never arrives still asserts.
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(f) = self.dec.next_frame().unwrap() {
                    return f;
                }
                match self.stream.read(&mut buf) {
                    Ok(0) => panic!("fake daemon connection closed unexpectedly"),
                    Ok(n) => self.dec.feed(&buf[..n]),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        assert!(
                            Instant::now() < deadline,
                            "fake daemon frame never arrived within 30s"
                        );
                    }
                    Err(error) => panic!("reading fake daemon frame failed: {error}"),
                }
            }
        }
    }

    /// Read frames until `bound` elapses. A quiet socket times out; EOF ends
    /// the read. Used where the next frame is not guaranteed.
    #[cfg(unix)]
    fn read_frames_for(stream: &mut LocalReader, bound: Duration) -> Vec<Frame> {
        let mut dec = Decoder::new();
        let mut buf = [0u8; 4096];
        let mut frames = Vec::new();
        let deadline = Instant::now() + bound;
        while Instant::now() < deadline {
            while let Some(frame) = dec.next_frame().unwrap() {
                frames.push(frame);
            }
            let slice = bound.min(Duration::from_millis(200));
            match stream.read_with_timeout(&mut buf, slice) {
                Ok(0) => break,
                Ok(n) => dec.feed(&buf[..n]),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => panic!("reading daemon frames failed: {error}"),
            }
        }
        while let Some(frame) = dec.next_frame().unwrap() {
            frames.push(frame);
        }
        frames
    }

    fn recv_out(rx: &Receiver<Out>) -> Out {
        rx.recv_timeout(Duration::from_secs(5)).expect("browser client queue starved")
    }

    /// `serde_json::json!` does not guarantee key order, so assert on parsed
    /// structure rather than the literal string.
    #[cfg(unix)]
    fn is_backlog_marker(text: &str, name: &str) -> bool {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return false };
        v["t"] == "backlog" && v["name"] == name
    }

    /// Drain `rx` up to the `backlog` marker for `name`, tolerating whatever
    /// else the hub also broadcasts in between (e.g. the `sessions`/`error`
    /// pair a daemon disconnect fires) — this test cares only that the marker
    /// itself is present and correctly paired with the payload that follows.
    #[cfg(unix)]
    fn expect_backlog(rx: &Receiver<Out>, name: &str) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "backlog marker for {name} never arrived");
            if let Out::Text(t) = recv_out(rx) {
                if is_backlog_marker(&t, name) {
                    break;
                }
            }
        }
        match recv_out(rx) {
            Out::Binary(b) => b.as_ref().clone(),
            other => panic!("expected the backlog payload right after its marker, got {other:?}"),
        }
    }

    /// 2026-08-01 webapp-pivot §4.1 regression, W1 form: when the DAEMON
    /// restarts (every connection dies) with no browser-side event, the
    /// viewer's private attachment reconnects by itself and its replay
    /// arrives tagged exactly like the browser-initiated one — the browser
    /// must never see an untagged history dump. The control link's own
    /// reconnect deliberately does NOT re-attach anything. Drives a fake
    /// daemon by hand (a raw listener, not the real `Daemon`) so the
    /// disconnect/reconnect is deterministic rather than racing a real
    /// child process. Remove the viewer's reconnect loop in `viewer::run`
    /// and this test fails on the second `backlog` assertion.
    #[cfg(unix)]
    #[test]
    fn daemon_reconnect_reattach_tags_its_backlog_reply() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-daemon.sock");
        let listener = transport::bind(&sock).unwrap();

        let hub = Hub::new(sock, dir.path().to_path_buf());
        {
            let hub = Arc::clone(&hub);
            thread::spawn(move || run_daemon_link(hub));
        }

        // --- First "daemon" connection ---------------------------------
        let conn = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut conn_read, mut conn_write_half) = conn.into_split().unwrap();
        let r1 = FrameReader::new(&mut conn_read);

        conn_write(&mut conn_write_half, &Frame::Control(ControlMsg::Sessions { sessions: vec![s("s1", "shell")] }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hub.inner.lock().unwrap().sessions.iter().any(|x| x.name == "s1") {
            assert!(Instant::now() < deadline, "hub never learned about s1");
            thread::sleep(Duration::from_millis(10));
        }

        let (id, rx) = hub.add_client();
        // The initial push `add_client` queues before any Attach happens.
        match recv_out(&rx) {
            Out::Text(t) => assert!(t.contains("\"t\":\"sessions\""), "{t}"),
            other => panic!("expected the initial sessions push, got {other:?}"),
        }

        hub.handle_browser(id, r#"{"t":"open","name":"s1"}"#);
        // W1: the Open produced a PRIVATE viewer connection, not an Attach
        // on the control connection above (`r1` must stay silent now).
        // The viewer opts in daemon-side with `resume`, so answer like the
        // real daemon does: announcement first, then the one replay frame.
        let viewer_conn = listener.accept().unwrap();
        viewer_conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut viewer_read, mut viewer_write) = viewer_conn.into_split().unwrap();
        let mut vr1 = FrameReader::new(&mut viewer_read);
        loop {
            if matches!(vr1.next(), Frame::Control(ControlMsg::Attach { name, resume: Some(_), .. }) if name == "s1") {
                break;
            }
        }
        conn_write(&mut viewer_write, &Frame::Control(ControlMsg::AttachBacklog {
            name: "s1".into(), epoch: 1, end_offset: 13, full: true,
        }));
        conn_write(&mut viewer_write, &Frame::Data { session: "s1".into(), bytes: b"first-backlog".to_vec() });
        assert_eq!(expect_backlog(&rx, "s1"), b"first-backlog");

        // --- The daemon dies wholesale and both links reconnect on their
        // own, with NO browser-side event at all: this is the bug's exact
        // trigger. Control reconnects send no Attach; the VIEWER reconnect
        // re-attaches privately. The two reconnects race, so accept both
        // connections and classify each by its first frame. -------------
        drop(r1);
        drop(vr1);
        conn_write_half.shutdown().unwrap();
        viewer_write.shutdown().unwrap();
        let mut reconnected_viewer: Option<LocalWriter> = None;
        for _ in 0..2 {
            let conn = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (mut read_half, write_half) = conn.into_split().unwrap();
            let first = FrameReader::new(&mut read_half).next();
            if matches!(first, Frame::Control(ControlMsg::Attach { name, .. }) if name == "s1") {
                reconnected_viewer = Some(write_half);
            }
        }
        let mut viewer_write = reconnected_viewer.expect("viewer never reconnected on its own");
        conn_write(&mut viewer_write, &Frame::Control(ControlMsg::AttachBacklog {
            name: "s1".into(), epoch: 1, end_offset: 23, full: true,
        }));
        conn_write(&mut viewer_write, &Frame::Data { session: "s1".into(), bytes: b"replayed-after-restart".to_vec() });

        // The fix: the browser gets the SAME tagged marker for this
        // reconnect-driven replay as it did for the browser-initiated one
        // (tolerating the upstream-fresh/daemon-unreachable texts the
        // disconnect itself broadcasts first).
        assert_eq!(expect_backlog(&rx, "s1"), b"replayed-after-restart");
    }

    /// Regression (same-connection reconnect): a cursor-negotiated viewer
    /// whose PRIVATE daemon link drops must not re-present its initial
    /// cursor on the reconnect attach. The first attach already forwarded
    /// the delta + live tail, but the server never learned the browser's
    /// parsed offset — re-sending epoch 9/offset 5 would make the daemon
    /// replay that delta a second time into an appending terminal. The
    /// reconnect therefore attaches at epoch 0, and the marker it earns
    /// announces `full: true` so the browser resets instead of appending.
    /// Deterministic fake-daemon twin of
    /// `daemon_reconnect_reattach_tags_its_backlog_reply` above; remove
    /// the `attach_sent` gate in `viewer::run` and the epoch-0 assertion
    /// below fails with the stale cursor.
    #[cfg(unix)]
    #[test]
    fn viewer_reconnect_after_negotiated_attach_forces_full_replay() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-daemon.sock");
        let listener = transport::bind(&sock).unwrap();

        let hub = Hub::new(sock, dir.path().to_path_buf());
        {
            let hub = Arc::clone(&hub);
            thread::spawn(move || run_daemon_link(hub));
        }

        let conn = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut conn_read, mut conn_write_half) = conn.into_split().unwrap();
        let r1 = FrameReader::new(&mut conn_read);

        conn_write(&mut conn_write_half, &Frame::Control(ControlMsg::Sessions { sessions: vec![s("s1", "shell")] }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hub.inner.lock().unwrap().sessions.iter().any(|x| x.name == "s1") {
            assert!(Instant::now() < deadline, "hub never learned about s1");
            thread::sleep(Duration::from_millis(10));
        }

        let (id, rx) = hub.add_client();
        match recv_out(&rx) {
            Out::Text(t) => assert!(t.contains("\"t\":\"sessions\""), "{t}"),
            other => panic!("expected the initial sessions push, got {other:?}"),
        }

        // Browser opens WITH a negotiated cursor at epoch 9 / offset 5.
        hub.handle_browser(
            id,
            r#"{"t":"open","name":"s1","cursor":{"epoch":"9","offset":5}}"#,
        );
        let viewer_conn = listener.accept().unwrap();
        viewer_conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut viewer_read, mut viewer_write) = viewer_conn.into_split().unwrap();
        let mut vr1 = FrameReader::new(&mut viewer_read);
        // First attach: the negotiated cursor rides along verbatim.
        let first_resume = match vr1.next() {
            Frame::Control(ControlMsg::Attach { resume, .. }) => resume,
            other => panic!("expected the viewer Attach, got {other:?}"),
        };
        assert_eq!(
            first_resume.map(|r| (r.epoch, r.offset)),
            Some((9, 5)),
            "first attach must present the browser's cursor"
        );
        conn_write(&mut viewer_write, &Frame::Control(ControlMsg::AttachBacklog {
            name: "s1".into(), epoch: 9, end_offset: 13, full: false,
        }));
        conn_write(&mut viewer_write, &Frame::Data { session: "s1".into(), bytes: b"delta-tail".to_vec() });

        // Drain to the backlog marker, capturing it whole this time.
        let next_backlog = |rx: &Receiver<Out>| -> (serde_json::Value, Vec<u8>) {
            let marker = loop {
                if let Out::Text(t) = recv_out(rx) {
                    if is_backlog_marker(&t, "s1") {
                        break serde_json::from_str(&t).unwrap();
                    }
                }
            };
            match recv_out(rx) {
                Out::Binary(b) => (marker, b.as_ref().clone()),
                other => panic!("expected the backlog payload right after its marker, got {other:?}"),
            }
        };
        let (marker, payload) = next_backlog(&rx);
        assert_eq!(marker["full"], false, "first reply is the negotiated delta: {marker}");
        assert_eq!(marker["epoch"], "9", "{marker}");
        assert_eq!(marker["endOffset"], 13, "{marker}");
        assert_eq!(payload, b"delta-tail");

        // The daemon dies wholesale; both links reconnect on their own
        // with no browser-side event. Classify the two reconnects by
        // their first frames, exactly like the legacy test above.
        drop(r1);
        drop(vr1);
        conn_write_half.shutdown().unwrap();
        viewer_write.shutdown().unwrap();
        let mut reconnected_viewer: Option<LocalWriter> = None;
        let mut reconnect_resume = None;
        for _ in 0..2 {
            let conn = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (mut read_half, write_half) = conn.into_split().unwrap();
            if let Frame::Control(ControlMsg::Attach { name, resume, .. }) =
                FrameReader::new(&mut read_half).next()
            {
                if name == "s1" {
                    reconnected_viewer = Some(write_half);
                    reconnect_resume = resume;
                }
            }
        }
        let mut viewer_write = reconnected_viewer.expect("viewer never reconnected on its own");
        // THE regression assertion: the reconnect attach must NOT resend
        // the initial epoch-9/offset-5 cursor.
        assert_eq!(
            reconnect_resume.map(|r| (r.epoch, r.offset)),
            Some((0, 0)),
            "reconnect resent the stale initial cursor instead of forcing a full replay"
        );
        conn_write(&mut viewer_write, &Frame::Control(ControlMsg::AttachBacklog {
            name: "s1".into(), epoch: 9, end_offset: 29, full: true,
        }));
        conn_write(&mut viewer_write, &Frame::Data { session: "s1".into(), bytes: b"full-history-again".to_vec() });

        let (marker, payload) = next_backlog(&rx);
        assert_eq!(marker["full"], true, "reconnect replay must announce a full reset: {marker}");
        assert_eq!(marker["epoch"], "9", "{marker}");
        assert_eq!(marker["endOffset"], 29, "{marker}");
        assert_eq!(payload, b"full-history-again");
    }

    #[cfg(unix)]
    fn conn_write(stream: &mut LocalWriter, frame: &Frame) {
        stream.write_all(&proto::encode(frame)).unwrap();
    }

    #[test]
    fn websocket_accept_key_matches_rfc6455() {
        // RFC 6455 §1.3 worked example. Locking it here proves the upgrade
        // handshake this server writes is the one browsers expect.
        let accept = tungstenite::handshake::derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    // ---- agent plan quota (design 2026-09-01 §3) ----------------------

    #[test]
    fn usage_json_is_an_empty_list_before_the_first_reply() {
        let hub = borrow_hub(vec![]);
        assert_eq!(hub.usage_json(), r#"{"providers":[]}"#);
    }

    #[test]
    fn a_usage_frame_is_cached_for_the_route() {
        let hub = borrow_hub(vec![]);
        hub.on_frame(Frame::Control(ControlMsg::Usage {
            providers: vec![amber_core::proto::ProviderUsage {
                provider: "codex".into(),
                plan: Some("pro".into()),
                gauges: vec![amber_core::proto::Gauge {
                    kind: "session".into(),
                    label: "5h window".into(),
                    percent: 12.0,
                    resets_at: Some(1_788_328_800),
                    stale: false,
                }],
                updated: 5,
                state: "ok".into(),
                detail: None,
            }],
        }));
        let body = hub.usage_json();
        assert!(body.contains("\"codex\""), "{body}");
        assert!(body.contains("\"pro\""), "{body}");
        assert!(body.contains("\"percent\":12.0"), "{body}");
    }

    #[test]
    fn a_usage_frame_pushes_nothing_at_browsers() {
        // Quota rides an authenticated HTTP route the SERVER polls; pushing it
        // would put a once-a-minute payload on the session-truth path.
        let hub = borrow_hub(vec![s("a", "shell")]);
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let mut client = Client::new(1, tx);
        client.open = Some("a".into());
        hub.inner.lock().unwrap().clients.push(client);
        hub.on_frame(Frame::Control(ControlMsg::Usage { providers: vec![] }));
        // Nothing was queued at the client, and the cache took the value.
        assert!(rx.try_recv().is_err(), "a Usage frame must not reach a browser");
        assert_eq!(hub.inner.lock().unwrap().usage, r#"{"providers":[]}"#);
    }

    #[test]
    fn closed_history_reopen_requires_a_new_pane_name_and_a_32_hex_id() {
        let id = "ab".repeat(16);
        let live = [s("amber-1-1-0-a", "shell")];
        assert_eq!(
            map_browser_msg(&BrowserMsg::ListClosed, None, &[]),
            vec![ControlMsg::ListClosed]
        );
        assert_eq!(
            map_browser_msg(
                &BrowserMsg::ReopenClosed { id: id.clone(), name: "amber-1-1-1-b".into() },
                None,
                &live,
            ),
            vec![ControlMsg::ReopenClosed { id: id.clone(), name: "amber-1-1-1-b".into() }]
        );
        assert!(
            map_browser_msg(
                &BrowserMsg::ReopenClosed { id: id.clone(), name: "amber-1-1-0-a".into() },
                None,
                &live,
            )
            .is_empty(),
            "a live name must not be reopened over"
        );
        assert!(map_browser_msg(
            &BrowserMsg::ReopenClosed { id: "not-an-id".into(), name: "amber-1-1-1-b".into() },
            None,
            &[],
        )
        .is_empty());
        assert!(map_browser_msg(
            &BrowserMsg::ReopenClosed { id: id.clone(), name: "amber-+1-1-0-b".into() },
            None,
            &[],
        )
        .is_empty());
        assert_eq!(
            map_browser_msg(&BrowserMsg::ForgetClosed { id: id.clone() }, None, &[]),
            vec![ControlMsg::ForgetClosed { id: id.clone() }]
        );
        assert!(map_browser_msg(&BrowserMsg::ForgetClosed { id: "../closed".into() }, None, &[]).is_empty());
        for msg in [
            BrowserMsg::ListClosed,
            BrowserMsg::ReopenClosed { id, name: "amber-1-1-1-b".into() },
            BrowserMsg::ForgetClosed { id: "cd".repeat(16) },
        ] {
            for control in map_browser_msg(&msg, None, &live) {
                assert!(
                    !matches!(
                        control,
                        ControlMsg::GetUsage | ControlMsg::Snapshot | ControlMsg::ReportRunState { .. }
                    ),
                    "closed history reached a forbidden control: {control:?}"
                );
            }
        }
    }

    #[test]
    fn no_browser_message_can_reach_get_usage() {
        // Usage stays on the HTTP route. Closed-history messages are on the
        // whitelist and still cannot reach these controls.
        let live = [s("a", "shell"), s("b", "claude")];
        let msgs = [
            BrowserMsg::Open { name: "a".into(), cursor: None },
            BrowserMsg::Close { name: "a".into() },
            BrowserMsg::Focus { name: "a".into() },
            BrowserMsg::Resize { name: "a".into(), cols: 80, rows: 24 },
            BrowserMsg::ListClosed,
            BrowserMsg::ForgetClosed { id: "ab".repeat(16) },
        ];
        for msg in msgs {
            for control in map_browser_msg(&msg, None, &live) {
                assert!(
                    !matches!(
                        control,
                        ControlMsg::GetUsage | ControlMsg::Snapshot | ControlMsg::ReportRunState { .. }
                    ),
                    "browser reached a forbidden control: {control:?}"
                );
            }
        }
    }
}
