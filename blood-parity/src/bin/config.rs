use amber_core::state::{Config, MemoryConfig, PressureConfig, StateStore};
use serde::Serialize;
use std::fmt::Write as _;
use std::path::PathBuf;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
    fn chance(&mut self, pct: usize) -> bool { self.below(100) < pct }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str { xs[self.below(xs.len())] }
}

const INTS: &[&str] = &["0","1","2","5","8","9","10","25","30","31","59","60","61","90","255","256","300","511","512","513","2048","4096","8192","-1","-0","+5","+0","007","00","1_000","1__0","0x10","0xffff_ffff","0o7","0b101","-0x1","9223372036854775807","9223372036854775808","-9223372036854775808","-9223372036854775809","18446744073709551615","99999999999999999999"];
const FLOATS: &[&str] = &["1.5","12.5","8.0","25.0","0.0","-0.0","+0.0","-1.5","100.0","100.5","150.0","1e2","1E-3","1e+3","nan","+nan","-nan","inf","+inf","-inf","1e400","-1e400","1.8e308","1.7976931348623157e308","1e-400","5e-324","1.25e-300","5e-7","0.0000001234","99.99999999999999","1e16","1e15","3.",".5","1_0.5","1._5","01.5","6.02e23","33.333333333333336","2.5e-10","1_000.000_1e1_0","1e999999999999"];
const STRS: &[&str] = &[r#""""#, "''", r#""8G""#, r#""yes""#, r#""/usr/bin/claude""#, r#"'C:\bin\x'"#, r#""a\"b""#, r#""a'b""#, r#"'a"b'"#, r#""a\\b""#, r#""a\nb""#, r#""a\tb""#, r#""a	b""#, r#""a\u0001b""#, r#""\u007f""#, r#""\b\f\r""#, r#""é☃𝄞""#, "\"\"\"x\ny\"\"\"", "\"\"\"\nx\"\"\"", "'''x''y'''", "'''\nline\n'''", r#""\"\"\"'''""#, r#""a\"\"b""#, r#""x\\n'y""#, r#""'''\"""#, r#""\"\"\"\"\"""#, r#""''""#, r#""\\\"""#, r#""q\"\nz""#, r#""''\n\"\"""#, r#""\t'\n""#, r#""\x41""#, r#""\e""#, r#""\q""#, "\"unterminated", r#""\uD800""#, r#""\U00110000""#, r#""\U0001F600""#, r#"" lead and trail ""#, "\"\u{85}\u{a0}\u{2028}\"", "\"\u{feff}\""];
const BOOLS: &[&str] = &["true","false","True","FALSE","tru"];
const DATES: &[&str] = &["1979-05-27","1979-05-27T07:32:00Z","1979-05-27t07:32:00z","1979-05-27 07:32:00","1979-05-27T07:32:00.5000+00:00","1979-05-27T00:32:00.999999999999-07:00","1979-05-27T00:32:00-00:00","1979-05-27T00:32:00+23:59","1979-05-27T00:32:00+24:00","1979-05-27T00:32:00+25:00","07:32:00","07:32:00.000","23:59:60","24:00:00","07:32","1979-05-27T07:32","1979-02-29","1980-02-29","1900-02-29","2000-13-01","0000-01-01","07:32:00.000000001","07:32:00.0000000001","1979-05-27T07:32:00.120Z","07:32:00Z","1979-05-27+01:00"];

fn value(r: &mut Rng, depth: usize) -> String {
    match r.below(if depth > 2 { 5 } else { 7 }) {
        0 => r.pick(INTS).into(),
        1 => r.pick(FLOATS).into(),
        2 => r.pick(STRS).into(),
        3 => r.pick(BOOLS).into(),
        4 => r.pick(DATES).into(),
        5 => {
            let n = r.below(6);
            let items: Vec<String> = (0..n).map(|_| value(r, depth + 1)).collect();
            let sep = r.pick(&[", ", ",", " ,\n", ", # c\n  "]);
            format!("[{}{}]", items.join(sep), if r.chance(10) { "," } else { "" })
        }
        _ => {
            let n = r.below(4);
            let items: Vec<String> = (0..n)
                .map(|_| {
                    let k = r.pick(&["a", "b", "zz", "A", "1", "\"q k\"", "'l\"k'", "\"\"", "\"é\"", "\"n\\nl\"", "\"b\\\\s\"", "\"t\\tb\"", "\"it's\"", "\"x'\\\"\"", "x.y", "enabled", "session_high_mb"]);
                    format!("{k}{}{}", r.pick(&[" = ", "="]), value(r, depth + 1))
                })
                .collect();
            let tail = if r.chance(5) { "," } else { "" };
            format!("{{{}{}{tail}}}", if r.chance(30) { " " } else { "" }, items.join(", "))
        }
    }
}

/// A value that mostly fits the key, so that many files load.
fn value_for(r: &mut Rng, key: &str) -> String {
    if r.chance(35) { return value(r, 0); }
    match key {
        "enabled" | "pane_limit" | "emergency_pause" | "history" => r.pick(&["true", "false"]).into(),
        "cpu_some_percent" | "io_full_percent" | "memory_full_percent" => {
            if r.chance(50) { r.pick(FLOATS).into() }
            else if r.chance(50) { r.pick(INTS).into() }
            else {
                let exp = r.below(40) as i32 - 30;
                format!("{}.{}e{}", r.below(100), r.next() % 1_000_000_000_000, exp.min(0))
            }
        }
        k if k.ends_with("_path") => r.pick(STRS).into(),
        _ => r.pick(INTS).into(),
    }
}

const MEMORY: &[&str] = &["enabled","budget_mb","session_high_mb","pane_limit","pane_max_mb","emergency_pause","pause_below_pct","clear_above_pct","history","soft_limit"];
const PRESSURE: &[&str] = &["cpu_some_percent","io_full_percent","memory_full_percent","sustain_seconds","cooldown_seconds","extra"];
const PATHS: &[&str] = &["claude_path","grok_path","codex_path","opencode_path","hermes_path","pi_path","muse_path"];

fn line(r: &mut Rng, out: &mut String, key: &str, v: &str) {
    let indent = r.pick(&["", "", "", "  ", "\t"]);
    let eq = r.pick(&[" = ", " = ", "=", "  =\t"]);
    let tail = r.pick(&["", "", "", " # note", "   ", "#c"]);
    let key = if r.chance(5) { format!("\"{key}\"") } else { key.to_string() };
    writeln!(out, "{indent}{key}{eq}{v}{tail}").unwrap();
}

fn section(r: &mut Rng, out: &mut String, name: &str, keys: &[&str]) {
    let mode = r.below(20);
    let chosen: Vec<&str> = keys.iter().copied().filter(|_| r.chance(40)).collect();
    match mode {
        // inline table
        0 => {
            let items: Vec<String> = chosen.iter().map(|k| format!("{k} = {}", value_for(r, k))).collect();
            let s = format!("{name} = {{ {} }}\n", items.join(", "));
            out.insert_str(0, &s);
        }
        // positional array
        1 => {
            let n = r.below(keys.len() + 2);
            let items: Vec<String> = (0..n).map(|i| value_for(r, keys.get(i).copied().unwrap_or("extra"))).collect();
            let s = format!("{name} = [{}]\n", items.join(", "));
            out.insert_str(0, &s);
        }
        // dotted keys at the root
        2 => {
            for k in chosen {
                let v = value_for(r, k);
                let s = format!("{name}.{k} = {v}\n");
                out.insert_str(0, &s);
            }
        }
        // a scalar or odd value instead of a table
        3 => {
            let v = value(r, 0);
            out.insert_str(0, &format!("{name} = {v}\n"));
        }
        4 => {
            writeln!(out, "[[{name}]]").unwrap();
            for k in chosen { let v = value_for(r, k); line(r, out, k, &v); }
        }
        _ => {
            out.push_str(r.pick(&["", "\n"]));
            writeln!(out, "{}", r.pick(&[&format!("[{name}]"), &format!("[ {name} ]"), &format!("[{name}] # t"), &format!("[\"{name}\"]")])).unwrap();
            for k in chosen {
                let v = value_for(r, k);
                line(r, out, k, &v);
            }
            if r.chance(5) {
                writeln!(out, "[{name}.{}]\nx = 1", r.pick(keys)).unwrap();
            }
        }
    }
}

fn config_text(r: &mut Rng) -> String {
    let mut root = String::new();
    for k in PATHS {
        if r.chance(12) { let v = value_for(r, k); line(r, &mut root, k, &v); }
    }
    for (k, d) in [("snapshot_interval_secs", "10"), ("scrollback_bytes", "2097152")] {
        if r.chance(96) {
            let v = if r.chance(90) { d.to_string() } else { value_for(r, k) };
            line(r, &mut root, k, &v);
        }
    }
    if r.chance(8) { let v = value(r, 0); line(r, &mut root, "unknown_key", &v); }
    if r.chance(2) { line(r, &mut root, "snapshot_interval_secs", "10"); }
    let mut tables = String::new();
    // Sections written as root keys go in front of the root keys.
    let mut body = String::new();
    if r.chance(75) { section(r, &mut body, "memory", MEMORY); }
    if r.chance(50) { section(r, &mut body, "pressure", PRESSURE); }
    if r.chance(5) { writeln!(tables, "[other]\nk = {}", value(r, 0)).unwrap(); }
    // Root assignments must precede the first header.
    let (front, rest) = match body.find(|c| c == '[') {
        Some(_) => {
            let mut front = String::new();
            let mut rest = String::new();
            let mut in_tables = false;
            for l in body.split_inclusive('\n') {
                if l.trim_start().starts_with('[') { in_tables = true; }
                if in_tables { rest.push_str(l) } else { front.push_str(l) }
            }
            (front, rest)
        }
        None => (body, String::new()),
    };
    let mut text = format!("{root}{front}{rest}{tables}");
    if r.chance(10) { text = text.replace('\n', "\r\n"); }
    if r.chance(3) { text = format!("\u{feff}{text}"); }
    if r.chance(3) { text = text.trim_end().to_string(); }
    // Damage a few characters.
    if r.chance(9) {
        let mut chars: Vec<char> = text.chars().collect();
        for _ in 0..1 + r.below(3) {
            if chars.is_empty() { break; }
            let at = r.below(chars.len());
            let c = *[',', '.', '"', '\'', '[', ']', '{', '}', '=', '#', '\n', '\r', '\t', ' ', '_', '-', '+', 'a', '0', '\u{1}', '\u{7f}', '\u{0}', '\u{a0}', 'é', '\\', ':'].get(r.below(26)).unwrap();
            match r.below(3) { 0 => { chars.remove(at); } 1 => chars.insert(at, c), _ => chars[at] = c }
        }
        text = chars.into_iter().collect();
    }
    text
}

/// Warnings spell the written value back, so exercise that with any type.
fn display_text(r: &mut Rng) -> String {
    let mut text = String::from("snapshot_interval_secs = 10\nscrollback_bytes = 2048\n[memory]\n");
    for k in &["pane_limit", "pane_max_mb", "emergency_pause", "pause_below_pct", "clear_above_pct", "history"] {
        if r.chance(50) { let v = value(r, 0); writeln!(text, "{k} = {v}").unwrap(); }
    }
    text
}

#[derive(Serialize)]
struct Dump {
    claude_path: Option<PathBuf>, grok_path: Option<PathBuf>, codex_path: Option<PathBuf>,
    opencode_path: Option<PathBuf>, hermes_path: Option<PathBuf>, pi_path: Option<PathBuf>, muse_path: Option<PathBuf>,
    snapshot_interval_secs: u64, scrollback_bytes: usize, memory: Mem, pressure: PressureConfig,
}
#[derive(Serialize)]
struct Mem {
    enabled: bool, budget_mb: Option<u64>, session_high_mb: u64, pane_limit: bool, pane_max_mb: Option<u64>,
    emergency_pause: bool, pause_below_pct: u8, clear_above_pct: u8, history: bool,
}
fn mem(m: &MemoryConfig) -> Mem {
    Mem { enabled: m.enabled, budget_mb: m.budget_mb, session_high_mb: m.session_high_mb, pane_limit: m.pane_limit, pane_max_mb: m.pane_max_mb, emergency_pause: m.emergency_pause, pause_below_pct: m.pause_below_pct, clear_above_pct: m.clear_above_pct, history: m.history }
}
fn dump(c: &Config) -> String {
    let c = c.clone();
    serde_json::to_string(&Dump { claude_path: c.claude_path, grok_path: c.grok_path, codex_path: c.codex_path, opencode_path: c.opencode_path, hermes_path: c.hermes_path, pi_path: c.pi_path, muse_path: c.muse_path, snapshot_interval_secs: c.snapshot_interval_secs, scrollback_bytes: c.scrollback_bytes, memory: mem(&c.memory), pressure: c.pressure }).unwrap()
}

#[derive(Serialize)]
struct Case {
    text: String,
    ok: bool,
    config: String,
    normalized: String,
    warned: bool,
    rendered: String,
    unusable: Vec<String>,
    soft: bool,
}

#[derive(Serialize)]
struct Render {
    strings: Vec<Option<String>>,
    numbers: Vec<u64>,
    bools: Vec<bool>,
    floats: Vec<String>,
    ok: bool,
    rendered: String,
    normalized: String,
    budgets: Vec<Option<u64>>,
}

fn read_case(store: &StateStore, path: &std::path::Path, text: String) -> Case {
    std::fs::write(path, &text).unwrap();
    let mut case = Case { text, ok: false, config: String::new(), normalized: String::new(), warned: false, rendered: String::new(), unusable: store.unusable_memory_settings(), soft: store.sets_unused_soft_limit() };
    let plain = store.load_config();
    match store.load_config_with_diagnostics() {
        Ok((config, warned)) => {
            assert!(plain.is_ok());
            case.ok = true;
            case.warned = warned;
            case.config = dump(&config);
            case.normalized = serde_json::to_string(&mem(&config.memory.normalized())).unwrap();
            store.save_config(&config).unwrap();
            case.rendered = std::fs::read_to_string(path).unwrap();
        }
        Err(_) => assert!(plain.is_err()),
    }
    case
}

fn odd_string(r: &mut Rng) -> String {
    let n = r.below(9);
    (0..n).map(|_| *['a', ' ', '"', '\'', '\\', '\n', '\r', '\t', '\u{0}', '\u{1}', '\u{8}', '\u{c}', '\u{1f}', '\u{7f}', '\u{85}', 'é', '☃', '𝄞', '/', '"', '\'', '=', '#', '\u{feff}'].get(r.below(24)).unwrap()).collect()
}

fn odd_float(r: &mut Rng) -> f64 {
    match r.below(6) {
        0 => f64::from_bits(r.next()),
        1 => (r.next() % 100_000) as f64 / 1000.0,
        2 => f64::from_bits(r.next() % 100_000),
        3 => *[0.0, -0.0, 100.0, 1e16, 1e15, 1e21, 1e-7, 1e300, -1e300, f64::MAX, f64::MIN_POSITIVE, 5e-324, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, 25.0, 0.1].get(r.below(18)).unwrap(),
        4 => (r.next() % 1000) as f64 * 10f64.powi(r.below(60) as i32 - 30),
        _ => r.below(100) as f64,
    }
}

fn odd_u64(r: &mut Rng) -> u64 {
    match r.below(5) {
        0 => r.next(),
        1 => i64::MAX as u64 + r.below(3) as u64 - 1,
        2 => 4096,
        3 => r.below(70) as u64,
        _ => r.below(100_000) as u64,
    }
}

fn render_case(r: &mut Rng, store: &StateStore, path: &std::path::Path) -> Render {
    let strings: Vec<Option<String>> = (0..7).map(|_| if r.chance(40) { Some(odd_string(r)) } else { None }).collect();
    // interval, scrollback, budget?, session_high, pane_max?, pause, clear, sustain, cooldown
    let mut numbers: Vec<u64> = (0..9).map(|_| if r.chance(70) { r.below(100_000) as u64 } else { odd_u64(r) }).collect();
    numbers[5] = if r.chance(80) { r.below(70) as u64 } else { r.below(256) as u64 };
    numbers[6] = if r.chance(80) { r.below(70) as u64 } else { r.below(256) as u64 };
    // budget set?, pane_max set?, enabled, pane_limit, emergency, history
    let bools: Vec<bool> = (0..6).map(|_| r.chance(50)).collect();
    let floats: Vec<f64> = (0..3).map(|_| odd_float(r)).collect();
    let p = |i: usize| strings[i].clone().map(PathBuf::from);
    let config = Config {
        claude_path: p(0), grok_path: p(1), codex_path: p(2), opencode_path: p(3), hermes_path: p(4), pi_path: p(5), muse_path: p(6),
        snapshot_interval_secs: numbers[0], scrollback_bytes: numbers[1] as usize,
        memory: MemoryConfig { enabled: bools[2], budget_mb: bools[0].then_some(numbers[2]), session_high_mb: numbers[3], pane_limit: bools[3], pane_max_mb: bools[1].then_some(numbers[4]), emergency_pause: bools[4], pause_below_pct: numbers[5] as u8, clear_above_pct: numbers[6] as u8, history: bools[5] },
        pressure: PressureConfig { cpu_some_percent: floats[0], io_full_percent: floats[1], memory_full_percent: floats[2], sustain_seconds: numbers[7], cooldown_seconds: numbers[8] },
    };
    let _ = std::fs::remove_file(path);
    let ok = store.save_config(&config).is_ok();
    let rendered = if ok { std::fs::read_to_string(path).unwrap() } else { String::new() };
    let m = &config.memory;
    let budgets = vec![
        m.budget_kb(None, None), m.budget_kb(Some(numbers[0]), None), m.budget_kb(None, Some(numbers[1])),
        m.budget_kb(Some(numbers[7]), Some(numbers[8])), m.budget_kb(Some(u64::MAX), Some(u64::MAX)),
    ];
    Render { normalized: serde_json::to_string(&mem(&m.normalized())).unwrap(), strings, numbers, bools, floats: floats.iter().map(|f| format!("{f:e}")).collect(), ok, rendered, budgets }
}

#[derive(Serialize)]
struct All {
    reads: Vec<Case>,
    renders: Vec<Render>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args[1] == "git" {
        git(&args[2]);
        return;
    }
    let seed: u64 = args[1].parse().unwrap();
    let n: usize = args[2].parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let store = StateStore::new(dir.path());
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let mut reads = Vec::new();
    for i in 0..n {
        let text = if i % 4 == 3 { display_text(&mut r) } else { config_text(&mut r) };
        reads.push(read_case(&store, &path, text));
    }
    // Hand-made shapes that random text rarely hits.
    let base = "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n";
    let mut extra: Vec<String> = vec![
        String::new(), "\n".into(), "\u{feff}".into(), format!("\u{feff}\u{feff}{base}"), base.replace('\n', "\r"),
        format!("{base}memory = [true, 1, 2]"), format!("{base}memory = [true, 1]"), format!("{base}pressure = [1, 2, 3, 4, 5, 6]"),
        format!("{base}memory = 1979-05-27"), format!("{base}pressure = 1979-05-27"), format!("{base}[memory]\n[memory]\n"),
        format!("{base}[memory]\nx=1\n[memory.x]\n"), format!("{base}memory={{}}\n[memory.y]\n"),
        format!("{base}a.b.c = 1\n[a]\n"), format!("{base}[a.b]\n[a]\nb.c=1\n"),
    ];
    for depth in [1usize, 10, 60, 63, 90, 1000, 100_000] {
        extra.push(format!("{base}x = {}1{}", "[".repeat(depth), "]".repeat(depth)));
        extra.push(format!("{base}x = {}", "[".repeat(depth)));
        extra.push(format!("{base}x = {}1{}", "{a=".repeat(depth), "}".repeat(depth)));
        extra.push(format!("{base}{}a = 1", "a.".repeat(depth)));
        extra.push(format!("{base}[{}a]", "a.".repeat(depth)));
    }
    for s in FLOATS.iter().chain(INTS).chain(STRS).chain(BOOLS).chain(DATES) {
        extra.push(format!("{base}x = {s}"));
        extra.push(format!("{base}[memory]\npane_max_mb = {s}\npause_below_pct = {s}\n"));
        extra.push(format!("{base}[memory]\nhistory = [{s}]\npane_limit = {{ k = {s} }}\n"));
    }
    for t in extra { reads.push(read_case(&store, &path, t)); }
    let renders = (0..n).map(|_| render_case(&mut r, &store, &path)).collect();
    println!("{}", serde_json::to_string(&All { reads, renders }).unwrap());
}

fn git(root: &str) {
    use amber_core::git::{branch_of, head_path, parse_head};
    let mut paths: Vec<String> = Vec::new();
    let names = ["plain","plain/deep/er","linked","linked/sub","detached","linked-detached","unborn","sp ace é","super","super/mod","packed","bare.git","relative","viasym","symrepo","symrepo/deep","outside","broken","dangling","plain/nested-broken","noread","uni","badutf","missing","plain/a","plain/.git","plain/.git/refs"];
    for n in names {
        paths.push(format!("{root}/{n}"));
        paths.push(format!("{root}/{n}/"));
    }
    paths.push("/".into());
    paths.push("".into());
    paths.push("relative/missing".into());
    paths.push(format!("{root}//plain//deep/./er/."));
    paths.push(format!("{root}/linked/sub/.."));
    let dirs: Vec<_> = paths.into_iter().map(|p| {
        let path = std::path::Path::new(&p);
        let head = head_path(path).map(|h| h.to_str().unwrap().to_string());
        let branch = branch_of(path);
        serde_json::json!({"path": p, "head": head, "branch": branch})
    }).collect();
    let mut r = Rng(12345);
    let atoms = ["ref:", "ref: ", "refs/heads/", "refs/", "heads/", "main", "/", " ", "\n", "\r", "\t", "\u{b}", "\u{c}", "\u{a0}", "\u{85}", "\u{2003}", "\u{feff}", "\u{200b}", "é", "a", "f", "0", "9", "g", "A", "F", "3ff2d2d0e1c4a5b697f8d2c1a0b9e8d7c6f5a4b3", "3ff2d2d0e1", "\u{1c}", "\u{0}"];
    let heads: Vec<_> = (0..4000).map(|_| {
        let n = r.below(6);
        let mut s: String = (0..n).map(|_| r.pick(&atoms)).collect();
        if r.chance(10) { s = (0..38 + r.below(5)).map(|_| r.pick(&["a","B","0","7","é","g"," "])).collect(); }
        if r.chance(10) { s = format!("{}{}{}", r.pick(&atoms), "0123456789abcdefABCDEF0123456789abcdef01", r.pick(&atoms)); }
        let branch = parse_head(&s);
        serde_json::json!({"text": s, "branch": branch})
    }).collect();
    println!("{}", serde_json::json!({"dirs": dirs, "heads": heads}));
}
