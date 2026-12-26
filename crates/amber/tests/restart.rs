//! Slice 0 exit test (library level): sessions and their scrollback survive a
//! full SessionManager teardown + fresh restore, and a detached session gets a
//! real pty size (the point-4 "detached child at boot" trap).

use amber::manager::SessionManager;
use amber::pty::PtySession;
use amber_core::state::SessionKind;
use std::time::{Duration, Instant};

fn wait_contains(sess: &PtySession, needle: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sb = sess.scrollback();
        if sb.windows(needle.len()).any(|w| w == needle) {
            return;
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for {:?}; got {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&sb)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sessions_and_scrollback_survive_manager_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // First "daemon": create a shell session, produce output, snapshot, die.
    {
        let mgr = SessionManager::new(root).unwrap();
        let sess = mgr.create("work", "/tmp", SessionKind::Shell).unwrap();
        mgr.write("work", b"echo PERSIST_ME_42\n").unwrap();
        wait_contains(&sess, b"PERSIST_ME_42");
        mgr.snapshot().unwrap();
    } // mgr dropped == daemon death; children reaped as the ptys close.

    // Second "daemon": restore from the same state dir.
    let mgr2 = SessionManager::new(root).unwrap();
    mgr2.restore().unwrap();

    assert_eq!(mgr2.names(), vec!["work".to_string()]);
    let restored = mgr2.session("work").unwrap();
    let sb = restored.scrollback();
    assert!(
        sb.windows(13).any(|w| w == b"PERSIST_ME_42"),
        "restored scrollback missing persisted output: {:?}",
        String::from_utf8_lossy(&sb)
    );
    assert!(restored.is_alive(), "restored session should be running");
}

/// Poll until the ring's write counter holds still (shell startup/prompt
/// output has landed), so snapshot-skip assertions measure the snapshot
/// rather than a late prompt byte.
#[cfg(unix)]
fn wait_ring_quiet(sess: &PtySession) {
    let mut last = sess.scrollback_written();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = sess.scrollback_written();
        if now == last {
            return;
        }
        last = now;
        assert!(Instant::now() < deadline, "shell never went quiet");
    }
}

#[test]
#[cfg(unix)]
fn same_name_same_length_new_epoch_persists() {
    // Save a session's scrollback, remove it, recreate the SAME name
    // producing a DIFFERENT same-length marker, snapshot twice, then
    // restore. The byte-count-only cache used to call incarnation B
    // "unchanged" (same pushed-byte count) and leave A's file — or after
    // remove deleted it, no file at all — reporting success either way.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scrollback_path = root.join("scrollback").join("work.bin");

    let mgr = SessionManager::new(root).unwrap();
    let sess = mgr.create("work", "/tmp", SessionKind::Shell).unwrap();
    mgr.write("work", b"echo AAAA_MARKER_1\n").unwrap();
    wait_contains(&sess, b"AAAA_MARKER_1");
    wait_ring_quiet(&sess);
    mgr.snapshot().unwrap();
    let saved_a = std::fs::read(&scrollback_path).unwrap();
    assert!(saved_a.windows(13).any(|w| w == b"AAAA_MARKER_1"));
    mgr.remove("work").unwrap();
    assert!(!scrollback_path.exists());

    // Incarnation B: same name, same-length marker, different bytes.
    let sess_b = mgr.create("work", "/tmp", SessionKind::Shell).unwrap();
    mgr.write("work", b"echo ZZZZ_MARKER_2\n").unwrap();
    wait_contains(&sess_b, b"ZZZZ_MARKER_2");
    wait_ring_quiet(&sess_b);
    mgr.snapshot().unwrap();
    let saved_b = std::fs::read(&scrollback_path).unwrap();
    assert!(
        saved_b.windows(13).any(|w| w == b"ZZZZ_MARKER_2"),
        "new incarnation's scrollback was not persisted: {:?}",
        String::from_utf8_lossy(&saved_b)
    );

    // Quiet again: the second snapshot is a verified skip (same inode —
    // an atomic rewrite would have replaced the file).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(&scrollback_path).unwrap().ino();
        mgr.snapshot().unwrap();
        assert_eq!(
            std::fs::metadata(&scrollback_path).unwrap().ino(),
            inode,
            "quiet incarnation was rewritten on the second snapshot"
        );
    }
    drop(mgr);

    // Restore: only incarnation B's bytes come back.
    let mgr2 = SessionManager::new(root).unwrap();
    mgr2.restore().unwrap();
    let restored = mgr2.session("work").unwrap();
    let sb = restored.scrollback();
    assert!(
        sb.windows(13).any(|w| w == b"ZZZZ_MARKER_2"),
        "restored scrollback has the wrong incarnation's bytes: {:?}",
        String::from_utf8_lossy(&sb)
    );
}

