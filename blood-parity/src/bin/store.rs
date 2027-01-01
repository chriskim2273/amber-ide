use amber_core::proto::RecoveryEvent;
use amber_core::state::*;
use std::collections::HashMap;
use std::path::PathBuf;

const KINDS: [SessionKind; 8] = [
    SessionKind::Shell, SessionKind::Claude, SessionKind::Grok, SessionKind::Codex,
    SessionKind::OpenCode, SessionKind::Hermes, SessionKind::Pi, SessionKind::Muse,
];

fn name(i: u64) -> String { format!("amber-1-{}-{}-s{i}", i / 8 + 1, i % 8) }
fn moved(i: u64) -> String { format!("amber-2-{}-{}-s{i}", i / 8 + 1, i % 8) }

fn meta(i: u64) -> SessionMeta {
    let odd = i % 2 == 1;
    SessionMeta {
        name: name(i),
        cwd: PathBuf::from(format!("/srv/demo/p{i}/é \"q\" \\ \t \u{1} \u{7f} 漢🦀")),
        kind: KINDS[(i % 8) as usize],
        updated: 1_700_000_000 + i,
        title: odd.then(|| format!("title {i} </> \u{2028}")),
        resume_as_claude: i % 3 == 0,
        resume_as_muse: i % 5 == 0,
        resume_as_codex: i % 7 == 0,
        run_state: odd.then(|| "suspended".to_string()),
        slot: i as u32 + 1,
        protected: i % 4 == 0,
        memory_limit_mb: odd.then_some(1024 + i),
    }
}

fn scroll(i: u64, v: u8) -> Vec<u8> {
    (0..(i * 97 + 3)).map(|k| (k as u8).wrapping_add(v)).collect()
}

fn closed(n: u64) -> ClosedSession {
    ClosedSession {
        id: format!("{n:032x}"),
        closed_at: 1_700_000_000 + n,
        name: name(n),
        cwd: "/srv".into(),
        kind: KINDS[(n % 8) as usize],
        title: (n % 2 == 0).then(|| format!("  t{n}\u{a0}\u{3000}")),
        session_id: Some(format!("ses_{n}")),
        session_file: None,
        agent_kind: None,
    }
}

fn event(n: u64) -> RecoveryEvent {
    RecoveryEvent {
        at: 1_700_000_000 + n, sequence: 0, level: "warning".into(), event: format!("e{n}"),
        session: Some(name(n)), detail: "d\u{1f}é".repeat(200), code: Some(-(n as i32)),
    }
}

fn health(n: u64) -> SnapshotHealth {
    SnapshotHealth {
        updated: 1_700_000_000 + n,
        failures: n,
        sessions: HashMap::from([(name(n), n)]),
        components: HashMap::from([(name(n), SessionComponentHealth { metadata: n, history: 0, recording: 2, error: Some("x".into()) })]),
        health_write_failures: 1,
        last_pass_failed_sessions: vec![name(1), name(0)],
    }
}

fn write(s: &StateStore, root: &std::path::Path) -> anyhow::Result<()> {
    for i in 0..50 {
        s.write_session(&meta(i))?;
        if meta(i).kind != SessionKind::Shell {
            s.write_claude(&name(i), &ClaudeMeta {
                session_id: format!("conv-{i}"), cwd: meta(i).cwd, updated: i,
                session_file: (i % 2 == 0).then(|| "/srv/s.jsonl".into()),
                agent_kind: (i % 2 == 0).then_some(meta(i).kind),
            })?;
            StateStore::atomic_write(&root.join(format!("claude/{}.settings.json", name(i))), b"{\"hooks\":{}}")?;
        }
        s.write_scrollback(&name(i), &scroll(i, 1))?;
    }
    for n in 0..32 { s.archive_closed(&closed(n))?; }
    for n in 0..5 { s.append_recovery_event(event(n))?; }
    s.write_snapshot_health(&health(3))?;
    Ok(())
}

fn mutate(s: &StateStore) -> anyhow::Result<()> {
    let mut all = s.list_sessions()?;
    assert_eq!(all.len(), 50);
    all.sort_by_key(|m| m.updated);
    for (i, m) in all.iter().enumerate() {
        let i = i as u64;
        assert_eq!(*m, meta(i), "read back");
        assert_eq!(s.read_scrollback(&m.name)?.unwrap(), scroll(i, 1));
        if i % 3 == 0 {
            let mut changed = m.clone();
            changed.updated += 1000;
            changed.title = Some("changed".into());
            changed.run_state = None;
            s.write_session(&changed)?;
            s.write_scrollback(&m.name, &scroll(i, 9))?;
        }
    }
    for i in (0..50).step_by(4) { s.rename_session(&name(i), &moved(i))?; }
    for i in (1..50).step_by(6) { s.remove_session(&name(i))?; }
    s.remove_claude(&name(2))?;
    assert!(s.take_closed(&closed(20).id)?.is_some());
    s.forget_closed(&closed(21).id)?;
    s.archive_closed(&closed(40))?;
    s.append_recovery_event(event(9))?;
    s.write_snapshot_health(&health(7))?;
    Ok(())
}

