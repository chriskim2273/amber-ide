import json, random, struct, sys

fx = sys.argv[1]
seed = int(sys.argv[2]); count = int(sys.argv[3]); out = sys.argv[4]
R = random.Random(seed)
import os
NOARR = bool(os.environ.get('NOARR'))
index = json.load(open(fx + "/proto/index.json"))
T = [json.loads(e["json"]) for e in index if e["kind"] == "control"]
PI = json.load(open(fx + "/proto/pi_validation.json"))

def walk(v, path=()):
    yield path, v
    if isinstance(v, dict):
        for k, x in v.items():
            yield from walk(x, path + (k,))
    elif isinstance(v, list):
        for i, x in enumerate(v):
            yield from walk(x, path + (i,))

class Raw:
    def __init__(self, s): self.s = s
class Dup:
    def __init__(self, pairs): self.pairs = pairs

def dump(v):
    if isinstance(v, Raw): return v.s
    if isinstance(v, Dup): v = v.pairs; return "{" + ",".join(dump(k) + ":" + dump(x) for k, x in v) + "}"
    if isinstance(v, dict): return "{" + ",".join(dump(k) + ":" + dump(x) for k, x in v.items()) + "}"
    if isinstance(v, list): return "[" + ",".join(map(dump, v)) + "]"
    if isinstance(v, str):
        s = json.dumps(v, ensure_ascii=R.random() < 0.3)
        return s
    return json.dumps(v)

NUM = ["0","-0","1","-1","255","256","65535","65536","-32768","2147483647","2147483648","-2147483648","-2147483649",
 "4294967295","4294967296","9007199254740993","9223372036854775807","9223372036854775808","-9223372036854775808","-9223372036854775809",
 "18446744073709551615","18446744073709551616","99999999999999999999999999","1.0","1.5","-0.0","1e0","1e2","1E+2","1e-2","0e5","1e308","1e309","-1e400","1e-400","0e999999999999","1e999999999999","0.1e-999999999999",
 "00","01","+1","1.",".5","1e","-","NaN","Infinity","0x1","1_0","1"+"0"*400, "0."+"0"*400+"1", "1"+"0"*310+"e-300", "100000000000000000000e-20", "5.0e1", "123456789.123456789", "0.5", "100.0", "33.3"]
STR = ['""','"x"','"0"','"+5"','"-1"','" 1"','"1 "','"18446744073709551615"','"18446744073709551616"','"007"','"+"','"\\u0000"','"\\ud800"','"\\udc00"','"\\ud83d\\ude00"','"\\ud800x"','"\\ud800\\u0041"','"\\uD800\\uD800"','"\\x41"','"\\/"','"a\tb"','"\\u12"','"é"','"\\u00e9"','"Now"','"now"','"kill"','"stop"','"continue"','"normal"','"job-killed"','"Snapshot"','"Abort"','"requestId"', '"\u2028"','"\u007f"', '"\u0085"']
OTHER = ["null","true","false","[]","{}","[1]","[\"a\"]",'{"a":1}','[null]','{"":null}','tru','nul','undefined','{"a":1,}','[1,]',"{'a':1}", "/*x*/1"]

def rand_value():
    p = R.random()
    if p < 0.4: return Raw(R.choice(NUM))
    if p < 0.75: return Raw(R.choice(STR))
    return Raw(R.choice(OTHER))

def nest(n, kind):
    if kind == 0: return Raw("[" * n + "]" * n)
    if kind == 1: return Raw('{"a":' * n + "1" + "}" * n)
    return Raw("[" * n)

def set_path(v, path, new):
    if not path: return new
    v = dict(v) if isinstance(v, dict) else list(v)
    v[path[0]] = set_path(v[path[0]], path[1:], new)
    return v

def to_dup(v, k, extra, front):
    pairs = list(v.items())
    pair = (k, extra)
    pairs = [pair] + pairs if front else pairs + [pair]
    return Dup(pairs)

PICMD = [c["command"] for c in PI.get("commands", [])] if isinstance(PI, dict) else []

