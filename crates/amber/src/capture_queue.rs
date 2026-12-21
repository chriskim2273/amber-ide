//! Bounded leader-coalesced queue for event-driven session captures.
//!
//! A burst of identity events (SessionStart hooks, supervisor
//! transitions, Pi hooks) used to serialize one capture at a time —
//! own process scan, persist, and health publish each — so a 45-pane
//! burst queued seconds deep. Here ONE leader per batch collects for
//! at most [`MAX_BATCH_COLLECT`], closes a generation cutoff, and
//! executes one batch (one shared scan, one result per distinct
//! session) resolving exactly the waiters enrolled by the cutoff.
//! Callers enroll anchored to the incarnation they observed and either
//! lead (executing outside every queue lock) or block lock-free.
//!
//! Invariants: at most one active batch; a request enrolled after the
//! cutoff — a later rotation included — is never acked by the closing
//! batch and is captured again in the next; at most
//! [`MAX_DISTINCT_PER_BATCH`] distinct sessions per batch (duplicates
//! coalesce); at most [`MAX_WAITERS`] unresolved (beyond that,
//! [`Busy`]); leadership transfers to a next-batch waiter on finish
//! — or on abandonment: dropping a [`Batch`] (including unwinding
//! through it) resolves its waiters as errors and promotes pending
//! requests capped the same way, so a dead leader never wedges the
//! queue.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a batch leader waits for more enrollments before closing
/// the batch cutoff and executing.
pub const MAX_BATCH_COLLECT: Duration = Duration::from_millis(5);
/// Maximum distinct sessions executed by one batch.
pub const MAX_DISTINCT_PER_BATCH: usize = 64;
/// Maximum unresolved requests (active batch + next-batch pending).
pub const MAX_WAITERS: usize = 256;

/// Identity anchor of one capture request: the incarnation (ring epoch)
/// observed at enrollment and the queue generation assigned then. A
/// batch resolves only generations at or below its cutoff, and only
/// for the incarnation the waiter anchored.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CaptureKey {
    pub incarnation: u64,
    pub generation: u64,
}

/// Enrollment refused because [`MAX_WAITERS`] requests are unresolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "capture queue busy ({MAX_WAITERS} captures pending)")
    }
}

impl std::error::Error for Busy {}

struct Slot<R> {
    result: Mutex<Option<Result<R, String>>>,
}

struct Rec<K, P, R> {
    key: CaptureKey,
    distinct: K,
    payload: P,
    slot: Arc<Slot<R>>,
}

struct Active<K, P, R> {
    id: u64,
    items: Vec<Rec<K, P, R>>,
    leader_present: bool,
    closed: bool,
}

struct State<K, P, R> {
    active: Option<Active<K, P, R>>,
    pending: Vec<Rec<K, P, R>>,
    next_generation: u64,
    next_batch_id: u64,
    unresolved: usize,
}

struct Inner<K, P, R> {
    state: Mutex<State<K, P, R>>,
    changed: Condvar,
}

fn distinct_count<K: Eq + std::hash::Hash, P, R>(items: &[Rec<K, P, R>]) -> usize {
    items
        .iter()
        .map(|rec| &rec.distinct)
        .collect::<HashSet<_>>()
        .len()
}

/// Poison-tolerant state lock: a leader that panics while holding a
/// queue lock must not wedge every later caller behind a poisoned
/// mutex (and cleanup running during unwinding must never panic).
fn lock_state<K, P, R>(inner: &Inner<K, P, R>) -> MutexGuard<'_, State<K, P, R>> {
    inner.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Poison-tolerant slot lock, for the same reason as [`lock_state`].
fn lock_slot<R>(slot: &Slot<R>) -> MutexGuard<'_, Option<Result<R, String>>> {
    slot.result.lock().unwrap_or_else(|e| e.into_inner())
}

