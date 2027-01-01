#!/usr/bin/env python3
"""prepare.py <repository> <tree>: copy the Rust workspace into <tree> and change
the copy's integration tests as tests.tsv says, so they run any daemon binary."""
import csv, re, shutil, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def table():
    with open(HERE / 'tests.tsv') as f:
        return [r for r in csv.reader(f, delimiter='\t') if r and not r[0].startswith('#')]


def declared(text):
    """(name, start, end) of every #[test] function: attributes to closing brace."""
    found = []
    for m in re.finditer(r'(?:^[ \t]*#\[[^\n]*\]\n)*?^[ \t]*#\[test\]\n(?:^[ \t]*(?:#\[[^\n]*\]|//[^\n]*)\n)*'
                         r'^[ \t]*(?:pub )?fn (\w+)', text, re.M):
        start = m.start()
        # take the attributes and comments above as well
        above = text[:start].split('\n')[:-1]
        while above and re.match(r'[ \t]*(#\[|//)', above[-1]):
            start -= len(above.pop()) + 1
        indent = re.search(r'^([ \t]*)(?:pub )?fn ' + m.group(1), text[m.start():], re.M).group(1)
        end = re.compile(r'^' + indent + r'\}\n', re.M).search(text, m.end()).end()
        found.append((m.group(1), start, end))
    return found


def rewrite(text, how, dropped):
    for name, start, end in reversed(declared(text)):
        if name in dropped:
            text = text[:start] + text[end:]
    text = text.replace('env!("CARGO_BIN_EXE_amber")', '"/tmp/amb/bin/amber"')
    if how == 'web':
        text = text.replace('use amber::web;', 'use oracle::web;')
        # The server is a program of its own here: wait until it listens.
        text, fixtures = re.subn(r'\n    (Fixture \{[^\n]*\}\n\})', r'\n    oracle::web::ready(addr);\n    \1', text)
        if 'fn fixture' in text and not fixtures:
            sys.exit('no place to wait for the web server')
    if how in ('daemon', 'web'):
        text = re.sub(r'\bamber::(daemon|manager|watchers)\b', r'oracle::\1', text)
        text = re.sub(r'\btransport::bind\(', 'oracle::bind(', text)
        # after the file's own inner attributes and comments
        head = re.match(r'(?:(?://[^\n]*|#!\[[^\n]*)?\n)*', text).end()
        text = text[:head] + 'mod oracle;\n' + text[head:]
    return text


def put(path, data):
    if not path.exists() or path.read_bytes() != data:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def main(repo, tree):
    rows = table()
    modes = {}  # file -> what of the stand-in it needs: 'web' includes 'daemon'
    dropped = {}
    for file, name, use, *_ in rows:
        if use == 'web':
            modes[file] = 'web'
        if use == 'daemon':
            modes.setdefault(file, 'daemon')
        if use in ('no', 'limits'):
            dropped.setdefault(file, set()).add(name)
    listed = {(r[0], r[1]) for r in rows}
    wanted = set()
    for top in ['Cargo.toml', 'Cargo.lock', 'crates', 'vendor', 'infra']:
        source = repo / top
        for path in [source] if source.is_file() else sorted(source.rglob('*')):
            rel = path.relative_to(repo)
            if not path.is_file() or 'target' in rel.parts or 'node_modules' in rel.parts:
                continue
            data = path.read_bytes()
            if rel.parts[:3] == ('crates', 'amber', 'tests') and len(rel.parts) == 4 and path.suffix == '.rs':
                text = data.decode()
                missing = [n for n, _, _ in declared(text) if (path.stem, n) not in listed]
                if missing:
                    sys.exit('not in tests.tsv: %s %s' % (path.stem, ' '.join(missing)))
                data = rewrite(text, modes.get(path.stem), dropped.get(path.stem, set())).encode()
            put(tree / rel, data)
            wanted.add(rel)
    put(tree / 'crates/amber/tests/oracle/mod.rs', (HERE / 'oracle/oracle.rs').read_bytes())
    wanted.add(Path('crates/amber/tests/oracle/mod.rs'))
    for path in list(tree.rglob('*')):
        if path.is_file() and path.relative_to(tree) not in wanted:
            path.unlink()


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
