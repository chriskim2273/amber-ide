//! Golden fixtures for everything `StateStore` keeps on disk, under
//! `blood/fixtures/state/`. `AMBER_BLESS=1` rewrites them; otherwise any
//! difference between what Rust writes or reads and the fixture fails.
//!
//! One `#[test]` for all cases, so that `index.json` has one writer.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use amber_core::proto::RecoveryEvent;
use amber_core::state::*;
use serde_json::{json, Value};

const GROUP: &str = "store";
const T: u64 = 1_700_000_000;
const CWD: &str = "/srv/demo/project";

type Tree = BTreeMap<String, Vec<u8>>;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../blood/fixtures/state")
}

fn walk(root: &Path, dir: &Path, out: &mut Tree) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(root, &path, out);
        } else {
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
}

fn tree(root: &Path) -> Tree {
    let mut out = Tree::new();
    walk(root, root, &mut out);
    out
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn pretty(value: &Value) -> Vec<u8> {
    let mut out = serde_json::to_vec_pretty(value).unwrap();
    out.push(b'\n');
    out
}

struct Golden {
    bless: bool,
    failures: Vec<String>,
    index: Vec<Value>,
}

impl Golden {
    fn compare(&mut self, rel: &str, got: &Tree) {
        let dir = fixtures().join(rel);
        if self.bless {
            let _ = fs::remove_dir_all(&dir);
            for (name, bytes) in got {
                put(&dir, name, bytes);
            }
            return;
        }
        let want = tree(&dir);
        for name in want.keys().chain(got.keys()) {
            let (w, g) = (want.get(name), got.get(name));
            if w != g {
                let at = match (w, g) {
                    (Some(w), Some(g)) => {
                        let n = w.iter().zip(g).take_while(|(a, b)| a == b).count();
                        format!("differs at byte {n} (fixture {} bytes, Rust {})", w.len(), g.len())
                    }
                    (Some(_), None) => "is in the fixture but Rust does not produce it".into(),
                    _ => "is produced by Rust but missing from the fixture".into(),
                };
                let line = format!("{rel}/{name} {at}");
                if !self.failures.contains(&line) {
                    self.failures.push(line);
                }
            }
        }
    }

    fn list(&mut self, rel: &str, description: &str) {
        self.index.push(json!({"path": rel, "group": GROUP, "description": description}));
    }

    /// A state directory exactly as the Rust code leaves it. `build` also
    /// reads it back and asserts the values.
    fn store(&mut self, rel: &str, description: &str, build: impl FnOnce(&Path)) {
        let work = tempfile::tempdir().unwrap();
        build(work.path());
        self.list(rel, description);
        self.compare(rel, &tree(work.path()));
    }

    /// `input/` is handed to the reader; `expected.json` says what came back.
    /// With `after`, the directory the reader leaves is kept too.
    fn read(
        &mut self,
        rel: &str,
        description: &str,
        input: &[(&str, &[u8])],
        after: bool,
        run: impl FnOnce(&StateStore, &Path) -> Value,
    ) {
        let work = tempfile::tempdir().unwrap();
        // The committed input is what gets read, so a changed byte is seen by
        // the reader as well as by the byte comparison.
        let committed = tree(&fixtures().join(rel).join("input"));
        let generated: Tree =
            input.iter().map(|(n, b)| (n.to_string(), b.to_vec())).collect();
        let used = if self.bless { &generated } else { &committed };
        for (name, bytes) in used {
            put(work.path(), name, bytes);
        }
        let expected = run(&StateStore::new(work.path()), work.path());
        let text = String::from_utf8(pretty(&expected)).unwrap();
        let text = text.replace(work.path().to_str().unwrap(), "<root>");

        let mut got: Tree =
            generated.into_iter().map(|(n, b)| (format!("input/{n}"), b)).collect();
        got.insert("expected.json".into(), text.into_bytes());
        if after {
            got.extend(tree(work.path()).into_iter().map(|(n, b)| (format!("after/{n}"), b)));
        }
        self.list(rel, description);
        self.compare(rel, &got);
    }

    fn finish(mut self) {
        let path = fixtures().join("index.json");
        let old: Value = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({"cases": []}));
        let mut cases: Vec<Value> = old["cases"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|case| case["group"] != GROUP)
            .collect();
        cases.extend(self.index.clone());
        cases.sort_by_key(|case| case["path"].as_str().unwrap().to_string());
        if self.bless {
            let index = json!({
                "about": "Golden on-disk state. store/<case>/ is a state directory as written; read/<case>/ is input/ plus expected.json (and after/ where reading changes the directory). In expected.json, <root> stands for the state directory. Only file bytes are recorded: empty directories and mode bits are not (see atomic-write.md).",
                "normalised": {
                    "time": "every timestamp is a fixed value passed in, except where a case says it is normalised",
                    "session order": "directory listing order is unspecified, so expected.json sorts sessions by name",
                    "map order": "the order of keys in the maps of snapshot-health.json is unspecified, so written fixtures have one key per map"
                },
                "operations": operations(),
                "cases": cases,
            });
            fs::write(&path, pretty(&index)).unwrap();
        } else {
            if old["operations"] != operations() {
                self.failures.push("index.json operations differ".into());
            }
            for case in &self.index {
                if !old["cases"].as_array().unwrap().contains(case) {
                    self.failures.push(format!("index.json lacks or differs for {case}"));
                }
            }
            for case in old["cases"].as_array().unwrap() {
                if case["group"] == GROUP && !self.index.contains(case) {
                    self.failures.push(format!("index.json lists a case nothing produces: {case}"));
                }
            }
            // A directory nobody lists is a stale or misspelled fixture.
            for kind in ["store", "read"] {
                let mut files = Tree::new();
                walk(&fixtures(), &fixtures().join(kind), &mut files);
                for file in files.keys() {
                    let listed = old["cases"].as_array().unwrap().iter().any(|case| {
                        file.starts_with(&format!("{}/", case["path"].as_str().unwrap()))
                    });
                    if !listed {
                        self.failures.push(format!("{file} belongs to no case in index.json"));
                    }
                }
            }
        }
        assert!(
            self.failures.is_empty(),
            "golden state fixtures differ (AMBER_BLESS=1 rewrites them):\n{}",
            self.failures.join("\n")
        );
    }
}