/// Promote pending requests (FIFO) into the next active batch,
/// capped at [`MAX_DISTINCT_PER_BATCH`] distinct keys: the
/// first-seen distinct keys in FIFO order, plus every later duplicate
/// of an included key (duplicates coalesce onto that key's single
/// execution and consume no new distinct slot, matching `enroll`'s
/// join rule for a full active batch). Any remainder stays pending,
/// in its original FIFO order, for following batches. Returns the
/// new batch's id, or `None` when nothing is pending. Callers hold
/// the state lock and have already resolved any predecessor batch.
fn start_next_batch<K, P, R>(st: &mut State<K, P, R>, leader_present: bool) -> Option<u64>
where
    K: Eq + std::hash::Hash + Clone,
{
    if st.pending.is_empty() {
        return None;
    }
    let pending = std::mem::take(&mut st.pending);
    let mut head = Vec::new();
    let mut rest = Vec::new();
    let mut distincts: HashSet<K> = HashSet::new();
    for rec in pending {
        if distincts.contains(&rec.distinct) || distincts.len() < MAX_DISTINCT_PER_BATCH {
            distincts.insert(rec.distinct.clone());
            head.push(rec);
        } else {
            rest.push(rec);
        }
    }
    st.pending = rest;
    if head.is_empty() {
        return None;
    }
    st.next_batch_id += 1;
    let id = st.next_batch_id;
    st.active = Some(Active {
        id,
        items: head,
        leader_present,
        closed: false,
    });
    Some(id)
}

/// One request closed into a batch: its key, distinct-session identity,
/// and the payload anchored at enrollment.
#[derive(Clone, Debug)]
pub struct CapturedItem<K, P> {
    pub key: CaptureKey,
    pub distinct: K,
    pub payload: P,
}

/// The leader's handle on the active batch. The leader collects (waits
/// out the window, then closes the cutoff), executes the collected
/// items itself, and finishes the batch to resolve every waiter in it.
/// Dropping the handle without finishing abandons the batch safely
/// (see the `Drop` impl): waiters resolve as errors and leadership of
/// any pending requests passes on, so a dropped or panicking leader
/// can never wedge the queue.
pub struct Batch<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    inner: Arc<Inner<K, P, R>>,
    id: u64,
    leader_generation: u64,
}

/// A non-leader caller's reservation. Blocks without holding any lock
/// until its batch resolves it or leadership transfers to it.
pub struct WaitHandle<K, P, R> {
    inner: Arc<Inner<K, P, R>>,
    generation: u64,
    slot: Arc<Slot<R>>,
}

/// Outcome of [`WaitHandle::wait`].
pub enum WaitOutcome<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    /// This request's batch executed; the result is its own.
    Done(Result<R, String>),
    /// Leadership of the next batch transferred to this waiter; it must
    /// execute that batch (which includes this request) and then wait
    /// again for its own result.
    Lead(Batch<K, P, R>),
}

/// Result of [`CaptureQueue::enroll`].
pub enum Enroll<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    /// No batch was active: this caller leads the new batch.
    Leader(Batch<K, P, R>),
    /// A batch is active (or forming): this caller waits lock-free.
    Waiter(WaitHandle<K, P, R>),
}

/// The coalescing queue. Cheap to clone; share one per capture owner.
#[derive(Clone)]
pub struct CaptureQueue<K, P, R> {
    inner: Arc<Inner<K, P, R>>,
}

impl<K: Eq + std::hash::Hash + Clone + Send, P: Clone + Send, R: Send> Default
    for CaptureQueue<K, P, R>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + std::hash::Hash + Clone + Send, P: Clone + Send, R: Send> CaptureQueue<K, P, R> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    active: None,
                    pending: Vec::new(),
                    next_generation: 0,
                    next_batch_id: 0,
                    unresolved: 0,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    /// Enroll one request anchored to `incarnation`, or fail with
    /// [`Busy`] when [`MAX_WAITERS`] requests are already unresolved.
    /// The first caller into an idle queue leads the batch; callers
    /// arriving before the cutoff join it, later callers pend for the
    /// next batch.
    pub fn enroll(
        &self,
        distinct: K,
        incarnation: u64,
        payload: P,
    ) -> Result<Enroll<K, P, R>, Busy> {
        let mut st = lock_state(&self.inner);
        if st.unresolved >= MAX_WAITERS {
            return Err(Busy);
        }
        st.next_generation += 1;
        let generation = st.next_generation;
        let slot = Arc::new(Slot {
            result: Mutex::new(None),
        });
        let rec = Rec {
            key: CaptureKey {
                incarnation,
                generation,
            },
            distinct: distinct.clone(),
            payload,
            slot: Arc::clone(&slot),
        };
        st.unresolved += 1;
        let handle = WaitHandle {
            inner: Arc::clone(&self.inner),
            generation,
            slot,
        };
        if let Some(active) = st.active.as_mut() {
            let duplicate = active.items.iter().any(|r| r.distinct == distinct);
            if !active.closed
                && (duplicate || distinct_count(&active.items) < MAX_DISTINCT_PER_BATCH)
            {
                active.items.push(rec);
                self.inner.changed.notify_all();
                return Ok(Enroll::Waiter(handle));
            }
            st.pending.push(rec);
            self.inner.changed.notify_all();
            return Ok(Enroll::Waiter(handle));
        }
        st.pending.push(rec);
        // Idle implies no pending leftovers (a predecessor batch
        // either promoted them, capped, or resolved them all), so
        // the head started here is this request alone; routing the
        // creation through the capped promotion keeps every batch
        // creation path within [`MAX_DISTINCT_PER_BATCH`].
        let id = start_next_batch(&mut st, true).expect("just-enrolled request starts a batch");
        Ok(Enroll::Leader(Batch {
            inner: Arc::clone(&self.inner),
            id,
            leader_generation: generation,
        }))
    }
}

