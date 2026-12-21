//! Per-viewer daemon data attachments (W1).
//!
//! The shared hub connection in [`super`] is CONTROL only now: session
//! lists, lifecycle gestures, input, telemetry and polls. Terminal BYTES
//! ride one private daemon connection per active (browser client, session)
//! pair, created here. That is the whole isolation property: viewer B's
//! `Attach` can no longer replay into viewer A's socket, because A's bytes
//! arrive on A's own connection and B's backlog marker is only ever queued
//! to B. The previous design keyed `pending_backlog` by session NAME on the
//! shared connection, so B joining re-tagged and re-sent the replay to A.
//!
//! # Browser protocol (unchanged for legacy clients, opt-in cursor added)
//!
//! - Legacy `{"t":"open","name":".."}`: the server attaches privately with
//!   an internal epoch-0 resume (so the daemon always answers, even for an
//!   empty history) and forwards the announcement as the historical bare
//!   marker `{"t":"backlog","name":".."}` followed by exactly one binary
//!   frame. Empty history therefore arrives as marker + zero-length binary,
//!   which both shipped clients already consume correctly (it disarms
//!   their "next frame is the replay" state instead of tagging the next
//!   LIVE frame).
//! - Cursor-negotiated `{"t":"open","name":"..","cursor":{"epoch":"<decimal
//!   string>","offset":<u64>}}`: the cursor is passed through to the
//!   daemon's `Attach.resume` on the FIRST attach only — a private-link
//!   reconnect never re-presents it (see [`resume_for_attempt`]). The
//!   marker gains additive fields
//!   `"epoch":"<string>"`, `"endOffset":<u64>`, `"full":<bool>` describing
//!   the one binary frame that follows (still emitted when empty). A
//!   malformed cursor falls back to a legacy full replay — `open` never
//!   fails because of it. The TS counterpart (`app/src/web/amber.ts` +
//!   `Pane.tsx`, W2) should commit its per-pane cursor from these fields
//!   ONLY after xterm has parsed that frame; until it opts in, every
//!   reconnect is a full replay exactly as before. Marker fields are
//!   additive JSON: current parsers read only `t`/`name` and ignore them.
//!
//! # Lifecycle
//!
//! One thread per viewer owns its daemon connection and reconnects it with
//! backoff after a drop (replay re-announced privately, so a legacy client
//! resets once and a cursor client forces a full reset — the server never
//! learns what the browser actually parsed, so re-sending the initial
//! cursor would duplicate the delta it already forwarded; see
//! [`resume_for_attempt`]). Teardown sets
//! the cancel flag, shuts the socket down to wake the reader, and removes
//! the registry entry under the hub lock; forwarded frames re-check the
//! generation under that lock, so late bytes for a replaced viewer are
//! refused. Concurrent initializations and total viewers are bounded in
//! [`can_start`]; excess opens get a visible error and never evict another
//! viewer's attachment. That replay slot is also bounded by AGE
//! ([`REPLAY_INIT_TIMEOUT`]): a legacy daemon sends neither an
//! announcement nor a frame for an idle empty pane, so waiting for its
//! first `Data` would hold the slot forever. Expiry frees only the launch
//! accounting — it fabricates no marker or empty frame, so no cursor can
//! commit from it; the gate still waits for the first real `Data` (the
//! explicit empty replay of a capable daemon, or the bare legacy fallback
//! on a frame that actually arrives).

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use amber_core::proto::{AttachResume, ControlMsg, Decoded, Decoder, Frame};

use crate::transport::{self, LocalWriter};

use super::{Hub, HubInner, Out};