/// What the keys of `expected.json` mean, for a reader that has no Rust.
fn operations() -> Value {
    json!({
        "result shape": "{\"ok\": value} or {\"error\": text}; a value that is not wrapped cannot fail",
        "list_sessions": "read every sessions/*.json, skipping unreadable ones",
        "read_session [name]": "read sessions/<name>.json; ok null when there is none",
        "read_claude [name]": "read claude/<name>.json; in read/claude the keys are the names",
        "read_scrollback": "read scrollback/<name>.bin",
        "read_snapshot_health": "read snapshot-health.json; null when absent or unreadable",
        "stale_sessions": "of the listed names, those whose entry in sessions is missing or more than max_age seconds older than now",
        "recover_pending_rename": "finish or undo the rename that rename.json records; ok false means cleanup failed and the journal is kept",
        "rename_session": "rename amber-1-1-0-move to amber-1-2-0-move; 'with a journal pending' does it while rename.json exists, 'of a missing source' renames the name absent",
        "list_recovery_events(limit)": "newest events in file order; limit 0 means 200",
        "append_recovery_event": "append the value of sample_event",
        "sample_event": serde_json::to_value(event(1)).unwrap(),
        "list_closed": "the rows of closed-sessions.json that pass validation",
        "archive_closed": "archive the value of sample_closed",
        "sample_closed": serde_json::to_value(closed(1)).unwrap(),
        "read/closed-rejects": "each key is sample_closed with that one field replaced, then archived",
        "load_config": "parse config.toml; ok is the parsed settings, memory_normalized is [memory] after unsafe values are replaced",
        "pressure_was_normalized": "true when a [pressure] value was clamped or defaulted; null when the file does not load",
        "unusable_memory_settings": "one warning per [memory] value that was replaced",
        "sets_unused_soft_limit": "the file has memory.session_high_mb",
        "load_token": "read web-token, trimmed; null when blank or not UTF-8",
        "load_or_create_token": "the same token, or a newly made one; file_rewritten says whether the file changed",
        "mosaic": "what the web server takes from ui-layout.json",
        "layout_cas_text_is_the_file": "the editor's load returns the file text unchanged; null when it reads as absent",
        "expected none / expected stale": "save the text next over the file, expecting no file, or a version that is not current",
        "record hook reports": "read/app-record-session-refused: each key is a refused SessionStart report for session agent",
        "append / file_sizes": "result of appending one memory-history record, and the size of every file afterwards"
    })
}

const KINDS: [SessionKind; 8] = [
    SessionKind::Shell,
    SessionKind::Claude,
    SessionKind::Grok,
    SessionKind::Codex,
    SessionKind::OpenCode,
    SessionKind::Hermes,
    SessionKind::Pi,
    SessionKind::Muse,
];

fn bare(name: &str, kind: SessionKind) -> SessionMeta {
    SessionMeta {
        name: name.into(),
        cwd: CWD.into(),
        kind,
        updated: T,
        title: None,
        resume_as_claude: false,
        resume_as_muse: false,
        resume_as_codex: false,
        run_state: None,
        slot: 0,
        protected: false,
        memory_limit_mb: None,
    }
}

fn full(name: &str, kind: SessionKind) -> SessionMeta {
    SessionMeta {
        title: Some("Title \"quoted\" \\ é 漢 🦀".into()),
        resume_as_claude: true,
        resume_as_muse: true,
        resume_as_codex: true,
        run_state: Some("suspended".into()),
        slot: u32::MAX,
        protected: true,
        memory_limit_mb: Some(u64::MAX),
        ..bare(name, kind)
    }
}

fn claude_bare() -> ClaudeMeta {
    ClaudeMeta {
        session_id: "00000000-0000-4000-8000-000000000001".into(),
        cwd: CWD.into(),
        updated: T,
        session_file: None,
        agent_kind: None,
    }
}

fn claude_full(kind: SessionKind) -> ClaudeMeta {
    ClaudeMeta {
        session_file: Some("/srv/demo/agent/session.jsonl".into()),
        agent_kind: Some(kind),
        ..claude_bare()
    }
}

fn closed(n: u32) -> ClosedSession {
    ClosedSession {
        id: format!("{n:032x}"),
        closed_at: T + u64::from(n),
        name: format!("amber-1-1-{n}-closed"),
        cwd: CWD.into(),
        kind: SessionKind::Shell,
        title: None,
        session_id: None,
        session_file: None,
        agent_kind: None,
    }
}

fn event(n: u32) -> RecoveryEvent {
    RecoveryEvent {
        at: T + u64::from(n),
        sequence: 999,
        level: "info".into(),
        event: "e".into(),
        session: None,
        detail: format!("{n}"),
        code: None,
    }
}

/// Bytes a terminal can emit: every value, escapes, broken UTF-8.
fn scrollback_bytes() -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..=255).collect();
    bytes.extend_from_slice(b"\x1b[1;31mred\x1b[0m\r\n\xc3\x28\xe2\x82\xff\xfe\x00\n");
    bytes
}

fn health_full() -> SnapshotHealth {
    let component = SessionComponentHealth {
        metadata: T,
        history: T - 10,
        recording: T - 20,
        error: Some("history: made-up write error".into()),
    };
    SnapshotHealth {
        updated: T,
        failures: 3,
        sessions: HashMap::from([("amber-1-1-0-a".to_string(), T - 10)]),
        components: HashMap::from([("amber-1-1-0-a".to_string(), component)]),
        health_write_failures: 2,
        last_pass_failed_sessions: vec!["amber-1-1-1-b".into(), "amber-1-1-0-a".into()],
    }
}

