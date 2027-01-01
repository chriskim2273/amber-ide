//! Golden fixtures for the state files owned by the `amber` crate, reached
//! through its public API. Same rules as `amber-core/tests/golden_state.rs`,
//! which writes the header of `blood/fixtures/state/index.json`: bless that
//! one first. The helpers are a copy of its helpers.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use amber::layout_cas::{self, SaveResult};
use amber::manager::SessionManager;
use amber::memory_history::{GroupSample, HistoryRecord, HistoryWriter, PaneRecord};
use amber::{claude, codex, mosaic, web};
use amber_core::state::{ClaudeMeta, SessionKind, SessionMeta, StateStore};
use serde_json::{json, Value};

const GROUP: &str = "app";
const CWD: &str = "/srv/demo/project";
/// 2026-12-24 00:00:00 UTC.
const DAY: u64 = 1_798_070_400;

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
            let mut index = old.clone();
            index["cases"] = json!(cases);
            fs::write(&path, pretty(&index)).unwrap();
        } else {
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
        }
        assert!(
            self.failures.is_empty(),
            "golden state fixtures differ (AMBER_BLESS=1 rewrites them):\n{}",
            self.failures.join("\n")
        );
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// Replace a clock reading taken during the test with a fixed number.
fn normalise_time(path: &Path, prefix: &str, since: u64) {
    let text = fs::read_to_string(path).unwrap();
    let start = text.find(prefix).unwrap() + prefix.len();
    let digits = text[start..].bytes().take_while(u8::is_ascii_digit).count();
    let value: u64 = text[start..start + digits].parse().unwrap();
    assert!((since..=now()).contains(&value), "{value} is not a current time");
    fs::write(path, format!("{}1700000000{}", &text[..start], &text[start + digits..])).unwrap();
}

fn result_json<T: serde::Serialize, E: std::fmt::Display>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn session(name: &str, kind: SessionKind) -> SessionMeta {
    SessionMeta {
        name: name.into(),
        cwd: CWD.into(),
        kind,
        updated: 1,
        title: None,
        resume_as_claude: false,
        resume_as_muse: false,
        resume_as_codex: false,
        run_state: None,
        slot: 1,
        protected: false,
        memory_limit_mb: None,
    }
}

