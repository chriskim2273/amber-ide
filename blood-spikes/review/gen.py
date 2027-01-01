import sys, os
nmod, out = int(sys.argv[1]), sys.argv[2]
os.makedirs(out, exist_ok=True)
calls = []
for m in range(nmod):
    b = ["namespace big", "", "@derive(std.Json)", f"pub struct Rec{m} {{ pub id: u64, pub name: str, pub tags: Vec<str> }}", "",
         "@derive(Copy)", f"pub enum Kind{m} {{", "    A,", "    B { n: u64 },", "    C,", "}", ""]
    for f in range(8):
        b += [f"pub fn work{m}_{f}(seed: u64) -> u64 {{",
              "    let v: Vec<u64> = []",
              "    let s: str = \"\"",
              "    for i in 0..(seed % 16) {",
              f"        v.push(i * {f+3} + seed)",
              "        s.push(\"x$i\")",
              "    }",
              f"    let k: Kind{m} = if v.len() > 3 {{ .B {{ n: v.len() }} }} else {{ .A }}",
              "    let total: u64 = match k {",
              "        .A => 1,",
              "        .B { n } => n,",
              "        .C => 3,",
              "    }",
              f"    let r = Rec{m} {{ id: total, name: s.clone(), tags: [s.clone()] }}",
              f"    let text = std.json.encode(r)",
              "    total + text.len()",
              "}", ""]
        calls.append(f"work{m}_{f}")
    open(f"{out}/m{m}.blood", "w").write("\n".join(b) + "\n")
main = ["namespace big", ""]
chunks = [calls[i:i+50] for i in range(0, len(calls), 50)]
for c, ch in enumerate(chunks):
    main += [f"fn drive{c}(x: u64) -> u64 {{", "    let acc: u64 = x"] + [f"    acc += {n}(acc % 97)" for n in ch] + ["    acc % 1000003", "}", ""]
main += ["pub fn main() -> u8 needs { std.sys.Stdio } {", "    let a: u64 = 1"] + [f"    a = drive{c}(a)" for c in range(len(chunks))] + ["    std.sys.Stdio.eprintln(\"$a\")", "    0", "}"]
open(f"{out}/main.blood", "w").write("\n".join(main) + "\n")
open(f"{out}/package.blood", "w").write('Package {\n    name: "big"\n    version: "0.1.0"\n    entry: "big.main"\n    toolchain: "0.0.29"\n}\n')