fn written(g: &mut Golden) {
    // No wildcard arm: a new session kind does not compile until it is placed.
    let order = KINDS.map(|kind| match kind {
        SessionKind::Shell => 0,
        SessionKind::Claude => 1,
        SessionKind::Grok => 2,
        SessionKind::Codex => 3,
        SessionKind::OpenCode => 4,
        SessionKind::Hermes => 5,
        SessionKind::Pi => 6,
        SessionKind::Muse => 7,
    });
    assert_eq!(order, [0, 1, 2, 3, 4, 5, 6, 7]);
    g.store("store/sessions-unset", "one session of every kind, every optional field unset", |root| {
        let store = StateStore::new(root);
        for (i, kind) in KINDS.into_iter().enumerate() {
            let meta = bare(&format!("amber-1-1-{i}-{}", kind.as_str()), kind);
            store.write_session(&meta).unwrap();
            assert_eq!(store.read_session(&meta.name).unwrap(), Some(meta));
        }
    });
    g.store("store/sessions-set", "one session of every kind, every optional field set", |root| {
        let store = StateStore::new(root);
        for (i, kind) in KINDS.into_iter().enumerate() {
            let meta = full(&format!("amber-2-1-{i}-{}", kind.as_str()), kind);
            store.write_session(&meta).unwrap();
            assert_eq!(store.read_session(&meta.name).unwrap(), Some(meta));
        }
    });
    g.store("store/claude", "claude/<name>.json with no optional field, and with both for every agent_kind", |root| {
        let store = StateStore::new(root);
        store.write_claude("unset", &claude_bare()).unwrap();
        for kind in KINDS {
            let meta = claude_full(kind);
            store.write_claude(kind.as_str(), &meta).unwrap();
            assert_eq!(store.read_claude(kind.as_str()).unwrap(), Some(meta));
        }
    });
    g.store("store/scrollback", "scrollback/<name>.bin is the raw bytes, including NUL and invalid UTF-8; an empty one is an empty file", |root| {
        let store = StateStore::new(root);
        store.write_scrollback("binary", &scrollback_bytes()).unwrap();
        store.write_scrollback("empty", b"").unwrap();
        assert_eq!(store.read_scrollback("binary").unwrap(), Some(scrollback_bytes()));
        assert_eq!(store.read_scrollback("empty").unwrap(), Some(Vec::new()));
        assert_eq!(store.read_scrollback("missing").unwrap(), None);
        assert!(store.scrollback_exists("empty") && !store.scrollback_exists("missing"));
    });
    g.store("store/config-default", "config.toml written from the defaults", |root| {
        let store = StateStore::new(root);
        store.save_config(&Config::default()).unwrap();
        assert_eq!(store.load_config().unwrap(), Config::default());
    });
    g.store("store/config-full", "config.toml with every optional value set and no default left", |root| {
        let store = StateStore::new(root);
        let path = |name: &str| Some(PathBuf::from(format!("/opt/demo/bin/{name}")));
        let config = Config {
            claude_path: path("claude"),
            grok_path: path("grok"),
            codex_path: path("codex"),
            opencode_path: path("opencode"),
            hermes_path: path("hermes"),
            pi_path: path("pi"),
            muse_path: path("muse"),
            snapshot_interval_secs: 30,
            scrollback_bytes: 1_048_576,
            memory: MemoryConfig {
                enabled: false,
                budget_mb: Some(8192),
                session_high_mb: 2048,
                pane_limit: false,
                pane_max_mb: Some(4096),
                emergency_pause: false,
                pause_below_pct: 5,
                clear_above_pct: 40,
                history: false,
            },
            pressure: PressureConfig {
                cpu_some_percent: 50.5,
                io_full_percent: 0.0,
                memory_full_percent: 100.0,
                sustain_seconds: 1,
                cooldown_seconds: 3600,
            },
        };
        store.save_config(&config).unwrap();
        assert_eq!(store.load_config().unwrap(), config);
    });
    g.store("store/closed", "closed-sessions.json: newest first, unset and set rows, title trimmed, blank title dropped", |root| {
        let store = StateStore::new(root);
        store.archive_closed(&closed(1)).unwrap();
        let mut set = closed(2);
        set.kind = SessionKind::Pi;
        set.title = Some("  padded title  ".into());
        set.session_id = Some("ses_demo".into());
        set.session_file = Some("/srv/demo/agent/session.jsonl".into());
        set.agent_kind = Some(SessionKind::Pi);
        store.archive_closed(&set).unwrap();
        let mut blank = closed(3);
        blank.title = Some("   ".into());
        store.archive_closed(&blank).unwrap();
        let rows = store.list_closed().unwrap();
        assert_eq!(rows.iter().map(|r| r.closed_at - T).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!((rows[0].title.as_deref(), rows[1].title.as_deref()), (None, Some("padded title")));
    });
    g.store("store/closed-cap", "31 panes archived, then one re-archived: 30 rows stay, the oldest is gone, the repeated id moves to the front", |root| {
        let store = StateStore::new(root);
        for n in 1..=31 {
            store.archive_closed(&closed(n)).unwrap();
        }
        store.archive_closed(&closed(10)).unwrap();
        let rows = store.list_closed().unwrap();
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[0].id, closed(10).id);
        assert!(!rows.iter().any(|r| r.id == closed(1).id));
    });
    g.store("store/closed-take-restore-forget", "of rows 1..3: take 2, restore it (front), forget 3", |root| {
        let store = StateStore::new(root);
        for n in 1..=3 {
            store.archive_closed(&closed(n)).unwrap();
        }
        let taken = store.take_closed(&closed(2).id).unwrap().unwrap();
        assert_eq!(store.take_closed(&closed(2).id).unwrap(), None);
        store.restore_closed(&taken).unwrap();
        store.forget_closed(&closed(3).id).unwrap();
        store.forget_closed("unknown").unwrap();
        assert_eq!(store.list_closed().unwrap(), [closed(2), closed(1)]);
    });
    g.store("store/recovery-events", "recovery-events.json: the store assigns sequence, maps unknown levels to info and cuts long fields by characters", |root| {
        let store = StateStore::new(root);
        store.append_recovery_event(event(1)).unwrap();
        let mut long = event(2);
        long.level = "loud".into();
        long.event = "é".repeat(81);
        long.session = Some("ß".repeat(201));
        long.detail = "漢".repeat(513);
        long.code = Some(-9);
        let stored = store.append_recovery_event(long).unwrap();
        assert_eq!((stored.sequence, stored.level.as_str()), (2, "info"));
        assert_eq!(stored.event.chars().count(), 80);
        assert_eq!(stored.session.unwrap().chars().count(), 200);
        assert_eq!(stored.detail.chars().count(), 512);
        for level in ["warning", "error"] {
            let mut e = event(3);
            e.level = level.into();
            assert_eq!(store.append_recovery_event(e).unwrap().level, level);
        }
    });
    g.store("store/recovery-events-cap", "502 events appended: the newest 500 stay, sequences 3..502", |root| {
        let store = StateStore::new(root);
        for n in 1..=502 {
            store.append_recovery_event(event(n)).unwrap();
        }
        let all = store.list_recovery_events(u16::MAX).unwrap();
        assert_eq!((all.len(), all[0].sequence, all[499].sequence), (500, 3, 502));
        assert_eq!(store.list_recovery_events(0).unwrap().len(), 200);
        assert_eq!(store.list_recovery_events(2).unwrap(), all[498..]);
    });
    g.store("store/recovery-events-cleared", "a cleared journal is an empty array, not a missing file", |root| {
        let store = StateStore::new(root);
        store.append_recovery_event(event(1)).unwrap();
        store.clear_recovery_events().unwrap();
        assert!(store.list_recovery_events(0).unwrap().is_empty());
    });
    g.store("store/snapshot-health", "snapshot-health.json with every field set", |root| {
        let store = StateStore::new(root);
        store.write_snapshot_health(&health_full()).unwrap();
        assert_eq!(store.read_snapshot_health(), Some(health_full()));
    });
    g.store("store/snapshot-health-empty", "snapshot-health.json with nothing recorded", |root| {
        let store = StateStore::new(root);
        store.write_snapshot_health(&SnapshotHealth::default()).unwrap();
        assert_eq!(store.read_snapshot_health(), Some(SnapshotHealth::default()));
    });
}