impl<K, P, R> Batch<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    /// A handle on the leader's own request, to wait on once this batch
    /// is finished.
    pub fn leader_waiter(&self) -> WaitHandle<K, P, R> {
        let st = lock_state(&self.inner);
        let slot = st
            .active
            .as_ref()
            .filter(|a| a.id == self.id)
            .and_then(|a| {
                a.items
                    .iter()
                    .find(|r| r.key.generation == self.leader_generation)
            })
            .map(|r| Arc::clone(&r.slot))
            .expect("leader request is in its own batch");
        WaitHandle {
            inner: Arc::clone(&self.inner),
            generation: self.leader_generation,
            slot,
        }
    }

    /// Wait out the collection window (ending early once the batch
    /// holds [`MAX_DISTINCT_PER_BATCH`] distinct keys), close the
    /// generation cutoff, and return the batch's items in enrollment
    /// order. Enrollments after the cutoff pend for the next batch.
    pub fn collect_window(&self, window: Duration) -> Vec<CapturedItem<K, P>> {
        let deadline = Instant::now() + window;
        let mut st = lock_state(&self.inner);
        loop {
            let active = st.active.as_ref().expect("leader batch is active");
            debug_assert_eq!(active.id, self.id);
            if distinct_count(&active.items) >= MAX_DISTINCT_PER_BATCH {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .inner
                .changed
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
        let active = st.active.as_mut().expect("leader batch is active");
        active.closed = true;
        active
            .items
            .iter()
            .map(|rec| CapturedItem {
                key: rec.key,
                distinct: rec.distinct.clone(),
                payload: rec.payload.clone(),
            })
            .collect()
    }

    /// Resolve every waiter in this batch from `results` (keyed by
    /// generation; a missing entry resolves as an explicit error, never
    /// a false success), promote pending requests to the next batch,
    /// and wake waiters — one of them claims leadership of the promoted
    /// batch from its own `wait`.
    pub fn finish(self, mut results: HashMap<u64, Result<R, String>>) {
        let mut st = lock_state(&self.inner);
        if let Some(active) = st.active.take() {
            debug_assert_eq!(active.id, self.id);
            st.unresolved -= active.items.len();
            for rec in active.items {
                let result = results
                    .remove(&rec.key.generation)
                    .unwrap_or_else(|| Err("capture leader did not resolve this request".into()));
                *lock_slot(&rec.slot) = Some(result);
            }
        }
        // Promote only a capped head of the pending requests; any
        // remainder stays pending (FIFO) for following batches, so
        // the next batch also holds at most
        // [`MAX_DISTINCT_PER_BATCH`] distinct keys.
        start_next_batch(&mut st, false);
        self.inner.changed.notify_all();
        // Release the lock before `self` drops: the `Drop` impl below
        // re-acquires it (as a no-op for this already-finished batch).
        drop(st);
    }
}

impl<K, P, R> Drop for Batch<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    /// Abandoning a batch without [`Batch::finish`] — dropping it, or
    /// unwinding through it after a leader panic — resolves its
    /// waiters with an explicit error (never a false success) and
    /// promotes pending requests to the next batch, exactly like
    /// `finish` with every result missing. A finished batch no longer
    /// matches the active id (its successor batch, if any, has a new
    /// id) and is a no-op here, so no waiter is ever resolved twice.
    /// Locking recovers from poison, so cleanup during unwinding can
    /// neither panic (which would abort) nor deadlock: the state lock
    /// is acquired once, like every other queue path.
    fn drop(&mut self) {
        let mut st = lock_state(&self.inner);
        if !st.active.as_ref().is_some_and(|a| a.id == self.id) {
            return;
        }
        let active = st.active.take().expect("active batch checked above");
        st.unresolved -= active.items.len();
        for rec in active.items {
            let mut slot = lock_slot(&rec.slot);
            if slot.is_none() {
                *slot = Some(Err("capture leader abandoned its batch".into()));
            }
        }
        start_next_batch(&mut st, false);
        self.inner.changed.notify_all();
    }
}