def mutate(v):
    nodes = list(walk(v))
    m = R.randrange(14)
    if NOARR and m == 10: m = 9
    path, node = R.choice(nodes)
    if m == 0:
        return set_path(v, path, rand_value())
    if m == 1:
        nums = [(p, n) for p, n in nodes if isinstance(n, (int, float)) and not isinstance(n, bool)]
        if nums:
            p, _ = R.choice(nums); return set_path(v, p, Raw(R.choice(NUM)))
        return set_path(v, path, rand_value())
    if m == 2:
        strs = [(p, n) for p, n in nodes if isinstance(n, str)]
        if strs:
            p, _ = R.choice(strs); return set_path(v, p, Raw(R.choice(STR)))
        return set_path(v, path, rand_value())
    dicts = [(p, n) for p, n in nodes if isinstance(n, dict) and n]
    if not dicts:
        if isinstance(v, str):
            return R.choice([Dup([(v, None)]), Dup([(v, {})]), Dup([(v, [])]), Dup([(v, None), (v, None)]), Dup([(v, {"a": 1})]), v + "x", Dup([(v, Raw("1"))]), Dup([])])
        return rand_value()
    p, d = R.choice(dicts)
    k = R.choice(list(d))
    if m == 3:
        new = {a: b for a, b in d.items() if a != k}
    elif m == 4:
        new = to_dup(d, k, rand_value(), R.random() < 0.5)
    elif m == 5:
        new = to_dup(d, k, d[k], R.random() < 0.5)
    elif m == 6:
        new = dict(d); new[R.choice(["zz", "", "Name", "name ", "é", "a\x00"])] = R.choice([rand_value(), nest(R.choice([1, 60, 120, 124, 125, 126, 127, 128, 200]), R.randrange(2))])
    elif m == 7:
        new = dict(d); new[k] = None
    elif m == 8:
        new = {(a + "_" if a == k else a): b for a, b in d.items()}
    elif m == 9:
        items = list(d.items()); R.shuffle(items); new = dict(items)
    elif m == 10:
        new = list(d.values())   # array in place of struct
    elif m == 11:
        new = dict(d); new[k] = nest(R.choice([1, 100, 123, 124, 125, 126, 127, 128, 129, 2000]), R.randrange(3))
    elif m == 12:
        new = dict(d); new[k] = d[k] if not isinstance(d[k], str) else Dup([(d[k], R.choice([None, {}, Raw("1"), []]))])
    else:
        new = dict(d); new[k] = rand_value()
    return set_path(v, p, new)

def event_value(depth=0):
    p = R.random()
    if depth < 3 and p < 0.25:
        return Dup([(R.choice(["a", "b", "é", "", "a\u0000", "\uffff", "\U0001F600", "A", "z"]), event_value(depth + 1)) for _ in range(R.randrange(4))])
    if depth < 3 and p < 0.4:
        return [event_value(depth + 1) for _ in range(R.randrange(4))]
    if p < 0.6: return Raw(R.choice(["0","-0","1","-1","18446744073709551615","18446744073709551616","-9223372036854775808","-9223372036854775809","1.0","1.5","-0.0","1e0","1e2","100.0","0.5","1e300","1e-7","123.456","2.5e10","1e16","1e21","0.00001","-0e0"]))
    if p < 0.9: return Raw(R.choice(STR))
    return R.choice([None, True, False])

def b64():
    import base64
    raw = bytes(R.randrange(256) for _ in range(R.randrange(0, 12)))
    s = list(base64.b64encode(raw).decode())
    for _ in range(R.randrange(3)):
        if s:
            i = R.randrange(len(s)); s[i] = R.choice("AZaz09+/=-_ B")
    if R.random() < 0.2: s = s[:-1]
    return "".join(s)

def text_word():
    pool = ["a", " ", "\t", "\n", "\u0085", "\u00a0", "\u1680", "\u180e", "\u2000", "\u200b", "\u2028", "\u3000", "\ufeff", "\u001c", "\u001f", "\u007f", "\u0080", "\u009f", "/", "\\", "-", "_", "é", "0", "."]
    return "".join(R.choice(pool) for _ in range(R.choice([0,1,1,2,3,4])))