const FROM: &str = "amber-1-1-0-move";
const TO: &str = "amber-1-2-0-move";
const SETTINGS: &[u8] = b"{\"hooks\":{}}";

fn rename_source(root: &Path) -> StateStore {
    let store = StateStore::new(root);
    let mut meta = full(FROM, SessionKind::Claude);
    meta.slot = 4;
    meta.memory_limit_mb = Some(4096);
    store.write_session(&meta).unwrap();
    store.write_claude(FROM, &claude_bare()).unwrap();
    put(root, &format!("claude/{FROM}.settings.json"), SETTINGS);
    store.write_scrollback(FROM, &scrollback_bytes()).unwrap();
    store
}

/// A state directory as it is in the middle of a real rename, journal and all.
/// A named pipe in place of the first artifact holds the rename still right
/// after the journal is written.
#[cfg(unix)]
fn mid_rename() -> Tree {
    let work = tempfile::tempdir().unwrap();
    let root = work.path();
    let store = rename_source(root);
    let recording = root.join(format!("claude/{FROM}.json"));
    let bytes = fs::read(&recording).unwrap();
    fs::remove_file(&recording).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(&recording).status().unwrap().success());
    std::thread::scope(|scope| {
        let rename = scope.spawn(|| store.rename_session(FROM, TO));
        let journal = root.join("rename.json");
        let started = std::time::Instant::now();
        while !journal.exists() {
            assert!(!rename.is_finished(), "rename ended without a journal");
            assert!(started.elapsed().as_secs() < 10, "no rename journal");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let journal_bytes = fs::read(&journal).unwrap();
        // Opens once the rename is reading the pipe, and lets it finish.
        fs::write(&recording, &bytes).unwrap();
        rename.join().unwrap().unwrap();
        let after = tempfile::tempdir().unwrap();
        rename_source(after.path());
        let mut state = tree(after.path());
        state.insert("rename.json".into(), journal_bytes);
        state
    })
}

/// The directory after each mutation `rename_session` makes, in its order.
#[cfg(unix)]
fn crash_state(step: usize, mid: &Tree) -> Tree {
    let done = tempfile::tempdir().unwrap();
    rename_source(done.path()).rename_session(FROM, TO).unwrap();
    let done = tree(done.path());
    let mut state = mid.clone();
    let artifact = |dir: &str, name: &str, ext: &str| format!("{dir}/{name}.{ext}");
    let parts = [("claude", "json"), ("claude", "settings.json"), ("scrollback", "bin")];
    for (i, (dir, ext)) in parts.iter().enumerate() {
        if step > i {
            let to = artifact(dir, TO, ext);
            state.insert(to.clone(), done[&to].clone());
        }
        if step >= 6 + i {
            state.remove(&artifact(dir, FROM, ext));
        }
    }
    if step >= 4 {
        let to = artifact("sessions", TO, "json");
        state.insert(to.clone(), done[&to].clone());
    }
    if step >= 5 {
        state.remove(&artifact("sessions", FROM, "json"));
    }
    state
}

