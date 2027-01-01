"""Compare what both builds made of each generated control message.

Only the input differences listed in blood/core/PORTED.md may occur; anything
else is printed and fails the run.
"""
import collections
import json
import re
import sys

pre = sys.argv[1]
cases = open(pre + ".json").read().split("\n")[:-1]
rust = open(pre + ".rust").read().split("\n")[:-1]
blood = open(pre + ".blood").read().split("\n")[:-1]
assert len(cases) == len(rust) == len(blood) > 0, (len(cases), len(rust), len(blood))


def body(line):
    return json.loads(bytes.fromhex(line.split(" ")[1])[5:])


def same_but_rounding(a, b):
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return list(a) == list(b) and all(same_but_rounding(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(map(same_but_rounding, a, b))
    if isinstance(a, float):
        return abs(a - b) <= abs(a) * 1e-15
    return a == b


def shapes(given, read):
    """The shapes only serde accepts, by comparing the input with what Rust read."""
    if isinstance(given, list) and isinstance(read, dict):
        yield "array for a struct"
    elif isinstance(given, dict) and isinstance(read, str) and given == {read: None}:
        yield "null for a unit variant"
    elif isinstance(given, dict) and isinstance(read, dict):
        for k in read:
            if k in given:
                yield from shapes(given[k], read[k])
    elif isinstance(given, list) and isinstance(read, list):
        for a, b in zip(given, read):
            yield from shapes(a, b)


def reason(text, r, b):
    if r[0] == "A" and b[0] == "A" and r.split(" ")[2:] == b.split(" ")[2:]:
        if same_but_rounding(body(r), body(b)):
            return "float rounding"
    if r[0] == "A" and b[0] in "RS":
        return next(shapes(json.loads(text), body(r)), None)
    if r[0] in "RS" and b[0] == "A" and re.search(r"[:\[,]\s*-0\s*[,}\]]", text):
        return "-0 for an integer"
    return None


known = collections.Counter()
unknown = []
for case, r, b in zip(cases, rust, blood):
    if r != b:
        text = bytes.fromhex(case).decode("utf-8", "replace")
        why = reason(text, r, b)
        if why:
            known[why] += 1
        else:
            unknown.append((text, r, b))
print(f"wire: {len(cases)} messages, known differences {dict(known)}, unexplained {len(unknown)}")
for text, r, b in unknown[:10]:
    print("  in   :", text[:300], "\n  rust :", r[:300], "\n  blood:", b[:300])
sys.exit(bool(unknown))