/// Hard cap on simultaneous per-viewer daemon attachments. A browser tab
/// opens one WebSocket per visible pane, so this must comfortably cover a
/// 100-pane workspace without letting a reconnect storm mint sockets
/// without bound.
pub(crate) const MAX_ACTIVE_VIEWERS: usize = 128;
/// Cap on viewers still waiting for their first replay frame. A new viewer
/// reserves up to a full ring against the global queue budget while it
/// initializes; bounding the concurrent count keeps one join burst from
/// exhausting it. Slots free as soon as the replay lands — or when the
/// wait exceeds [`REPLAY_INIT_TIMEOUT`] (see there).
pub(crate) const MAX_CONCURRENT_REPLAYS: usize = 16;
/// Maximum age of a viewer still counted as awaiting its first replay
/// frame. A capable daemon answers an attach with its announcement and
/// the one replay `Data` frame (possibly empty) promptly on a local
/// socket, so a genuine pending wait lands far inside this bound. A
/// legacy daemon on an idle empty pane never sends either frame, and
/// without an age bound its viewer would hold one of the
/// [`MAX_CONCURRENT_REPLAYS`] slots forever. Expiry is accounting only:
/// [`can_start`] stops counting the viewer, but nothing is queued to the
/// browser, the [`ReplayGate`] still awaits the first real `Data`, and
/// the viewer's bytes stay charged against the queue budgets frame by
/// frame when they do arrive. The total-viewer cap still bounds how
/// many such attachments can exist at once.
pub(crate) const REPLAY_INIT_TIMEOUT: Duration = Duration::from_secs(10);

const VIEWER_RECONNECT_MIN: Duration = Duration::from_millis(250);
const VIEWER_RECONNECT_MAX: Duration = Duration::from_secs(5);

/// A browser-negotiated resume watermark (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub epoch: u64,
    pub offset: u64,
}

/// What the daemon announced for one attach: the ring identity and the
/// watermark the NEXT attach should present once the replay frame (and all
/// live output after it) has been consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Announce {
    pub epoch: u64,
    pub end_offset: u64,
    pub full: bool,
}

/// The daemon `Attach.resume` for one connection attempt of a viewer.
///
/// Only the FIRST attach a viewer actually sends may present the cursor
/// the browser negotiated on its `open`. Every later attempt forces a
/// full replay (`epoch: 0`): the bytes of that first attach — replay and
/// live tail alike — were already forwarded to the browser, but the
/// server never learns how much of them its parser committed, so
/// re-presenting the initial cursor would make the daemon resend the
/// delta (duplicate history in an appending terminal) and any
/// server-invented advance would risk a gap. A full replay is the only
/// resume this side can offer safely without a browser acknowledgement,
/// and its marker announces `full: true`, so the browser resets once
/// instead of appending. Legacy viewers (`None`) always get epoch 0.
pub(crate) fn resume_for_attempt(negotiated: Option<Cursor>, attach_sent: bool) -> AttachResume {
    if attach_sent {
        AttachResume { epoch: 0, offset: 0 }
    } else if let Some(cursor) = negotiated {
        AttachResume { epoch: cursor.epoch, offset: cursor.offset }
    } else {
        AttachResume { epoch: 0, offset: 0 }
    }
}

/// Build the browser-facing backlog marker for one viewer. Legacy viewers
/// (`negotiated == false`, or an announcement-less legacy daemon) get the
/// historical bare shape; negotiated viewers additionally get the cursor
/// fields documented at the module top.
pub(crate) fn backlog_marker(name: &str, announce: Option<&Announce>, negotiated: bool) -> Out {
    let mut value = serde_json::json!({ "t": "backlog", "name": name });
    if negotiated {
        if let Some(a) = announce {
            value["epoch"] = serde_json::json!(a.epoch.to_string());
            value["endOffset"] = serde_json::json!(a.end_offset);
            value["full"] = serde_json::json!(a.full);
        }
    }
    Out::Text(Arc::new(value.to_string()))
}

/// The replay state machine for one viewer connection attempt. The daemon
/// contract is: an `AttachBacklog` announcement (only when we opt in with
/// `resume`, which we always do server-side) strictly precedes exactly ONE
/// `Data` frame — the replay, possibly empty — after which every `Data`
/// frame is live. A legacy daemon that never learned `resume` sends no
/// announcement and no empty frame; the first `Data` then falls back to
/// the bare marker so the client still resets exactly once. The bounded
/// replay age ([`REPLAY_INIT_TIMEOUT`]) never advances this gate: it is
/// launch accounting in [`can_start`] only, so the first real `Data` —
/// whenever it arrives — still resolves the gate exactly as here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayGate {
    AwaitingAnnounce,
    AwaitingData(Announce),
    Live,
}