fn sessions_json(store: &StateStore) -> Value {
    let mut sessions = store.list_sessions().unwrap();
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    serde_json::to_value(sessions).unwrap()
}

fn result_json<T: serde::Serialize>(result: anyhow::Result<T>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn recover(store: &StateStore, root: &Path) -> Value {
    let recovery = result_json(store.recover_pending_rename());
    json!({
        "recover_pending_rename": recovery,
        "sessions": sessions_json(store),
        "journal_left": root.join("rename.json").exists(),
    })
}

fn borrow(state: &Tree) -> Vec<(&str, &[u8])> {
    state.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect()
}

#[cfg(unix)]
fn renames(g: &mut Golden) {
    g.store("store/rename/before", "a session with every per-session file, before rename_session", |root| {
        rename_source(root);
    });
    g.store("store/rename/after", "the same directory after renaming amber-1-1-0-move to amber-1-2-0-move", |root| {
        let store = rename_source(root);
        store.rename_session(FROM, TO).unwrap();
        assert!(store.read_session(FROM).unwrap().is_none());
        assert_eq!(store.read_session(TO).unwrap().unwrap().name, TO);
    });
    let mid = mid_rename();
    g.store("store/rename/journal", "the directory in the middle of a rename, with rename.json as Rust writes it", |root| {
        for (name, bytes) in &mid {
            put(root, name, bytes);
        }
    });
    let what = [
        "journal written",
        "agent recording copied",
        "settings file copied",
        "scrollback copied",
        "destination metadata written (both names on disk)",
        "source metadata removed (committed)",
        "source recording removed",
        "source settings removed",
        "source scrollback removed, journal still there",
    ];
    for (step, what) in what.iter().enumerate() {
        let state = crash_state(step, &mid);
        g.read(
            &format!("read/rename-crash-{step}"),
            &format!("crash after: {what}; recover_pending_rename"),
            &borrow(&state),
            true,
            recover,
        );
    }

    // A file cannot be removed when it is a directory, so cleanup fails.
    let mut stuck = crash_state(5, &mid);
    stuck.remove(&format!("scrollback/{FROM}.bin"));
    stuck.insert(format!("scrollback/{FROM}.bin/keep"), b"x".to_vec());
    g.read("read/rename-cleanup-fails", "committed rename, a source artifact cannot be removed: false, journal kept", &borrow(&stuck), true, recover);

    let mut early = crash_state(3, &mid);
    early.remove(&format!("scrollback/{TO}.bin"));
    early.insert(format!("scrollback/{TO}.bin/keep"), b"x".to_vec());
    g.read("read/rename-cleanup-fails-uncommitted", "uncommitted rename, a destination copy cannot be removed: false, journal kept", &borrow(&early), true, recover);

    let journal = String::from_utf8(mid["rename.json"].clone()).unwrap();
    let to_line = format!("\"to\": \"{TO}\"");
    assert!(journal.contains(&to_line));
    let mut bad = |case: &str, why: &str, change: &dyn Fn(&mut Tree)| {
        let mut state = mid.clone();
        change(&mut state);
        g.read(&format!("read/{case}"), why, &borrow(&state), true, recover);
    };
    for (case, why, to) in [
        ("rename-journal-same-name", "journal with from == to is refused", FROM),
        ("rename-journal-slash", "journal name with a slash is refused", "../escape"),
        ("rename-journal-dotdot", "journal name .. is refused", ".."),
        ("rename-journal-empty-name", "journal with an empty name is refused", ""),
    ] {
        let text = journal.replace(&to_line, &format!("\"to\": \"{to}\""));
        bad(case, why, &move |s| {
            s.insert("rename.json".into(), text.clone().into_bytes());
        });
    }
    bad("rename-journal-corrupt", "truncated rename.json is an error and stays", &|s| {
        s.insert("rename.json".into(), b"{\"from\":".to_vec());
    });
    bad("rename-metadata-mismatch", "source metadata changed since the journal: refused", &|s| {
        let path = format!("sessions/{FROM}.json");
        let text = String::from_utf8(s[&path].clone()).unwrap().replace("\"slot\": 4", "\"slot\": 5");
        s.insert(path, text.into_bytes());
    });
    bad("rename-metadata-missing", "journal with neither metadata file: refused", &|s| {
        s.remove(&format!("sessions/{FROM}.json"));
    });

    g.read("read/rename-refusals", "rename_session errors that leave the directory alone", &borrow(&crash_state(0, &mid)), true, |store, _| {
        json!({
            "with a journal pending": result_json(store.rename_session(FROM, TO)),
            "of a missing source": result_json(store.rename_session("absent", TO)),
        })
    });
    let mut taken = tempfile::tempdir().map(|d| {
        rename_source(d.path());
        tree(d.path())
    }).unwrap();
    taken.insert(format!("scrollback/{TO}.bin"), b"someone else".to_vec());
    g.read("read/rename-target-taken", "rename_session onto an existing artifact is refused before anything is written", &borrow(&taken), true, |store, _| {
        json!({ "rename_session": result_json(store.rename_session(FROM, TO)) })
    });
}

fn removal(g: &mut Golden) {
    g.store("store/remove/before", "two sessions, one with every per-session file", |root| {
        let store = rename_source(root);
        store.write_session(&bare("keep", SessionKind::Shell)).unwrap();
    });
    g.store("store/remove/after", "remove_session removes recording, settings, scrollback and metadata of one name only", |root| {
        let store = rename_source(root);
        store.write_session(&bare("keep", SessionKind::Shell)).unwrap();
        store.remove_session(FROM).unwrap();
        store.remove_session("never-existed").unwrap();
    });
    g.store("store/remove/claude-only", "remove_claude removes only the recording", |root| {
        let store = rename_source(root);
        store.remove_claude(FROM).unwrap();
        store.remove_claude(FROM).unwrap();
    });
}

fn config_read(store: &StateStore) -> Value {
    let config = match store.load_config() {
        Ok(config) => {
            let mut value = serde_json::to_value(&config).unwrap();
            // Serialization leaves this one out when it is the default.
            value["memory"]["session_high_mb"] = json!(config.memory.session_high_mb);
            let mut normalized = serde_json::to_value(config.memory.normalized()).unwrap();
            normalized["session_high_mb"] = json!(config.memory.session_high_mb);
            json!({ "ok": value, "memory_normalized": normalized })
        }
        Err(error) => json!({ "error": error.to_string() }),
    };
    json!({
        "load_config": config,
        "pressure_was_normalized": store.load_config_with_diagnostics().ok().map(|(_, n)| n),
        "unusable_memory_settings": store.unusable_memory_settings(),
        "sets_unused_soft_limit": store.sets_unused_soft_limit(),
    })
}

fn configs(g: &mut Golden) {
    const HEAD: &str = "snapshot_interval_secs = 10\nscrollback_bytes = 2097152\n";
    g.read("read/config-absent", "no config.toml: defaults", &[], false, |s, _| config_read(s));
    let cases: [(&str, &str, &str); 14] = [
        ("config-no-memory", "only the two required keys: no [memory], no [pressure], no agent paths", ""),
        ("config-memory-empty", "empty [memory] and [pressure] tables", "[memory]\n[pressure]\n"),
        ("config-memory-partial", "[memory] with one key", "[memory]\nbudget_mb = 1024\n"),
        ("config-memory-wrong-types", "guard values of the wrong type or size count as missing", "[memory]\npane_limit = \"yes\"\npane_max_mb = -1\nemergency_pause = 1\npause_below_pct = 300\nclear_above_pct = 1.5\nhistory = []\n"),
        ("config-memory-out-of-range", "values that parse but would harm panes are replaced by normalized()", "[memory]\npane_max_mb = 100\npause_below_pct = 90\nclear_above_pct = 2\n"),
        ("config-memory-crossed", "clear_above_pct is kept at least 5 above pause_below_pct", "[memory]\npause_below_pct = 30\nclear_above_pct = 10\n"),
        ("config-retired-soft-limit", "session_high_mb has no effect but is still parsed and reported", "[memory]\nsession_high_mb = 4096\n"),
        ("config-unknown-keys", "unknown keys and tables are ignored", "tmux_path = \"/usr/bin/tmux\"\n[memory]\nsoft_limit = 1\n[gone]\nx = 1\n"),
        ("config-enabled-wrong-type", "a wrong type for enabled is an error", "[memory]\nenabled = \"no\"\n"),
        ("config-budget-wrong-type", "a wrong type for budget_mb is an error", "[memory]\nbudget_mb = \"8G\"\n"),
        ("config-pressure-clamped", "pressure values are clamped or defaulted, and reported", "[pressure]\ncpu_some_percent = 250.0\nio_full_percent = -1.0\nmemory_full_percent = nan\nsustain_seconds = 0\ncooldown_seconds = 5\n"),
        ("config-pressure-partial", "one pressure value, in range: not reported", "[pressure]\nsustain_seconds = 7\n"),
        ("config-pressure-wrong-type", "a wrong type in [pressure] is an error", "[pressure]\nsustain_seconds = \"long\"\n"),
        ("config-invalid-toml", "invalid TOML is an error", "[memory\nenabled = true\n"),
    ];
    for (case, why, tail) in cases {
        let text = format!("{HEAD}{tail}");
        g.read(&format!("read/{case}"), why, &[("config.toml", text.as_bytes())], false, |s, _| config_read(s));
    }
    g.read("read/config-empty", "an empty file lacks required keys: error", &[("config.toml", b"")], false, |s, _| config_read(s));
    g.read("read/config-missing-required", "scrollback_bytes has no default", &[("config.toml", b"snapshot_interval_secs = 10\n")], false, |s, _| config_read(s));
    g.read("read/config-not-utf8", "bytes that are not UTF-8 are an error", &[("config.toml", b"snapshot_interval_secs = 10 # \xff\n")], false, |s, _| config_read(s));
}

fn legacy(g: &mut Golden) {
    let minimal = br#"{"name":"old","cwd":"/srv/demo/project","kind":"claude","updated":1}"#;
    g.read("read/sessions-minimal", "a session record with every defaulted field missing", &[("sessions/old.json", minimal)], false, |s, _| {
        json!({ "list_sessions": sessions_json(s), "read_session": result_json(s.read_session("old")) })
    });
    let good = |name: &str| format!(r#"{{"name":"{name}","cwd":"/srv/demo/project","kind":"shell","updated":1}}"#);
    let (a, b) = (good("a"), good("b"));
    let extra = br#"{"name":"extra","cwd":"/srv/demo/project","kind":"pi","updated":1,"title":null,"run_state":"odd","future_field":[1]}"#;
    let inner = good("inner-name");
    g.read(
        "read/sessions-mixed",
        "bad records are skipped, only *.json is read, the name inside the file wins over the file name",
        &[
            ("sessions/a.json", a.as_bytes()),
            ("sessions/b.json", b.as_bytes()),
            ("sessions/extra.json", extra),
            ("sessions/file-name.json", inner.as_bytes()),
            ("sessions/corrupt.json", b"{\"name\":\"corr"),
            ("sessions/empty.json", b""),
            ("sessions/unknown-kind.json", br#"{"name":"u","cwd":"/","kind":"gemini","updated":1}"#),
            ("sessions/missing-field.json", br#"{"name":"m","cwd":"/","kind":"shell"}"#),
            ("sessions/folder.json/keep", b"x"),
            ("sessions/notes.txt", b"not a session"),
            ("sessions/a.json.123.4.tmp", b"{"),
            ("sessions/UPPER.JSON", good("upper").as_bytes()),
        ],
        false,
        |s, _| {
            json!({
                "list_sessions": sessions_json(s),
                "read_session corrupt": result_json(s.read_session("corrupt")),
                "read_session empty": result_json(s.read_session("empty")),
                "read_session unknown-kind": result_json(s.read_session("unknown-kind")),
                "read_session missing-field": result_json(s.read_session("missing-field")),
                "read_session absent": result_json(s.read_session("absent")),
            })
        },
    );
    g.read(
        "read/claude",
        "agent recordings: minimal, unknown fields, corrupt, absent",
        &[
            ("claude/old.json", br#"{"session_id":"abc","cwd":"/srv/demo/project","updated":1}"#),
            ("claude/extra.json", br#"{"session_id":"abc","cwd":"/","updated":1,"agent_kind":null,"later":true}"#),
            ("claude/corrupt.json", b"not json"),
            ("claude/bad-kind.json", br#"{"session_id":"abc","cwd":"/","updated":1,"agent_kind":"Pi"}"#),
        ],
        false,
        |s, _| {
            let read: BTreeMap<_, _> = ["old", "extra", "corrupt", "bad-kind", "absent"]
                .into_iter()
                .map(|name| (name, result_json(s.read_claude(name))))
                .collect();
            json!(read)
        },
    );

    let health = |s: &StateStore| {
        let health = s.read_snapshot_health();
        let names = ["fresh", "old", "never"].map(String::from);
        json!({
            "read_snapshot_health": health,
            "stale_sessions at now=1000 max_age=30 of fresh,old,never":
                health.as_ref().map(|h| h.stale_sessions(&names, 1000, 30)),
        })
    };
    for (case, why, bytes) in [
        ("health-minimal", "only the required field", &br#"{"updated":1000}"#[..]),
        ("health-before-components", "written before components and health_write_failures existed", br#"{"updated":1000,"failures":2,"sessions":{"fresh":990,"old":900}}"#),
        ("health-empty-component", "a component entry with every field missing; several keys, in any order", br#"{"updated":1000,"sessions":{"old":900,"fresh":1001},"components":{"old":{},"fresh":{"history":5}}}"#),
        ("health-corrupt", "a corrupt file reads as absent", b"{"),
        ("health-without-updated", "the required field missing reads as absent", br#"{"failures":1}"#),
    ] {
        g.read(&format!("read/{case}"), why, &[("snapshot-health.json", bytes)], false, |s, _| health(s));
    }

    let recovery = |s: &StateStore| json!({ "list_recovery_events(0)": result_json(s.list_recovery_events(0)) });
    g.read("read/recovery-minimal", "events with every defaulted field missing", &[("recovery-events.json", br#"[{"at":1,"level":"whatever","event":"x","detail":""}]"#)], false, |s, _| recovery(s));
    for (case, why, bytes) in [
        ("recovery-corrupt", "a corrupt journal is an error for list and append, and is left alone", &b"[{"[..]),
        ("recovery-one-bad-row", "one bad row makes the whole journal an error", br#"[{"at":1,"level":"info","event":"x","detail":""},{"at":2}]"#),
    ] {
        g.read(&format!("read/{case}"), why, &[("recovery-events.json", bytes)], true, |s, _| {
            json!({
                "list_recovery_events(0)": result_json(s.list_recovery_events(0)),
                "append_recovery_event": result_json(s.append_recovery_event(event(1))),
            })
        });
    }
    g.read("read/recovery-sequence-wrap", "the sequence after u32::MAX is 1", &[("recovery-events.json", br#"[{"at":1,"sequence":4294967295,"level":"info","event":"x","detail":""}]"#)], true, |s, _| {
        json!({ "append_recovery_event": result_json(s.append_recovery_event(event(1))) })
    });

    let closed_read = |s: &StateStore, _: &Path| json!({ "list_closed": result_json(s.list_closed()) });
    let row = |id: &str, name: &str, cwd: &str, more: &str| {
        format!(r#"{{"id":"{id}","closed_at":5,"name":"{name}","cwd":"{cwd}","kind":"shell"{more}}}"#)
    };
    let id = "0123456789abcdef";
    let rows = [
        row(id, "minimal", "/srv", ""),
        row("SHORT", "bad-id", "/srv", ""),
        row("0123456789ABCDEF", "upper-id", "/srv", ""),
        row(id, "a/b", "/srv", ""),
        row(id, "", "/srv", ""),
        row(id, "empty-cwd", "", ""),
        row(id, "control-cwd", "/srv\\n", ""),
        row(id, "control-title", "/srv", r#","title":"a\tb""#),
        row(id, "long-title", "/srv", &format!(r#","title":"{}""#, "t".repeat(121))),
        row(id, "slash-session-id", "/srv", r#","session_id":"a/b""#),
        row(id, "empty-session-file", "/srv", r#","session_file":"""#),
        row(id, "trimmed-title", "/srv", r#","title":"  t  ","later":1"#),
        "{\"id\":1}".to_string(),
        "null".to_string(),
    ];
    let rows = format!("[{}]", rows.join(",\n "));
    g.read("read/closed-bad-rows", "minimal rows load; rows that fail validation are skipped one by one", &[("closed-sessions.json", rows.as_bytes())], false, closed_read);
    g.read("read/closed-blank", "a blank file is an empty list", &[("closed-sessions.json", b" \n")], false, closed_read);
    g.read("read/closed-corrupt", "a file that is not a JSON array is an error and is not overwritten", &[("closed-sessions.json", b"{}")], true, |s, _| {
        json!({
            "list_closed": result_json(s.list_closed()),
            "archive_closed": result_json(s.archive_closed(&closed(1))),
        })
    });
    g.read("read/closed-rejects", "archive_closed errors for records it refuses; nothing is written", &[], true, |s, _| {
        let reject = |change: &dyn Fn(&mut ClosedSession)| {
            let mut record = closed(1);
            change(&mut record);
            result_json(s.archive_closed(&record))
        };
        json!({
            "id of 15": reject(&|r| r.id = "a".repeat(15)),
            "id of 65": reject(&|r| r.id = "a".repeat(65)),
            "name with backslash": reject(&|r| r.name = "a\\b".into()),
            "name of 201 bytes": reject(&|r| r.name = "n".repeat(201)),
            "cwd of 4097 bytes": reject(&|r| r.cwd = "c".repeat(4097).into()),
            "title of 121 bytes": reject(&|r| r.title = Some("t".repeat(121))),
            "session_id with newline": reject(&|r| r.session_id = Some("a\n".into())),
            "session_file with NUL": reject(&|r| r.session_file = Some("a\0".into())),
        })
    });

    g.read("read/missing-everything", "an empty state directory", &[], false, |s, _| {
        json!({
            "list_sessions": sessions_json(s),
            "read_session": result_json(s.read_session("x")),
            "read_claude": result_json(s.read_claude("x")),
            "read_scrollback": result_json(s.read_scrollback("x")),
            "read_snapshot_health": s.read_snapshot_health(),
            "list_recovery_events": result_json(s.list_recovery_events(0)),
            "list_closed": result_json(s.list_closed()),
            "recover_pending_rename": result_json(s.recover_pending_rename()),
        })
    });
}

/// The observable half of the rules in `atomic-write.md`.
#[cfg(unix)]
fn atomic_rules(g: &mut Golden) {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let work = tempfile::tempdir().unwrap();
    let root = work.path();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let names = |dir: &Path| {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };

    // New files get what any new file gets: 0666 less the umask.
    fs::write(root.join("plain"), b"x").unwrap();
    StateStore::atomic_write(&root.join("a/b/new"), b"1").unwrap();
    assert_eq!(mode(&root.join("a/b/new")), mode(&root.join("plain")));
    // The old file's mode is not carried over.
    fs::set_permissions(root.join("a/b/new"), fs::Permissions::from_mode(0o600)).unwrap();
    StateStore::atomic_write(&root.join("a/b/new"), b"2").unwrap();
    assert_eq!(mode(&root.join("a/b/new")), mode(&root.join("plain")));
    assert_eq!(names(&root.join("a/b")), ["new"]);

    // A symlink is replaced by a regular file; what it pointed at is kept.
    fs::write(root.join("pointee"), b"kept").unwrap();
    symlink(root.join("pointee"), root.join("link")).unwrap();
    StateStore::atomic_write(&root.join("link"), b"new").unwrap();
    assert!(fs::symlink_metadata(root.join("link")).unwrap().file_type().is_file());
    assert_eq!(fs::read(root.join("pointee")).unwrap(), b"kept");

    // A symlink to a directory is replaced in the same way.
    fs::create_dir(root.join("pointed-dir")).unwrap();
    symlink(root.join("pointed-dir"), root.join("dir-link")).unwrap();
    StateStore::atomic_write(&root.join("dir-link"), b"new").unwrap();
    assert!(fs::symlink_metadata(root.join("dir-link")).unwrap().file_type().is_file());

    // A directory target fails, stays, and leaves no temporary file.
    let d = root.join("d");
    fs::create_dir_all(d.join("target")).unwrap();
    let error = StateStore::atomic_write(&d.join("target"), b"new").unwrap_err();
    assert_eq!(names(&d), ["target"]);
    assert!(d.join("target").is_dir());
    let directory_error = error.to_string();

    // Temporary names are <file>.<pid>.<n>.tmp, created exclusively: with
    // every likely n taken, 1000 tries fail and nothing is touched.
    let t = root.join("t");
    fs::create_dir(&t).unwrap();
    for n in 0..20_000 {
        fs::write(t.join(format!("f.{}.{n}.tmp", std::process::id())), b"theirs").unwrap();
    }
    let error = StateStore::atomic_write(&t.join("f"), b"new").unwrap_err().to_string();
    assert!(error.starts_with("could not allocate a unique temp name for "), "{error}");
    assert!(!t.join("f").exists());
    assert_eq!(names(&t).len(), 20_000);
    let exhausted_error = error.replace(root.to_str().unwrap(), "<root>");

    let rules = pretty(&json!({
        "temporary_name": "<file name>.<pid>.<sequence>.tmp, in the target's directory",
        "temporary_open": "write-only, create-new; an existing name is skipped",
        "temporary_attempts": 1000,
        "order": ["create parent directories", "create temporary", "write all", "fsync temporary", "close", "rename over target", "open parent directory", "fsync parent directory"],
        "mode": "0666 less the umask, also when the target had another mode",
        "target_symlink": "replaced by a regular file; the pointee is untouched",
        "target_directory": { "error": directory_error, "temporary_left": false },
        "names_exhausted_error": exhausted_error,
    }));
    let path = fixtures().join("atomic-write.json");
    if g.bless {
        fs::write(&path, &rules).unwrap();
    } else if fs::read(&path).ok().as_deref() != Some(&rules[..]) {
        g.failures.push("atomic-write.json differs".into());
    }
}

#[test]
fn golden_state() {
    let mut g = Golden {
        bless: std::env::var_os("AMBER_BLESS").is_some_and(|v| v == "1"),
        failures: Vec::new(),
        index: Vec::new(),
    };
    if g.bless {
        fs::create_dir_all(fixtures()).unwrap();
    }
    written(&mut g);
    // Named pipes, symlinks and mode bits: the Windows port has its own rules.
    #[cfg(unix)]
    renames(&mut g);
    removal(&mut g);
    configs(&mut g);
    legacy(&mut g);
    #[cfg(unix)]
    atomic_rules(&mut g);
    g.finish();
}