#[test]
#[cfg(unix)]
fn partial_final_snapshot_has_no_clean_marker() {
    // A final snapshot with even one failing pane must leave NO clean
    // marker (the next boot treats the shutdown as incomplete); a
    // successful final snapshot arms it, and restore consumes it once.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scrollback_path = root.join("scrollback").join("work.bin");
    let marker = root.join("clean-shutdown");

    let mgr = SessionManager::new(root).unwrap();
    let sess = mgr.create("work", "/tmp", SessionKind::Shell).unwrap();
    mgr.write("work", b"echo FIRST_MARKER\n").unwrap();
    wait_contains(&sess, b"FIRST_MARKER");
    mgr.snapshot().unwrap();

    // Break only the final history write (directory squatting on the
    // scrollback path) after producing new output.
    mgr.write("work", b"echo FINAL_MARKER\n").unwrap();
    wait_contains(&sess, b"FINAL_MARKER");
    std::fs::remove_file(&scrollback_path).unwrap();
    std::fs::create_dir(&scrollback_path).unwrap();
    assert!(
        mgr.shutdown_after_final_snapshot().is_err(),
        "partial final snapshot must fail"
    );
    assert!(
        !marker.exists(),
        "clean marker armed after a partial final snapshot"
    );

    // Repair and shut down cleanly: marker arms, restore consumes it.
    std::fs::remove_dir(&scrollback_path).unwrap();
    mgr.shutdown_after_final_snapshot().unwrap();
    assert!(marker.exists(), "successful final snapshot must mark clean");
    drop(mgr);

    let mgr2 = SessionManager::new(root).unwrap();
    mgr2.restore().unwrap();
    assert!(!marker.exists(), "restore must consume the marker (single-use)");
    let restored = mgr2.session("work").unwrap();
    let sb = restored.scrollback();
    assert!(
        sb.windows(12).any(|w| w == b"FINAL_MARKER"),
        "final marker bytes missing after clean restore: {:?}",
        String::from_utf8_lossy(&sb)
    );
}

#[test]
fn detached_session_has_a_real_pty_size() {
    // A session with NO subscriber (detached, as at boot) must still have a
    // proper pty size — never 0x0 — so a size-sensitive child behaves.
    let dir = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(dir.path()).unwrap();
    let sess = mgr.create("t", "/tmp", SessionKind::Shell).unwrap();
    #[cfg(unix)]
    mgr.write("t", b"stty size\n").unwrap();
    #[cfg(unix)]
    wait_contains(&sess, b"24 80"); // rows cols, as configured at spawn
    #[cfg(windows)]
    mgr.write(
        "t",
        b"powershell.exe -NoProfile -NonInteractive -Command \"$s=$Host.UI.RawUI.WindowSize; Write-Output ('AMBER_SIZE_{0}_{1}' -f $s.Height,$s.Width)\"\r\n",
    )
    .unwrap();
    #[cfg(windows)]
    wait_contains(&sess, b"AMBER_SIZE_24_80");
}
