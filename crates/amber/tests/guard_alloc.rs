//! The guard thread acts when there is no memory left, so once it is running
//! it must not need any. A test of its own because the allocator is global.
#![cfg(target_os = "linux")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{mpsc, Arc};

use amber::pause_guard::{
    Pane, PaneFiles, PauseGuard, PauseSwitch, SharedTable, Table, EVENTS_WAITING,
};
use amber::pty::PtySession;

thread_local! {
    /// Allocations on this thread since counting started.
    static COUNT: Cell<Option<u64>> = const { Cell::new(None) };
}

struct Counting;

impl Counting {
    fn note() {
        let _ = COUNT.try_with(|count| count.set(count.get().map(|n| n + 1)));
    }
}

// Safety: everything is passed on to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::note();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        Self::note();
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_warm_guard_tick_allocates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let table = SharedTable::default();
    let mut panes = Vec::new();
    for slot in 1..=20 {
        let workload = dir.path().join(slot.to_string());
        std::fs::create_dir(&workload).unwrap();
        // As long as the real file.
        let stat = format!("anon 1048576\nfile 0\nshmem 0\n{}", "some_counter 0\n".repeat(200));
        std::fs::write(workload.join("memory.stat"), stat).unwrap();
        std::fs::write(workload.join("memory.swap.current"), "4096\n").unwrap();
        std::fs::write(workload.join("cgroup.freeze"), "0").unwrap();
        let command = portable_pty::CommandBuilder::new("/bin/cat");
        panes.push(Pane {
            slot,
            epoch: 1,
            session: Arc::new(PtySession::spawn(command, 24, 80, 4096).unwrap()),
            files: Arc::new(PaneFiles::open(&workload).unwrap()),
            can_freeze: false,
            protected: false,
        });
    }
    let sessions: Vec<_> = panes.iter().map(|pane| Arc::clone(&pane.session)).collect();
    *table.lock().unwrap() = Arc::new(Table { lines: Some((8, 25)), panes });

    // Low on memory, so that every rule is looked at.
    let meminfo = dir.path().join("meminfo");
    std::fs::write(&meminfo, "MemTotal: 33554432 kB\nMemAvailable: 1048576 kB\n").unwrap();
    let (tell, _events) = mpsc::sync_channel(EVENTS_WAITING);
    let mut guard = PauseGuard::new(table, meminfo.clone(), tell, PauseSwitch::default());
    let mut now = 1_000_000;
    let mut tick = || {
        now += 250;
        guard.tick(now);
    };
    (1..=10).for_each(|_| tick());
    COUNT.set(Some(0));
    drop(Box::new(1));
    assert_eq!(COUNT.replace(Some(0)), Some(1), "allocations aren't being counted");
    // Past the point where the policy starts to forget old samples.
    (11..=200).for_each(|_| tick());
    let allocated = COUNT.take();
    assert_eq!(allocated, Some(0));

    // The tick that matters most: one pane takes what is left.
    let mut grown_kb = 0;
    while !sessions[0].is_paused() {
        grown_kb += 65_536;
        assert!(grown_kb < 1_048_576, "never paused");
        let stat = format!("anon {}\nfile 0\nshmem 0\n", (1024 + grown_kb) * 1024);
        std::fs::write(dir.path().join("1/memory.stat"), stat).unwrap();
        let left = format!("MemTotal: 33554432 kB\nMemAvailable: {} kB\n", 1_048_576 - grown_kb);
        std::fs::write(&meminfo, left).unwrap();
        COUNT.set(Some(0));
        tick();
        assert_eq!(COUNT.take(), Some(0), "after growing by {grown_kb} kB");
    }
    assert_eq!(std::fs::read_to_string(dir.path().join("1/cgroup.freeze")).unwrap(), "1");
    for session in sessions {
        session.kill().unwrap();
    }
}