fn hooks(g: &mut Golden) {
    g.store("store/app-claude-settings", "claude/<name>.settings.json for hook command /opt/demo/bin/amber hook (pretty JSON, no newline)", |root| {
        let path = claude::write_settings(root, "amber-1-1-0-c", "/opt/demo/bin/amber hook").unwrap();
        assert_eq!(path, claude::settings_path(root, "amber-1-1-0-c"));
    });
    g.store("store/app-record-session", "claude/<name>.json from a SessionStart hook: updated is max(now, previous + 1), shown with a previous value in the future; a first record has its time normalised to 1700000000", |root| {
        let store = StateStore::new(root);
        let hook = format!(r#"{{"session_id":"conversation-2","cwd":"{CWD}","extra":1}}"#);
        store
            .write_claude("ahead", &ClaudeMeta {
                session_id: "conversation-1".into(),
                cwd: "/elsewhere".into(),
                updated: 4_000_000_000,
                session_file: Some("/srv/demo/agent/session.jsonl".into()),
                agent_kind: Some(SessionKind::Muse),
            })
            .unwrap();
        claude::record_session(&store, "ahead", &hook).unwrap();
        let since = now();
        claude::record_session(&store, "first", &hook).unwrap();
        normalise_time(&root.join("claude/first.json"), "\"updated\": ", since);
    });
    let meta = serde_json::to_vec_pretty(&session("agent", SessionKind::Claude)).unwrap();
    g.read("read/app-record-session-refused", "hook reports that are refused; no recording is written", &[("sessions/agent.json", &meta)], true, |store, _| {
        let run = |input: &str| result_json(claude::record_session(store, "agent", input));
        json!({
            "another directory": run(r#"{"session_id":"x","cwd":"/srv/other"}"#),
            "no session_id": run(r#"{"cwd":"/srv/demo/project"}"#),
            "pi": run(r#"{"agent_kind":"pi","session_id":"x"}"#),
            "not json": run("nope"),
        })
    });
    g.store("store/app-shell-init", "shell-init/ startup files that wrap codex in bash and zsh panes", |root| {
        for shell in ["/bin/bash", "/bin/zsh", "/usr/bin/fish"] {
            let mut command = portable_pty::CommandBuilder::new(shell);
            codex::configure_shell(&mut command, root, Path::new(shell)).unwrap();
        }
    });
}

fn secrets(g: &mut Golden) {
    g.store("store/app-tokens", "web-token and router-token: the token bytes alone, no newline, mode 0600 (made-up values; real ones are 43 base64url characters)", |root| {
        web::write_secret(root, web::TOKEN_FILE, b"not-a-real-web-token").unwrap();
        web::write_secret(root, "router-token", b"not-a-real-router-token").unwrap();
        assert_eq!(mode(&root.join("web-token")), 0o600);
        assert_eq!(mode(&root.join("router-token")), 0o600);
        assert_eq!(web::load_or_create_token(root, false).unwrap(), "not-a-real-web-token");
        // A minted token is random, so only its shape is checked.
        let minted = tempfile::tempdir().unwrap();
        let token = web::load_or_create_token(minted.path(), false).unwrap();
        assert!(token.len() == 43 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)));
        assert_eq!(fs::read_to_string(minted.path().join("web-token")).unwrap(), token);
        assert_eq!(mode(&minted.path().join("web-token")), 0o600);
        assert_ne!(web::load_or_create_token(minted.path(), true).unwrap(), token);
    });
    for (case, why, bytes, file_mode) in [
        ("app-token-whitespace", "surrounding whitespace is ignored and the file is not rewritten", &b"  not-a-real-token\r\n"[..], 0o600),
        ("app-token-blank", "a blank file reads as no token and is replaced by a minted one", b" \n", 0o600),
        ("app-token-not-private", "a token others can read is refused by load_or_create (mode 0644)", b"not-a-real-token", 0o644),
        ("app-token-not-utf8", "bytes that are not UTF-8 read as no token and are replaced", b"\xff\xfe", 0o600),
    ] {
        g.read(&format!("read/{case}"), why, &[("web-token", bytes)], false, |_, root| {
            let path = root.join("web-token");
            fs::set_permissions(&path, fs::Permissions::from_mode(file_mode)).unwrap();
            let read = web::load_token(root);
            let loaded = result_json(web::load_or_create_token(root, false).map(|token| {
                if read.as_deref() == Some(token.as_str()) { token } else { "<new random token>".into() }
            }));
            json!({
                "load_token": read,
                "load_or_create_token": loaded,
                "file_rewritten": fs::read(&path).unwrap() != bytes,
            })
        });
    }
}

fn node(n: &mosaic::Node) -> Value {
    match n {
        mosaic::Node::Leaf { pane_id } => json!({"kind": "leaf", "paneId": pane_id}),
        mosaic::Node::Split { dir, ratio, a, b } => {
            json!({"kind": "split", "dir": dir, "ratio": ratio, "a": node(a), "b": node(b)})
        }
    }
}

/// What `mosaic::load` returns, and what `layout_cas::load` returns.
fn layout_read(root: &Path) -> Value {
    let file = mosaic::load(root);
    let workspaces: BTreeMap<_, _> = file
        .workspaces
        .iter()
        .map(|(id, ws)| {
            let tabs: BTreeMap<_, _> = ws
                .tabs
                .iter()
                .map(|(id, tab)| (id, json!({"label": tab.label, "tree": tab.tree.as_ref().map(node)})))
                .collect();
            (id, json!({"activeTab": ws.active_tab, "label": ws.label, "tabOrder": ws.tab_order, "tabs": tabs}))
        })
        .collect();
    let frozen: BTreeMap<_, _> =
        file.frozen.iter().map(|(name, entry)| (name, json!({"note": entry.note}))).collect();
    let loaded = layout_cas::load(root);
    assert_eq!(loaded.text, loaded.version);
    json!({
        "mosaic": {"version": file.version, "activeWorkspace": file.active_workspace, "workspaces": workspaces, "frozen": frozen},
        "layout_cas_text_is_the_file": loaded.text.map(|t| t.into_bytes() == fs::read(root.join("ui-layout.json")).unwrap()),
    })
}

fn save_json(result: SaveResult) -> Value {
    match result {
        SaveResult::Ok { version } => json!({"ok": version}),
        SaveResult::Conflict { text, version } => json!({"conflict": {"text": text, "version": version}}),
        SaveResult::Error(error) => json!({"error": error}),
    }
}

const LAYOUT: &str = r#"{"version":2,"activeWorkspace":2,"workspaces":{"2":{"activeTab":3,"label":"work é","tabOrder":[3,1],"tabs":{"3":{"label":"logs","tree":{"kind":"split","dir":"h","ratio":0.25,"a":{"kind":"leaf","paneId":"amber-2-3-0-a"},"b":{"kind":"leaf","paneId":"browser-2-3-1-b"}}}}}},"frozen":{"amber-2-3-0-a":{"note":"later"}},"recentFiles":["/srv/demo/notes.md"],"unknown":true}"#;

fn layouts(g: &mut Golden) {
    g.store("store/app-layout", "ui-layout.json as layout_cas::save writes it: the caller's text byte for byte, mode 0600, lock removed", |root| {
        assert_eq!(layout_cas::save(root, LAYOUT, None), SaveResult::Ok { version: LAYOUT.into() });
        assert_eq!(mode(&root.join("ui-layout.json")), 0o600);
    });
    let cases: [(&str, &str, &[u8]); 7] = [
        ("app-layout-v2", "every field the daemon reads; app-only and unknown fields are ignored", LAYOUT.as_bytes()),
        ("app-layout-v1-defaults", "version 1 with every defaulted field missing", br#"{"version":1,"workspaces":{"1":{"tabs":{"1":{}}}},"frozen":{"x":{}}}"#),
        ("app-layout-no-version", "no version: read as empty", br#"{"activeWorkspace":5}"#),
        ("app-layout-unknown-version", "version 3: read as empty", br#"{"version":3,"activeWorkspace":5}"#),
        ("app-layout-bad-node", "one unknown node kind makes the whole file read as empty", br#"{"version":2,"workspaces":{"1":{"tabs":{"1":{"tree":{"kind":"stack"}}}}}}"#),
        ("app-layout-corrupt", "truncated JSON: read as empty, text still served to the editor", b"{\"version\":2,"),
        ("app-layout-not-utf8", "not UTF-8: read as absent", b"{\xc3\x28}"),
    ];
    for (case, why, bytes) in cases {
        g.read(&format!("read/{case}"), why, &[("ui-layout.json", bytes)], false, |_, root| layout_read(root));
    }
    g.read("read/app-layout-absent", "no ui-layout.json", &[], false, |_, root| layout_read(root));
    g.read("read/app-layout-conflict", "save with a stale version returns the current text and writes nothing", &[("ui-layout.json", b"current")], true, |_, root| {
        json!({
            "expected none": save_json(layout_cas::save(root, "next", None)),
            "expected stale": save_json(layout_cas::save(root, "next", Some("stale"))),
        })
    });
    g.read("read/app-layout-replace", "save with the current version replaces the file", &[("ui-layout.json", b"current")], true, |_, root| {
        save_json(layout_cas::save(root, "next", Some("current")))
    });
    let dead: &[u8] = b"amber-layout-lock-v1\npid=4294967000\nstart=linux:missing\ntoken=0\n";
    g.read("read/app-layout-lock-stale", "a ui-layout.json.lock left by a process that no longer exists is reclaimed", &[("ui-layout.json.lock", dead)], true, |_, root| {
        save_json(layout_cas::save(root, "next", None))
    });
    g.read("read/app-layout-lock-unreadable", "a lock that names no owner is never stolen: timeout after 2 s", &[("ui-layout.json.lock", b"amber-layout-lock-v1\npid=")], true, |_, root| {
        save_json(layout_cas::save(root, "next", None))
    });
}

fn record(at: u64) -> HistoryRecord {
    HistoryRecord {
        at,
        total_kb: 32_000_000,
        available_kb: 9_000_000,
        swap_free_kb: 1,
        memory_full_avg10: Some(1.5),
        panes: vec![PaneRecord { slot: 3, name: "amber-1-1-0-a".into(), kb: 7, swap_kb: 0 }],
        outside: vec![GroupSample { label: "editor \"é\"".into(), kb: 5 }],
    }
}

fn history(g: &mut Golden) {
    g.store("store/app-memory-history", "memory-history/<UTC day>.jsonl: one record per line, a new file per day; directory 0700, files 0600", |root| {
        let dir = root.join("memory-history");
        let mut writer = HistoryWriter::new(dir.clone());
        writer.append(&record(DAY + 86_399), false).unwrap();
        let empty = HistoryRecord { memory_full_avg10: None, panes: vec![], outside: vec![], ..record(DAY + 86_400) };
        writer.append(&empty, true).unwrap();
        writer.append(&record(DAY + 86_401), true).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("2026-12-24.jsonl")), 0o600);
    });
    let append = |_: &StateStore, root: &Path| {
        let mut writer = HistoryWriter::new(root.join("memory-history"));
        result_json(writer.append(&record(DAY), false))
    };
    g.read("read/app-memory-history-cut-line", "a last line cut short by a crash is ended before the next record", &[("memory-history/2026-12-24.jsonl", b"{\"at\":1}\n{\"at\":")], true, append);
    g.read(
        "read/app-memory-history-prune",
        "appending on 2026-12-24 keeps 14 days (2026-12-11 on), numbered parts included, and leaves other files",
        &[
            ("memory-history/2026-12-10.jsonl", b"old\n"),
            ("memory-history/2026-12-10.001.jsonl", b"old part\n"),
            ("memory-history/2026-12-11.jsonl", b"kept\n"),
            ("memory-history/2026-12-23.002.jsonl", b"kept part\n"),
            ("memory-history/notes.txt", b"not ours\n"),
            ("memory-history/2020-01-01.log", b"not ours\n"),
        ],
        true,
        append,
    );
    g.read("read/app-memory-history-full-day", "a day file of 16 MiB is renamed to <day>.<nnn>.jsonl, numbered after the highest part (the test makes the big file itself)", &[("memory-history/2026-12-24.002.jsonl", b"part\n")], false, |store, root| {
        let dir = root.join("memory-history");
        let mut full = vec![b'x'; 16 << 20];
        *full.last_mut().unwrap() = b'\n';
        fs::write(dir.join("2026-12-24.jsonl"), full).unwrap();
        let result = append(store, root);
        let files: BTreeMap<String, u64> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name().into_string().unwrap(), e.metadata().unwrap().len()))
            .collect();
        json!({"append": result, "file_sizes": files})
    });
}

fn daemon(g: &mut Golden) {
    g.store("store/app-clean-shutdown", "clean-shutdown: unix seconds in decimal, no newline (normalised to 1700000000)", |root| {
        let since = now();
        SessionManager::new(root).unwrap().mark_clean_shutdown().unwrap();
        normalise_time(&root.join("clean-shutdown"), "", since);
    });
    g.store("store/app-recovery-event", "an event recorded by the daemon (its time normalised to 1700000000)", |root| {
        let since = now();
        let manager = SessionManager::new(root).unwrap();
        manager.record_recovery_event("error", "session.restore_failed", Some("amber-1-1-0-a"), "made-up detail", Some(1));
        normalise_time(&root.join("recovery-events.json"), "\"at\": ", since);
    });
    g.read("read/app-clean-shutdown-consumed", "restore with no sessions removes the clean-shutdown marker and journals it (the event time normalised to 1700000000)", &[("clean-shutdown", b"1700000000")], true, |_, root| {
        let since = now();
        let restored = SessionManager::new(root).unwrap().restore();
        normalise_time(&root.join("recovery-events.json"), "\"at\": ", since);
        json!({
            "restore": result_json(restored.map(|_| ())),
            "marker_left": root.join("clean-shutdown").exists(),
        })
    });
}

#[test]
fn golden_app_state() {
    let mut g = Golden {
        bless: std::env::var_os("AMBER_BLESS").is_some_and(|v| v == "1"),
        failures: Vec::new(),
        index: Vec::new(),
    };
    hooks(&mut g);
    secrets(&mut g);
    layouts(&mut g);
    history(&mut g);
    daemon(&mut g);
    g.finish();
}