impl ReplayGate {
    pub(crate) fn new() -> Self {
        ReplayGate::AwaitingAnnounce
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self, ReplayGate::Live)
    }

    /// Feed an `AttachBacklog` announcement. Returns the marker to queue,
    /// or `None` when this attempt is already past the announcement point
    /// (a duplicate announcement adds nothing — the replay frame it
    /// describes is already accounted for).
    pub(crate) fn on_announce(
        &mut self,
        name: &str,
        announce: Announce,
        negotiated: bool,
    ) -> Option<Out> {
        if *self != ReplayGate::AwaitingAnnounce {
            return None;
        }
        *self = ReplayGate::AwaitingData(announce);
        Some(backlog_marker(name, Some(&announce), negotiated))
    }

    /// Feed one `Data` frame. Returns a marker only for the legacy-daemon
    /// fallback (data with no preceding announcement): the frame is taken
    /// as the replay and the gate goes live.
    pub(crate) fn on_data(&mut self, name: &str) -> Option<Out> {
        match self {
            ReplayGate::AwaitingAnnounce => {
                *self = ReplayGate::Live;
                Some(backlog_marker(name, None, false))
            }
            ReplayGate::AwaitingData(_) | ReplayGate::Live => {
                *self = ReplayGate::Live;
                None
            }
        }
    }
}

/// Registry handle for one active viewer, stored in the hub under the
/// client id (a browser WebSocket opens at most one session at a time).
pub(crate) struct Handle {
    pub name: String,
    pub generation: u64,
    cancel: Arc<AtomicBool>,
    link: Arc<Mutex<Option<LocalWriter>>>,
    /// True until this viewer's first replay frame has been forwarded.
    /// An expired-but-still-initializing viewer keeps this set (nothing
    /// was delivered); only its slot accounting stops, via
    /// [`Handle::pending_replay`].
    pub initializing: bool,
    /// When this viewer started waiting for its first replay frame.
    init_started_at: Instant,
}