def pi_command():
    def ident(): return R.choice(["r1", "", "a" * 128, "a" * 129, "é" * 64, "é" * 65, text_word(), "x" * 256, "x" * 257, "a-b_C", "a.b"])
    def idx(): return R.choice([0, 1, 499, 500, 501, 4294967295])
    def msg(): return R.choice(["", " ", text_word(), "hi", "x" * 65536, "x" * 65537]) if R.random() < 0.05 else R.choice(["", " ", text_word(), "hi"])
    size = R.choice([0, 1, 16777216, 16777217, 18446744073709551615])
    k = R.randrange(11)
    if k == 0: return {"Prompt": {"message": msg(), "delivery": R.choice(["now", "steer", "follow_up", "followUp"])}}
    if k == 1: return {"PromptWithAttachments": {"requestId": ident(), "message": msg(), "delivery": "now", "attachments": [R.choice(["a1", "a1", "a2", "", "a b", "é"]) for _ in range(R.choice([0,1,2,8,9]))]}}
    if k == 2: return {"UploadBegin": {"requestId": ident(), "filename": R.choice(["a.png", "", "é" * 255, "é" * 256, "a" * 255, text_word(), "a/b"]), "mimeType": ident(), "size": size}}
    if k == 3: return {"UploadChunk": {"requestId": ident(), "attachmentId": ident(), "offset": size, "data": b64()}}
    if k == 4: return {R.choice(["UploadFinish", "UploadCancel"]): {"requestId": ident(), "attachmentId": ident()}}
    if k == 5: return {"SubagentStatus": {"requestId": ident()}}
    if k == 6:
        c = {"requestId": ident(), "runId": ident()}
        if R.random() < 0.5: c["index"] = idx()
        return {"SubagentTranscript": c}
    if k in (7, 8):
        c = {"requestId": ident(), "action": R.choice(["stop", "steer", "interrupt", "resume"]), "runId": ident()}
        if R.random() < 0.1: c["childId"] = ident()
        if R.random() < 0.1: c["index"] = idx()
        if R.random() < 0.6: c["message"] = msg()
        return {"SubagentControl": c}
    if k == 9: return {"SetThinkingLevel": {"level": R.choice(["off","minimal","low","medium","high","xhigh","max","Max","", "x\"y"])}}
    return R.choice(["Snapshot", "Abort"])

def one():
    p = R.random()
    if p < 0.10:
        v = {"PiBridgeCommand": {"name": "a", "command": pi_command()}}
        if R.random() < 0.3: v = mutate(v)
    elif p < 0.17:
        v = {"PiEvent": {"name": "a", "seq": 1, "event": event_value()}}
    else:
        v = R.choice(T)
        for _ in range(R.choice([0, 1, 1, 1, 1, 2, 3])):
            if isinstance(v, (Raw, Dup)): break
            v = mutate(v)
    s = dump(v)
    q = R.random()
    if q < 0.03: s = s[:R.randrange(len(s) + 1)]
    elif q < 0.05: s = s + R.choice([" ", "x", "{}", ",", "\x00", "\n\t\r ", "\x0c"])
    elif q < 0.06: s = R.choice([" ", "\n", "\x0b", "\ufeff"]) + s
    elif q < 0.08: s = s.replace(":", " :\n", 1).replace(",", "\t, ", 1)
    b = s.encode("utf-8", "surrogatepass")
    if R.random() < 0.04 and b:
        b = bytearray(b)
        for _ in range(R.randrange(1, 3)):
            i = R.randrange(len(b))
            if R.random() < 0.5: b[i] = R.choice([0x80, 0xc0, 0xed, 0xff, 0x00, 0x22, 0x5c, 0x7b, R.randrange(256)])
            else: b[i:i] = R.choice([b"\xed\xa0\x80", b"\xc0\xaf", b"\xf4\x90\x80\x80", b"\xe2\x82", b"\\"])
        b = bytes(b)
    return b

with open(out + ".bin", "wb") as f, open(out + ".json", "wb") as g:
    for i in range(count):
        b = one()
        body = b"\x00" + b
        f.write(struct.pack(">I", len(body)) + body)
        g.write(b.hex().encode() + b"\n")
