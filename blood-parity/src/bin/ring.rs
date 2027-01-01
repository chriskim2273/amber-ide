use amber_core::modes::TerminalModes;
use amber_core::ring::{HistoryStamp, Ring};

struct Gen(u64);
impl Gen {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 { self.next() % n }
}

fn fnv(b: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &c in b { h = (h ^ c as u64).wrapping_mul(0x100000001b3); }
    h
}

fn bytes(g: &mut Gen, n: u64) -> Vec<u8> {
    let mut x = g.next() | 1;
    let mut v = Vec::with_capacity(n as usize);
    for _ in 0..n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = (x >> 24) as u8;
        v.push(if b < 16 { b'\n' } else { b });
    }
    v
}

const CAPS: [u64; 12] = [0, 1, 2, 7, 8, 61, 4096, 5000, 8192, 8193, 100_000, 2_097_152];

fn push_len(g: &mut Gen, cap: u64) -> u64 {
    match g.below(10) {
        0 => 0,
        1 => cap,
        2 => cap + 1,
        3 => g.below(cap.saturating_mul(3) + 1),
        4 => g.below(cap + 1),
        _ => g.below(cap / 7 + 20),
    }
}

fn ring_run(seed: u64, episodes: u64) {
    let mut g = Gen(seed);
    for e in 0..episodes {
        let cap = if e % 20 == 19 { CAPS[11] } else { CAPS[g.below(11) as usize] };
        let steps = if cap > 100_000 { 30 } else { 60 };
        let mut r = Ring::new(cap as usize);
        let mut saved: Option<HistoryStamp> = None;
        println!("E {e} {cap}");
        for s in 0..steps {
            let op = g.below(10);
            let (len, h) = match op {
                0..=4 => {
                    let n = push_len(&mut g, cap);
                    let d = bytes(&mut g, n);
                    r.push(&d);
                    let snap = r.snapshot();
                    (snap.len() as u64, fnv(&snap))
                }
                5 => {
                    let pick = g.below(5);
                    let n = match pick { 0 => 0, 1 => r.len() as u64, 2 => r.len() as u64 + 1, _ => g.below(r.len() as u64 + 2) };
                    let t = r.tail(n as usize);
                    (t.len() as u64, fnv(&t))
                }
                6 | 7 => {
                    let w = r.written();
                    let l = r.len() as u64;
                    let off = match g.below(6) {
                        0 => w,
                        1 => w + 1,
                        2 => w - l,
                        3 => (w - l).saturating_sub(1),
                        4 => g.below(w + 2),
                        _ => w - g.below(l + 1),
                    };
                    match r.since(off) {
                        Some(t) => (t.len() as u64, fnv(&t)),
                        None => (u64::MAX, 0),
                    }
                }
                8 => match r.capture_history(if g.below(2) == 0 { saved } else { None }) {
                    Some((st, b)) => {
                        saved = Some(st);
                        (st.written, fnv(&b))
                    }
                    None => (u64::MAX, 1),
                },
                _ => {
                    if g.below(3) == 0 {
                        let n = push_len(&mut g, cap);
                        let d = bytes(&mut g, n);
                        r = Ring::from_bytes(cap as usize, &d);
                        saved = None;
                    }
                    let snap = r.snapshot();
                    (snap.len() as u64, fnv(&snap))
                }
            };
            // Under 1 KiB the Blood allocator rounds up to a size class.
            let alloc = if cap >= 4096 { r.allocated() as u64 } else { 0 };
            println!("R {s} {op} {} {} {} {alloc} {len} {h}", r.len(), r.written(), r.is_empty());
        }
    }
}

const FRAGS: [&str; 40] = [
    "\x1b", "\x1b[", "\x1b[?", "[", "?", ";", "h", "l", "0", "1", "25", "47", "1000", "1002", "1003",
    "1004", "1006", "1015", "1016", "1047", "1049", "2004", "7", "0025", "65535", "65536", "66585",
    "99999999999999999999", "4294968321", ";;", "\x1b[?25l", "\x1b[?25h", "\x1b[?1049h", "\x1b[?1049l",
    "text ", "\x1b[38;2;1;2;3m", "\x1b]0;t\x07", "1111111111111111", "\x1b[?1000;1002;1003;1004;1006h", "~",
];

fn modes_run(seed: u64, steps: u64) {
    let mut g = Gen(seed);
    let mut m = TerminalModes::new();
    for s in 0..steps {
        let mut d: Vec<u8> = Vec::new();
        for _ in 0..g.below(12) + 1 {
            match g.below(12) {
                0 => {
                    let n = g.below(5);
                    d.extend_from_slice(&bytes(&mut g, n));
                }
                1 | 2 | 3 => {
                    d.extend_from_slice(b"\x1b[?");
                    let bound = if g.below(8) == 0 { 30 } else { 4 };
                    for _ in 0..g.below(bound) {
                        d.extend_from_slice(FRAGS[(9 + g.below(20)) as usize].as_bytes());
                        d.push(b';');
                    }
                    d.extend_from_slice(FRAGS[(9 + g.below(20)) as usize].as_bytes());
                    d.push(if g.below(3) == 0 { b'l' } else { b'h' });
                }
                _ => d.extend_from_slice(FRAGS[g.below(40) as usize].as_bytes()),
            }
        }
        if g.below(4) == 0 {
            d.extend_from_slice(b"\x1b[?47;1047;1049l");
        }
        // Feed in random pieces: the split must not matter.
        let mut at = 0;
        while at < d.len() {
            let n = (g.below(7) as usize + 1).min(d.len() - at);
            m.feed(&d[at..at + n]);
            at += n;
        }
        let p = m.replay_preamble();
        println!(
            "M {s} {} {} {} {} {} {}",
            m.alt_screen(), m.mouse_tracking(), m.bracketed_paste(), m.cursor_hidden(), p.len(), fnv(&p)
        );
    }
}

fn main() {
    for seed in [1u64, 0x9e3779b97f4a7c15, 12345] {
        ring_run(seed, 40);
        modes_run(seed, 4000);
    }
}