impl Handle {
    /// Refuse further forwarding and wake the reader thread. Idempotent:
    /// whichever path (close, switch, eviction, disconnect) takes the
    /// handle out of the registry calls this exactly once.
    pub(crate) fn cancel_and_shutdown(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.link.lock() {
            if let Some(mut writer) = slot.take() {
                let _ = writer.shutdown();
            }
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Whether this viewer still counts against
    /// [`MAX_CONCURRENT_REPLAYS`] at `now`: genuinely awaiting its first
    /// replay frame and younger than [`REPLAY_INIT_TIMEOUT`]. Pure
    /// accounting — it never mutates the handle, queues anything, or
    /// advances a gate, so expiry cannot fake a delivery or let a
    /// cursor commit early. The check is strict: at exactly the timeout
    /// the slot has expired.
    pub(crate) fn pending_replay(&self, now: Instant) -> bool {
        self.initializing && now.duration_since(self.init_started_at) < REPLAY_INIT_TIMEOUT
    }
}

/// The thread's half of a viewer registration: the same cancel flag and
/// link slot the registry [`Handle`] holds, plus the attach parameters.
pub(crate) struct Spec {
    client: u64,
    name: String,
    generation: u64,
    negotiated: Option<Cursor>,
    cancel: Arc<AtomicBool>,
    link: Arc<Mutex<Option<LocalWriter>>>,
}

/// Create the registry handle + thread spec pair for one viewer. The
/// caller inserts the handle under the hub lock, then spawns [`run`].
pub(crate) fn new_viewer(
    client: u64,
    name: &str,
    generation: u64,
    negotiated: Option<Cursor>,
) -> (Handle, Spec) {
    let cancel = Arc::new(AtomicBool::new(false));
    let link = Arc::new(Mutex::new(None));
    (
        Handle {
            name: name.to_string(),
            generation,
            cancel: Arc::clone(&cancel),
            link: Arc::clone(&link),
            initializing: true,
            init_started_at: Instant::now(),
        },
        Spec {
            client,
            name: name.to_string(),
            generation,
            negotiated,
            cancel,
            link,
        },
    )
}

/// Whether one more viewer may start for `client` right now, counting the
/// client's own existing viewer (about to be replaced) as free. Pure
/// arithmetic over the registry so the boundary is testable without
/// sockets; excess opens are refused visibly by the caller. Pending
/// replays are counted by age ([`Handle::pending_replay`]): a viewer
/// whose first frame never arrives — a legacy daemon before an idle
/// empty pane — stops holding a replay slot once it passes
/// [`REPLAY_INIT_TIMEOUT`], while fresh genuine pendings keep counting
/// and the replay cap keeps bounding a join burst. The total-viewer cap
/// is unaffected by age.
pub(crate) fn can_start(inner: &HubInner, client: u64) -> bool {
    let now = Instant::now();
    let own = inner.viewers.get(&client);
    let active_excluding_own = inner.viewers.len() - usize::from(own.is_some());
    let pending_excluding_own = inner
        .viewers
        .values()
        .filter(|h| h.pending_replay(now))
        .count()
        - usize::from(own.is_some_and(|h| h.pending_replay(now)));
    active_excluding_own < MAX_ACTIVE_VIEWERS && pending_excluding_own < MAX_CONCURRENT_REPLAYS
}

fn sleep_unless_cancelled(cancel: &AtomicBool, dur: Duration) {
    let step = Duration::from_millis(25);
    let mut left = dur;
    while left > Duration::ZERO && !cancel.load(Ordering::SeqCst) {
        let nap = left.min(step);
        thread::sleep(nap);
        left -= nap;
    }
}

enum AttemptEnd {
    Cancelled,
    Ended,
}

/// Run one viewer's daemon attachment loop until cancelled. Reconnects
/// after drops with capped backoff; each successful reconnect re-announces
/// privately as a FULL replay (see [`resume_for_attempt`]: the initial
/// browser cursor is presented only by the first attach actually sent).
pub(crate) fn run(hub: Arc<Hub>, spec: Spec) {
    let mut backoff = VIEWER_RECONNECT_MIN;
    let mut outage_notified = false;
    let mut attach_sent = false;
    'attempts: while !spec.cancel.load(Ordering::SeqCst) {
        let stream = match transport::connect(&hub.socket) {
            Ok(stream) => {
                outage_notified = false;
                stream
            }
            Err(_) => {
                if !outage_notified {
                    // Visible once per outage: the browser keeps its pane
                    // mounted and this explains the stall; retries stay
                    // silent so a long daemon outage cannot flood (and
                    // evict) the client's bounded queue.
                    outage_notified = true;
                    let _ = hub.queue_viewer_out(
                        spec.client,
                        spec.generation,
                        &spec.name,
                        Hub::error_msg("daemon unreachable"),
                    );
                }
                sleep_unless_cancelled(&spec.cancel, backoff);
                backoff = (backoff * 2).min(VIEWER_RECONNECT_MAX);
                continue 'attempts;
            }
        };
        let Ok((mut reader, writer)) = stream.into_split() else {
            sleep_unless_cancelled(&spec.cancel, backoff);
            continue 'attempts;
        };
        {
            let mut slot = spec.link.lock().unwrap();
            *slot = Some(writer);
        }
        // Always opt in daemon-side (`resume` present): the announcement
        // plus guaranteed-one-Data-frame contract is what makes an empty
        // history unambiguous. Legacy browsers never see the daemon-only
        // `AttachBacklog` variant — it is translated to their bare marker.
        let resume = resume_for_attempt(spec.negotiated, attach_sent);
        let attach = Frame::Control(ControlMsg::Attach {
            name: spec.name.clone(),
            raw_client: false,
            preview: false,
            resume: Some(resume),
        });
        let wrote = {
            let mut slot = spec.link.lock().unwrap();
            match slot.as_mut() {
                Some(writer) => crate::daemon::write_bounded(
                    writer,
                    &amber_core::proto::encode(&attach),
                    Duration::from_secs(1),
                )
                .and_then(|()| writer.flush()),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "viewer link shut down before attach",
                )),
            }
        };
        if wrote.is_err() {
            shutdown_link(&spec.link);
            if spec.cancel.load(Ordering::SeqCst) {
                break 'attempts;
            }
            sleep_unless_cancelled(&spec.cancel, backoff);
            backoff = (backoff * 2).min(VIEWER_RECONNECT_MAX);
            continue 'attempts;
        }
        // The attach is on the wire: a later attempt must not present the
        // initial cursor again (see `resume_for_attempt`). Failed writes
        // above keep `attach_sent` false, so their retry may reuse it.
        attach_sent = true;
        backoff = VIEWER_RECONNECT_MIN;
        let end = read_attempt(&hub, &spec, &mut reader);
        shutdown_link(&spec.link);
        match end {
            AttemptEnd::Cancelled => break 'attempts,
            AttemptEnd::Ended => {
                // A healthy-looking attach that immediately ends (daemon
                // flapping) must not hot-spin connects.
                sleep_unless_cancelled(&spec.cancel, VIEWER_RECONNECT_MIN);
            }
        }
    }
    hub.viewer_finished(spec.client, spec.generation);
}