fn dump(s: &StateStore) -> anyhow::Result<()> {
    let mut all = s.list_sessions()?;
    all.sort_by(|a, b| a.name.cmp(&b.name));
    for m in &all {
        println!("{}", serde_json::to_string(m)?);
        println!("{}", serde_json::to_string(&s.read_claude(&m.name)?)?);
        println!("{}", serde_json::to_string(&s.read_scrollback(&m.name)?)?);
    }
    println!("{}", serde_json::to_string(&s.list_closed()?)?);
    println!("{}", serde_json::to_string(&s.list_recovery_events(0)?)?);
    println!("{}", serde_json::to_string(&s.read_snapshot_health())?);
    Ok(())
}

// ---- crash churn: three claude sessions, each known by its conversation id ----

const CHURN: u64 = 3;
fn churn_name(i: u64, side: u64) -> String { format!("amber-1-{}-{i}-c{i}", side + 1) }
fn churn_scroll(i: u64, round: u64) -> Vec<u8> {
    format!("s{i} round {round:08}\n").repeat(3000).into_bytes()
}

fn churn_init(s: &StateStore, root: &std::path::Path) -> anyhow::Result<()> {
    for i in 0..CHURN {
        let mut m = meta(i);
        m.name = churn_name(i, 0);
        m.kind = SessionKind::Claude;
        s.write_session(&m)?;
        s.write_claude(&m.name, &ClaudeMeta { session_id: format!("conv-{i}"), cwd: m.cwd, updated: 0, session_file: None, agent_kind: None })?;
        StateStore::atomic_write(&root.join(format!("claude/{}.settings.json", m.name)), b"{}")?;
        s.write_scrollback(&m.name, &churn_scroll(i, 0))?;
    }
    Ok(())
}

fn current_side(s: &StateStore, i: u64) -> anyhow::Result<u64> {
    Ok(if s.read_session(&churn_name(i, 0))?.is_some() { 0 } else { 1 })
}

fn churn(s: &StateStore) -> anyhow::Result<()> {
    println!("ready");
    let mut round = 0u64;
    loop {
        round += 1;
        let i = round % CHURN;
        let side = current_side(s, i)?;
        s.rename_session(&churn_name(i, side), &churn_name(i, 1 - side))?;
        let name = churn_name(i, 1 - side);
        let mut m = s.read_session(&name)?.unwrap();
        m.updated = round;
        s.write_session(&m)?;
        s.write_scrollback(&name, &churn_scroll(i, round))?;
    }
}

fn recover(s: &StateStore, root: &std::path::Path) -> anyhow::Result<()> {
    let journal = root.join("rename.json").exists();
    assert!(s.recover_pending_rename()?, "cleanup incomplete");
    assert!(!root.join("rename.json").exists());
    let all = s.list_sessions()?;
    assert_eq!(all.len() as u64, CHURN, "sessions: {:?}", all.iter().map(|m| &m.name).collect::<Vec<_>>());
    for i in 0..CHURN {
        let mine: Vec<_> = all.iter().filter(|m| m.name.ends_with(&format!("c{i}"))).collect();
        assert_eq!(mine.len(), 1, "session {i} lost or doubled");
        let name = &mine[0].name;
        assert_eq!(s.read_claude(name)?.unwrap().session_id, format!("conv-{i}"));
        let bytes = s.read_scrollback(name)?.unwrap();
        let line = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
        assert!(bytes.len() == line * 3000 && bytes.chunks(line).all(|c| c == &bytes[..line]), "torn scrollback");
        assert!(bytes.starts_with(format!("s{i} ").as_bytes()));
        assert!(root.join(format!("claude/{name}.settings.json")).exists());
        let other = if name.starts_with("amber-1-1-") { churn_name(i, 1) } else { churn_name(i, 0) };
        for p in [format!("sessions/{other}.json"), format!("claude/{other}.json"), format!("claude/{other}.settings.json"), format!("scrollback/{other}.bin")] {
            assert!(!root.join(&p).exists(), "leftover {p}");
        }
        // The next rename still works.
        s.rename_session(name, &other)?;
    }
    println!("ok {}", if journal { "journal" } else { "clean" });
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let root = PathBuf::from(&args[2]);
    let s = StateStore::new(&root);
    match args[1].as_str() {
        "write" => write(&s, &root),
        "mutate" => mutate(&s),
        "dump" => dump(&s),
        "init" => churn_init(&s, &root),
        "churn" => churn(&s),
        "recover" => recover(&s, &root),
        "one" => { s.write_session(&meta(0))?; Ok(()) }
        "ren" => { s.rename_session(&name(0), &moved(0))?; Ok(()) }
        _ => anyhow::bail!("unknown"),
    }
}