impl<K, P, R> WaitHandle<K, P, R> {
    /// This request's queue generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl<K, P, R> WaitHandle<K, P, R>
where
    K: Eq + std::hash::Hash + Clone + Send,
    P: Clone + Send,
    R: Send,
{
    /// Block (holding no lock) until this request's batch resolves it,
    /// or leadership of its batch transfers to this waiter.
    pub fn wait(&self) -> WaitOutcome<K, P, R> {
        let mut st = lock_state(&self.inner);
        loop {
            if let Some(result) = lock_slot(&self.slot).take() {
                return WaitOutcome::Done(result);
            }
            if let Some(active) = st.active.as_mut() {
                if !active.leader_present
                    && active
                        .items
                        .iter()
                        .any(|r| r.key.generation == self.generation)
                {
                    active.leader_present = true;
                    return WaitOutcome::Lead(Batch {
                        inner: Arc::clone(&self.inner),
                        id: active.id,
                        leader_generation: self.generation,
                    });
                }
            }
            st = self
                .inner
                .changed
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    type Queue = CaptureQueue<String, String, String>;

    fn enroll_waiter(queue: &Queue, distinct: &str) -> WaitHandle<String, String, String> {
        enroll_waiter_as(queue, distinct, 1)
    }

    fn enroll_waiter_as(
        queue: &Queue,
        distinct: &str,
        incarnation: u64,
    ) -> WaitHandle<String, String, String> {
        match queue
            .enroll(distinct.into(), incarnation, distinct.into())
            .unwrap()
        {
            Enroll::Waiter(h) => h,
            Enroll::Leader(_) => panic!("expected waiter enrollment"),
        }
    }

    #[test]
    fn burst_each_waiter_gets_its_own_result() {
        let queue = Queue::new();
        let (batch, leader_handle) = match queue.enroll("a".into(), 7, "a".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        // Real concurrent waiters: seven distinct rotations plus a
        // duplicate of the leader's own session.
        let mut threads = Vec::new();
        for distinct in ["b", "c", "d", "e", "f", "g", "h", "a"] {
            let queue = queue.clone();
            threads.push(thread::spawn(move || {
                let handle = enroll_waiter_as(&queue, distinct, 7);
                let generation = handle.generation();
                match handle.wait() {
                    WaitOutcome::Done(result) => (generation, result),
                    WaitOutcome::Lead(b) => {
                        let items = b.collect_window(Duration::ZERO);
                        let results = items
                            .iter()
                            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
                            .collect();
                        b.finish(results);
                        match handle.wait() {
                            WaitOutcome::Done(result) => (generation, result),
                            WaitOutcome::Lead(_) => panic!("leadership transferred twice"),
                        }
                    }
                }
            }));
        }
        let items = batch.collect_window(Duration::from_millis(500));
        assert_eq!(items.len(), 9, "leader + 8 joiners in one batch: {items:?}");
        let distinct: HashSet<_> = items.iter().map(|i| i.distinct.clone()).collect();
        assert_eq!(distinct.len(), 8);
        let cutoff = items.iter().map(|i| i.key.generation).max().unwrap();
        assert!(items
            .iter()
            .all(|i| i.key.incarnation == 7 && i.key.generation <= cutoff));
        let results = items
            .iter()
            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
            .collect();
        batch.finish(results);
        match leader_handle.wait() {
            WaitOutcome::Done(Ok(v)) => {
                assert_eq!(v, format!("done-{}", leader_handle.generation()))
            }
            other => panic!(
                "leader result lost: {}",
                matches!(other, WaitOutcome::Lead(_))
            ),
        }
        for thread in threads {
            let (generation, result) = thread.join().unwrap();
            assert_eq!(result, Ok(format!("done-{generation}")));
        }
    }

    #[test]
    fn rotation_after_cutoff_needs_next_pass() {
        let queue = Queue::new();
        let (batch, _leader) = match queue.enroll("s".into(), 1, "first".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        let items = batch.collect_window(Duration::ZERO);
        assert_eq!(items.len(), 1);
        let cutoff = items[0].key.generation;
        // A second rotation of the same session lands after the cutoff.
        let late = enroll_waiter(&queue, "s");
        assert!(late.generation() > cutoff);
        batch.finish(HashMap::from([(cutoff, Ok("pass-1".to_string()))]));
        // The late waiter was NOT acked by pass 1: it leads pass 2 and
        // is resolved only when pass 2 executes (gated here so the
        // leader thread cannot race ahead of the assertion).
        let (tx, rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let late_thread = thread::spawn(move || loop {
            match late.wait() {
                WaitOutcome::Lead(b) => {
                    tx.send("lead".to_string()).unwrap();
                    gate_rx.recv().unwrap();
                    let items = b.collect_window(Duration::ZERO);
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0].payload, "s");
                    let gen = items[0].key.generation;
                    b.finish(HashMap::from([(gen, Ok("pass-2".to_string()))]));
                }
                WaitOutcome::Done(result) => {
                    tx.send(format!("done:{result:?}")).unwrap();
                    break;
                }
            }
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "lead");
        assert!(
            rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "rotation after the cutoff was acked without its own pass"
        );
        gate_tx.send(()).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "done:Ok(\"pass-2\")"
        );
        late_thread.join().unwrap();
    }

    #[test]
    fn distinct_cap_spills_and_busy_bound_is_explicit() {
        let queue = Queue::new();
        let (batch, _leader) = match queue.enroll("d0".into(), 1, "d0".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        for i in 1..MAX_DISTINCT_PER_BATCH {
            enroll_waiter(&queue, &format!("d{i}"));
        }
        // Batch full: a new distinct key pends; a duplicate still joins.
        enroll_waiter(&queue, "overflow");
        enroll_waiter(&queue, "d0");
        {
            let st = queue.inner.state.lock().unwrap();
            let active = st.active.as_ref().unwrap();
            assert_eq!(distinct_count(&active.items), MAX_DISTINCT_PER_BATCH);
            assert_eq!(active.items.len(), MAX_DISTINCT_PER_BATCH + 1);
            assert_eq!(st.pending.len(), 1);
            assert_eq!(st.unresolved, MAX_DISTINCT_PER_BATCH + 2);
        }
        // Fill to the waiter bound; the next enrollment is busy, not queued.
        let pending_now = {
            let st = queue.inner.state.lock().unwrap();
            st.unresolved
        };
        for i in 0..(MAX_WAITERS - pending_now) {
            enroll_waiter(&queue, &format!("x{i}"));
        }
        match queue.enroll("one-too-many".into(), 1, "x".into()) {
            Err(Busy) => {}
            Ok(_) => panic!("enrollment past MAX_WAITERS must be Busy"),
        }
        drop(batch);
    }

    #[test]
    fn promotion_caps_distinct_and_keeps_fifo_remainder_with_duplicates() {
        let queue = Queue::new();
        let (batch, leader_handle) = match queue.enroll("d0".into(), 1, "d0".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        // d1..d63 join the active batch (64 distinct in total); a
        // duplicate of d0 still joins the full batch.
        for i in 1..MAX_DISTINCT_PER_BATCH {
            enroll_waiter(&queue, &format!("d{i}"));
        }
        let dup_full = enroll_waiter(&queue, "d0");
        // Seventy new distinct keys pend in FIFO order, then a
        // duplicate of p0 and a duplicate of overflow key p65.
        let mut overflow_handles = Vec::new();
        for i in 0..70 {
            overflow_handles.push(enroll_waiter(&queue, &format!("p{i}")));
        }
        let dup_promoted = enroll_waiter(&queue, "p0");
        let dup_overflow = enroll_waiter(&queue, "p65");
        {
            let st = queue.inner.state.lock().unwrap();
            let active = st.active.as_ref().unwrap();
            assert_eq!(distinct_count(&active.items), MAX_DISTINCT_PER_BATCH);
            assert_eq!(active.items.len(), MAX_DISTINCT_PER_BATCH + 1);
            assert_eq!(st.pending.len(), 72);
            assert_eq!(st.unresolved, MAX_DISTINCT_PER_BATCH + 1 + 72);
        }
        // Finish the first batch: promotion must cap the next batch
        // at MAX_DISTINCT_PER_BATCH distinct keys — p0..p63 plus the
        // later duplicate of p0 (which consumes no new distinct
        // slot) — leaving p64..p69 and the p65 duplicate pending FIFO.
        let items = batch.collect_window(Duration::ZERO);
        assert_eq!(items.len(), MAX_DISTINCT_PER_BATCH + 1);
        let results = items
            .iter()
            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
            .collect();
        batch.finish(results);
        {
            let st = queue.inner.state.lock().unwrap();
            let active = st.active.as_ref().expect("promoted batch exists");
            assert!(!active.leader_present);
            assert_eq!(distinct_count(&active.items), MAX_DISTINCT_PER_BATCH);
            assert_eq!(active.items.len(), MAX_DISTINCT_PER_BATCH + 1);
            let payloads: Vec<&str> = active.items.iter().map(|r| r.payload.as_str()).collect();
            assert_eq!(payloads[0], "p0");
            assert_eq!(payloads[63], "p63");
            assert_eq!(payloads[64], "p0", "duplicate of promoted key included");
            let rest: Vec<&str> = st.pending.iter().map(|r| r.payload.as_str()).collect();
            assert_eq!(rest, ["p64", "p65", "p66", "p67", "p68", "p69", "p65"]);
            assert_eq!(st.unresolved, MAX_DISTINCT_PER_BATCH + 1 + 7);
        }
        // The promoted batch leads from its first waiter, executes
        // its capped head, and promotes the FIFO remainder next.
        let batch2 = match overflow_handles[0].wait() {
            WaitOutcome::Lead(b) => b,
            WaitOutcome::Done(_) => panic!("promoted waiter must lead, not be done"),
        };
        let items = batch2.collect_window(Duration::ZERO);
        assert_eq!(items.len(), MAX_DISTINCT_PER_BATCH + 1);
        assert_eq!(
            items
                .iter()
                .map(|i| i.distinct.clone())
                .collect::<HashSet<_>>()
                .len(),
            MAX_DISTINCT_PER_BATCH
        );
        let results = items
            .iter()
            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
            .collect();
        batch2.finish(results);
        assert!(matches!(
            overflow_handles[0].wait(),
            WaitOutcome::Done(Ok(_))
        ));
        assert!(matches!(dup_promoted.wait(), WaitOutcome::Done(Ok(_))));
        // Following batch: the remainder, still FIFO.
        let batch3 = match overflow_handles[64].wait() {
            WaitOutcome::Lead(b) => b,
            WaitOutcome::Done(_) => panic!("remainder waiter must lead, not be done"),
        };
        let items = batch3.collect_window(Duration::ZERO);
        let payloads: Vec<&str> = items.iter().map(|i| i.payload.as_str()).collect();
        assert_eq!(payloads, ["p64", "p65", "p66", "p67", "p68", "p69", "p65"]);
        let results = items
            .iter()
            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
            .collect();
        batch3.finish(results);
        assert!(matches!(
            overflow_handles[64].wait(),
            WaitOutcome::Done(Ok(_))
        ));
        assert!(matches!(dup_overflow.wait(), WaitOutcome::Done(Ok(_))));
        assert!(matches!(dup_full.wait(), WaitOutcome::Done(Ok(_))));
        assert!(matches!(leader_handle.wait(), WaitOutcome::Done(Ok(_))));
    }

    #[test]
    fn dropped_leader_resolves_errors_and_promotes_pending() {
        let queue = Queue::new();
        let (batch, leader_handle) = match queue.enroll("a".into(), 1, "a".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        let dup = enroll_waiter(&queue, "a");
        let items = batch.collect_window(Duration::ZERO);
        assert_eq!(items.len(), 2);
        let pending_b = enroll_waiter(&queue, "b");
        let pending_c = enroll_waiter(&queue, "c");
        // Abandon the batch after collection: no finish call.
        drop(batch);
        // Its waiters resolve as explicit errors, never success and
        // never a wedge.
        for handle in [&leader_handle, &dup] {
            match handle.wait() {
                WaitOutcome::Done(Err(error)) => {
                    assert!(error.contains("abandoned"), "unexpected error: {error}");
                }
                WaitOutcome::Done(Ok(_)) => panic!("abandoned batch must not succeed"),
                WaitOutcome::Lead(_) => panic!("abandoned batch member must not lead"),
            }
        }
        {
            let st = queue.inner.state.lock().unwrap();
            let active = st.active.as_ref().expect("pending promoted on abandon");
            assert!(!active.leader_present);
            assert_eq!(active.items.len(), 2);
            assert_eq!(st.unresolved, 2);
        }
        // A pending waiter claims leadership and completes normally;
        // the abandoned results are not overwritten by this pass.
        let batch2 = match pending_b.wait() {
            WaitOutcome::Lead(b) => b,
            WaitOutcome::Done(_) => panic!("pending waiter must lead after abandonment"),
        };
        let items = batch2.collect_window(Duration::ZERO);
        let payloads: Vec<&str> = items.iter().map(|i| i.payload.as_str()).collect();
        assert_eq!(payloads, ["b", "c"]);
        let results = items
            .iter()
            .map(|i| (i.key.generation, Ok(format!("done-{}", i.key.generation))))
            .collect();
        batch2.finish(results);
        assert!(matches!(pending_b.wait(), WaitOutcome::Done(Ok(_))));
        assert!(matches!(pending_c.wait(), WaitOutcome::Done(Ok(_))));
        // Subsequent normal operation: the queue is idle again, so
        // the next enrollment leads a fresh batch.
        let (batch3, handle3) = match queue.enroll("d".into(), 1, "d".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("idle queue must lead again"),
        };
        let items = batch3.collect_window(Duration::ZERO);
        assert_eq!(items.len(), 1);
        let gen = items[0].key.generation;
        batch3.finish(HashMap::from([(gen, Ok("pass-3".to_string()))]));
        assert!(matches!(handle3.wait(), WaitOutcome::Done(Ok(ref v)) if v == "pass-3"));
    }

    #[test]
    fn panicking_leader_does_not_wedge_queue() {
        let queue = Queue::new();
        let (batch, leader_handle) = match queue.enroll("a".into(), 1, "a".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("first enrollment must lead"),
        };
        let (collected_tx, collected_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let leader_thread = thread::spawn(move || {
            let items = batch.collect_window(Duration::ZERO);
            assert_eq!(items.len(), 1);
            collected_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            panic!("synthetic leader panic");
        });
        collected_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Enrolled after the (doomed) leader's cutoff: pending.
        let pending = enroll_waiter(&queue, "b");
        gate_tx.send(()).unwrap();
        assert!(
            leader_thread.join().is_err(),
            "leader thread must have panicked"
        );
        // The panic unwound through the Batch: its waiter resolves
        // as an error instead of waiting forever.
        match leader_handle.wait() {
            WaitOutcome::Done(Err(error)) => {
                assert!(error.contains("abandoned"), "unexpected error: {error}");
            }
            WaitOutcome::Done(Ok(_)) => panic!("panicked leader must not succeed"),
            WaitOutcome::Lead(_) => panic!("panicked leader must not re-lead"),
        }
        // Pending leadership transferred; the queue works normally.
        let batch2 = match pending.wait() {
            WaitOutcome::Lead(b) => b,
            WaitOutcome::Done(_) => panic!("pending waiter must lead after panic"),
        };
        let items = batch2.collect_window(Duration::ZERO);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].payload, "b");
        let gen = items[0].key.generation;
        batch2.finish(HashMap::from([(gen, Ok("recovered".to_string()))]));
        assert!(matches!(pending.wait(), WaitOutcome::Done(Ok(ref v)) if v == "recovered"));
        let (batch3, handle3) = match queue.enroll("c".into(), 1, "c".into()).unwrap() {
            Enroll::Leader(b) => {
                let h = b.leader_waiter();
                (b, h)
            }
            Enroll::Waiter(_) => panic!("idle queue must lead again"),
        };
        let items = batch3.collect_window(Duration::ZERO);
        let gen = items[0].key.generation;
        batch3.finish(HashMap::from([(gen, Ok("pass-3".to_string()))]));
        assert!(matches!(handle3.wait(), WaitOutcome::Done(Ok(ref v)) if v == "pass-3"));
    }
}