fn shutdown_link(link: &Mutex<Option<LocalWriter>>) {
    if let Ok(mut slot) = link.lock() {
        if let Some(mut writer) = slot.take() {
            let _ = writer.shutdown();
        }
    }
}

fn read_attempt(hub: &Arc<Hub>, spec: &Spec, reader: &mut transport::LocalReader) -> AttemptEnd {
    let mut gate = ReplayGate::new();
    let negotiated = spec.negotiated.is_some();
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 65536];
    loop {
        if spec.cancel.load(Ordering::SeqCst) {
            return AttemptEnd::Cancelled;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => return AttemptEnd::Ended,
            Ok(n) => n,
            Err(_) => {
                return if spec.cancel.load(Ordering::SeqCst) {
                    AttemptEnd::Cancelled
                } else {
                    AttemptEnd::Ended
                };
            }
        };
        decoder.feed(&buf[..n]);
        loop {
            let frame = match decoder.next_decoded() {
                Ok(Some(Decoded::Frame(frame))) => frame,
                Ok(Some(Decoded::UndecodableControl(_))) => continue,
                Ok(None) => break,
                Err(_) => return AttemptEnd::Ended,
            };
            match frame {
                Frame::Data { session, bytes } if session == spec.name => {
                    let was_live = gate.is_live();
                    if let Some(marker) = gate.on_data(&spec.name) {
                        if !hub.queue_viewer_out(spec.client, spec.generation, &spec.name, marker) {
                            return AttemptEnd::Cancelled;
                        }
                    }
                    if !hub.queue_viewer_out(
                        spec.client,
                        spec.generation,
                        &spec.name,
                        Out::Binary(Arc::new(bytes)),
                    ) {
                        return AttemptEnd::Cancelled;
                    }
                    // The replay slot frees only once the first Data
                    // frame has actually been forwarded — never on the
                    // announcement alone, and never from a frame that
                    // failed to queue. (The browser commits its cursor
                    // later still, after xterm parses this frame; an
                    // expired slot may already have stopped counting,
                    // but that accounting releases nothing downstream.)
                    if !was_live && gate.is_live() {
                        hub.viewer_replay_done(spec.client, spec.generation);
                    }
                }
                Frame::Control(ControlMsg::AttachBacklog {
                    name,
                    epoch,
                    end_offset,
                    full,
                }) if name == spec.name => {
                    let announce = Announce {
                        epoch,
                        end_offset,
                        full,
                    };
                    if let Some(marker) = gate.on_announce(&spec.name, announce, negotiated) {
                        if !hub.queue_viewer_out(spec.client, spec.generation, &spec.name, marker) {
                            return AttemptEnd::Cancelled;
                        }
                    }
                }
                Frame::Control(ControlMsg::Exit { name, code }) if name == spec.name => {
                    let out = Out::Text(Arc::new(
                        serde_json::json!({ "t": "exit", "name": name, "code": code }).to_string(),
                    ));
                    if !hub.queue_viewer_out(spec.client, spec.generation, &spec.name, out) {
                        return AttemptEnd::Cancelled;
                    }
                }
                // Attach failures (no such session) arrive only on this
                // viewer's own connection: report to this client alone,
                // never the shared broadcast the control link uses. The
                // queue attempt lives in the guard because a refused
                // forward means this viewer is gone (cancelled/evicted).
                Frame::Control(ControlMsg::Error { msg })
                    if !hub.queue_viewer_out(
                        spec.client,
                        spec.generation,
                        &spec.name,
                        Hub::error_msg(&msg),
                    ) =>
                {
                    return AttemptEnd::Cancelled;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_marker_is_the_bare_historical_shape() {
        let Out::Text(text) = backlog_marker("s1", None, false) else {
            panic!("text marker")
        };
        assert_eq!(text.as_str(), r#"{"name":"s1","t":"backlog"}"#);
        // Even with an announcement in hand, an unnegotiated viewer gets no
        // new fields — old clients must see byte-identical markers.
        let announce = Announce {
            epoch: 7,
            end_offset: 42,
            full: true,
        };
        let Out::Text(text) = backlog_marker("s1", Some(&announce), false) else {
            panic!("text marker")
        };
        assert_eq!(text.as_str(), r#"{"name":"s1","t":"backlog"}"#);
    }

    #[test]
    fn negotiated_marker_carries_cursor_fields_with_a_string_epoch() {
        let announce = Announce {
            epoch: 1_712_345_678_901_234_567,
            end_offset: 42,
            full: false,
        };
        let Out::Text(text) = backlog_marker("s1", Some(&announce), true) else {
            panic!("text marker")
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["t"], "backlog");
        assert_eq!(v["name"], "s1");
        assert_eq!(v["epoch"], "1712345678901234567");
        assert_eq!(v["endOffset"], 42);
        assert_eq!(v["full"], false);
    }

    #[test]
    fn gate_announces_once_then_treats_every_frame_as_live() {
        let mut gate = ReplayGate::new();
        assert!(!gate.is_live());
        let announce = Announce {
            epoch: 3,
            end_offset: 10,
            full: true,
        };
        assert!(gate.on_announce("s", announce, true).is_some());
        // A duplicate announcement before the replay must not re-mark.
        assert!(gate.on_announce("s", announce, true).is_none());
        assert!(
            gate.on_data("s").is_none(),
            "announced replay needs no legacy marker"
        );
        assert!(gate.is_live());
        assert!(
            gate.on_data("s").is_none(),
            "live frames never carry a marker"
        );
        assert!(gate.on_announce("s", announce, true).is_none());
    }

    #[test]
    fn gate_falls_back_to_a_bare_marker_on_unannounced_first_data() {
        // A daemon too old to know `resume` sends no announcement: the
        // first Data IS the replay, so tag it once, bare, then go live.
        let mut gate = ReplayGate::new();
        let Out::Text(text) = gate.on_data("s").expect("fallback marker") else {
            panic!("text marker")
        };
        assert_eq!(text.as_str(), r#"{"name":"s","t":"backlog"}"#);
        assert!(gate.is_live());
        assert!(gate.on_data("s").is_none());
    }

    #[test]
    fn first_attempt_presents_the_negotiated_cursor() {
        let negotiated = Some(Cursor { epoch: 7, offset: 1234 });
        assert_eq!(
            resume_for_attempt(negotiated, false),
            AttachResume { epoch: 7, offset: 1234 }
        );
    }

    #[test]
    fn reconnect_after_attach_sent_forces_a_full_replay() {
        // The regression: `run` used to re-send this same cursor on every
        // reconnect attempt, so the daemon replayed the delta on top of
        // bytes the browser had already appended. Once an attach is on
        // the wire the only safe resume is epoch 0 (full), however often
        // the link drops afterwards.
        let negotiated = Some(Cursor { epoch: 7, offset: 1234 });
        assert_eq!(
            resume_for_attempt(negotiated, true),
            AttachResume { epoch: 0, offset: 0 }
        );
    }

    #[test]
    fn legacy_viewer_always_gets_epoch_zero() {
        assert_eq!(
            resume_for_attempt(None, false),
            AttachResume { epoch: 0, offset: 0 }
        );
        assert_eq!(
            resume_for_attempt(None, true),
            AttachResume { epoch: 0, offset: 0 }
        );
    }

    /// A hub whose registry holds one synthetic viewer per
    /// `(client, age)` pair. Ages backdate the pending clock instead of
    /// sleeping, so the timeout boundary is exercised exactly.
    fn hub_with_viewers(specs: &[(u64, Duration)]) -> Arc<Hub> {
        let hub = Hub::new(
            std::path::PathBuf::from("/synthetic.sock"),
            std::path::PathBuf::from("/synthetic"),
        );
        let mut inner = hub.inner.lock().unwrap();
        for &(client, age) in specs {
            let (mut handle, _spec) = new_viewer(client, "s", client + 1000, None);
            handle.init_started_at = Instant::now() - age;
            inner.viewers.insert(client, handle);
        }
        drop(inner);
        hub
    }

    #[test]
    fn pending_replay_expires_at_the_timeout_without_mutating_the_handle() {
        let (handle, _spec) = new_viewer(1, "s", 1, None);
        let start = handle.init_started_at;
        assert!(handle.pending_replay(start));
        assert!(handle.pending_replay(start + REPLAY_INIT_TIMEOUT - Duration::from_millis(1)));
        // At exactly the bound the slot has expired (strict `<`).
        assert!(!handle.pending_replay(start + REPLAY_INIT_TIMEOUT));
        assert!(!handle.pending_replay(start + REPLAY_INIT_TIMEOUT + Duration::from_secs(1)));
        // Expiry is accounting only: the predicate delivered nothing and
        // cleared nothing — the viewer is still awaiting its first frame.
        assert!(handle.initializing);
    }

    #[test]
    fn idle_legacy_viewers_expire_out_of_the_replay_limit() {
        // The W1 stall: 16 viewers attached to a legacy daemon before
        // idle empty panes — no announcement, no frame, ever. Their
        // slots must free by age so new launches are not refused forever.
        let aged = REPLAY_INIT_TIMEOUT + Duration::from_secs(1);
        let specs: Vec<(u64, Duration)> = (1..=16).map(|c| (c, aged)).collect();
        let hub = hub_with_viewers(&specs);
        let inner = hub.inner.lock().unwrap();
        assert!(
            inner.viewers.values().all(|h| h.initializing),
            "expiry faked no delivery: every flag is still awaiting a frame"
        );
        assert!(can_start(&inner, 999), "aged-out pendings must free launches");
    }

    #[test]
    fn fresh_genuine_pending_still_counts_against_the_replay_cap() {
        // Bounded genuine pending: viewers still inside the timeout keep
        // counting, so a join burst cannot exceed the cap just because
        // expiry exists.
        let specs: Vec<(u64, Duration)> = (1..=16).map(|c| (c, Duration::ZERO)).collect();
        let hub = hub_with_viewers(&specs);
        let inner = hub.inner.lock().unwrap();
        assert!(!can_start(&inner, 999), "16 fresh pendings fill the cap");
        assert!(can_start(&inner, 1), "replacing one's own viewer stays free");

        let specs: Vec<(u64, Duration)> = (1..=15).map(|c| (c, Duration::ZERO)).collect();
        let hub = hub_with_viewers(&specs);
        let inner = hub.inner.lock().unwrap();
        assert!(can_start(&inner, 999), "15 fresh pendings leave the 16th slot");
    }

    #[test]
    fn expired_viewers_still_count_toward_the_total_viewer_cap() {
        // Age expiry protects launches from idleness; it does not raise
        // the socket/queue ceiling — the total cap binds regardless.
        let aged = REPLAY_INIT_TIMEOUT + Duration::from_secs(1);
        let specs: Vec<(u64, Duration)> = (1..=128).map(|c| (c, aged)).collect();
        let hub = hub_with_viewers(&specs);
        let inner = hub.inner.lock().unwrap();
        assert!(!can_start(&inner, 999), "128 aged viewers still fill the total cap");
        assert!(can_start(&inner, 1), "replacing one's own aged viewer stays free");
    }

    #[test]
    fn removing_a_viewer_frees_its_slots_and_cancels_once() {
        // Cleanup path (stop/switch/eviction takes the registry entry
        // out): the freed entry must immediately readmit a launch, and
        // shutdown must stay idempotent for whichever path runs second.
        let specs: Vec<(u64, Duration)> = (1..=16).map(|c| (c, Duration::ZERO)).collect();
        let hub = hub_with_viewers(&specs);
        {
            let inner = hub.inner.lock().unwrap();
            assert!(!can_start(&inner, 999));
        }
        let removed = {
            let mut inner = hub.inner.lock().unwrap();
            inner.viewers.remove(&3).expect("registered viewer")
        };
        removed.cancel_and_shutdown();
        removed.cancel_and_shutdown();
        assert!(removed.is_cancelled());
        let inner = hub.inner.lock().unwrap();
        assert!(can_start(&inner, 999), "cleanup must free the replay slot");
    }

    #[test]
    fn replay_done_from_a_replaced_generation_clears_nothing() {
        // Late frames for a replaced viewer must not release the new
        // generation's slot: only the registered generation counts.
        let hub = Hub::new(
            std::path::PathBuf::from("/synthetic.sock"),
            std::path::PathBuf::from("/synthetic"),
        );
        let (handle, _spec) = new_viewer(5, "s", 7, None);
        hub.inner.lock().unwrap().viewers.insert(5, handle);
        hub.viewer_replay_done(5, 6);
        let inner = hub.inner.lock().unwrap();
        assert!(inner.viewers[&5].initializing, "stale generation ignored");
        drop(inner);
        hub.viewer_replay_done(5, 7);
        let inner = hub.inner.lock().unwrap();
        assert!(!inner.viewers[&5].initializing, "own generation releases");
    }

    #[test]
    fn capable_daemon_empty_replay_is_signalled_by_announce_not_by_expiry() {
        // Explicit empty delta: the announcement marker (with cursor
        // fields) is the signal, emitted before the empty Data frame.
        // The gate is NOT live on the announcement alone — the slot and
        // any cursor commit wait until that Data frame is consumed.
        let mut gate = ReplayGate::new();
        let announce = Announce {
            epoch: 3,
            end_offset: 10,
            full: false,
        };
        let Out::Text(text) = gate.on_announce("s", announce, true).expect("marker") else {
            panic!("text marker")
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["epoch"], "3");
        assert_eq!(v["endOffset"], 10);
        assert_eq!(v["full"], false);
        assert!(!gate.is_live(), "announce alone commits nothing");
        // The (empty) replay Data frame: no second marker, gate goes live.
        assert!(gate.on_data("s").is_none());
        assert!(gate.is_live());
    }

    #[test]
    fn legacy_expiry_fabricates_no_cursor_marker_on_the_first_real_frame() {
        // Idle legacy pane: the slot expires with nothing sent. When the
        // pane finally produces a real frame, the marker that precedes
        // it is the bare legacy shape carrying NO cursor fields — there
        // is nothing for the browser to commit an offset from, and no
        // fabricated acknowledgement dressed the live frame up as one.
        let mut gate = ReplayGate::new();
        let (handle, _spec) = new_viewer(1, "s", 1, Some(Cursor { epoch: 7, offset: 10 }));
        let now = handle.init_started_at + REPLAY_INIT_TIMEOUT + Duration::from_secs(1);
        assert!(!handle.pending_replay(now), "slot expired by age");
        let Out::Text(text) = gate.on_data("s").expect("bare legacy marker") else {
            panic!("text marker")
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["t"], "backlog");
        assert!(v.get("epoch").is_none(), "no fabricated epoch: {v}");
        assert!(v.get("endOffset").is_none(), "no fabricated endOffset: {v}");
        assert!(v.get("full").is_none(), "no fabricated full flag: {v}");
        assert!(gate.is_live());
        assert!(gate.on_data("s").is_none(), "later frames are plain live");
    }

    #[test]
    fn reconnect_starts_a_fresh_gate_and_forces_a_full_replay() {
        // After an expired idle first attempt, a reconnect must not
        // inherit the old gate or re-present the initial cursor: the
        // fresh attempt forces epoch 0 and its gate accepts the new
        // daemon's full-replay announcement from scratch.
        let negotiated = Some(Cursor { epoch: 7, offset: 1234 });
        assert_eq!(
            resume_for_attempt(negotiated, true),
            AttachResume { epoch: 0, offset: 0 }
        );

        let first_gate = ReplayGate::new();
        assert!(!first_gate.is_live(), "idle first attempt never went live");

        let mut gate = ReplayGate::new();
        let announce = Announce {
            epoch: 9,
            end_offset: 99,
            full: true,
        };
        let Out::Text(text) = gate.on_announce("s", announce, true).expect("full marker") else {
            panic!("text marker")
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["full"], true);
        assert_eq!(v["epoch"], "9");
        assert_eq!(v["endOffset"], 99);
        assert!(!gate.is_live());
        assert!(gate.on_data("s").is_none());
        assert!(gate.is_live());

        // Legacy-daemon reconnect: a fresh gate still falls back to the
        // bare marker on its first real frame.
        let mut legacy_gate = ReplayGate::new();
        assert!(legacy_gate.on_data("s").is_some());
        assert!(legacy_gate.is_live());
    }
}
