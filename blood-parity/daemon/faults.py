#!/usr/bin/env python3
"""faults.py [name...]: build Rust daemons with one fault each, from a copy of the
sources, and show that session.py fails every one of them."""
import os, shutil, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = Path(os.environ.get('AMBER_REPO') or HERE.parents[1])
DAEMON = 'crates/amber/src/daemon.rs'
FAULTS = {
    'dropped-field': ('crates/amber-core/src/proto.rs',
        '    #[serde(default, skip_serializing_if = "Option::is_none")]\n    pub branch: Option<String>,',
        '    #[serde(default, skip_serializing)]\n    pub branch: Option<String>,'),
    'swapped-frames': (DAEMON,
        '            let _ = write_frame(writer, &Frame::Control(reply));\n            if result.is_ok() {\n',
        '            if title.is_some() && result.is_ok() {\n'
        '                let early = ControlMsg::TitleSet { name: name.clone(), title: title.clone() };\n'
        '                let _ = write_frame(writer, &Frame::Control(early));\n            }\n'
        '            let _ = write_frame(writer, &Frame::Control(reply));\n            if result.is_ok() {\n'),
    'lost-byte-at-batch-edge': ('crates/amber/src/pty.rs',
        '                    let senders: Subscribers = {\n',
        '                    if batch.len() >= BATCH_MAX_BYTES {\n                        batch.pop();\n                    }\n'
        '                    let senders: Subscribers = {\n'),
    'missing-broadcast': (DAEMON,
        '                    "automatic suspend protection cleared"\n                },\n                None,\n'
        '            );\n            watchers.broadcast(&ControlMsg::SessionsChanged {\n'
        '                added: vec![info],\n                removed: vec![],\n            });\n',
        '                    "automatic suspend protection cleared"\n                },\n                None,\n'
        '            );\n            let _ = info;\n'),
    'wrong-error-text': (DAEMON,
        'msg: format!("no such session: {name}"),', 'msg: format!("no such session {name}"),'),
    'state-file-not-written': ('crates/amber/src/manager.rs',
        '    pub fn mark_clean_shutdown(&self) -> anyhow::Result<()> {\n',
        '    pub fn mark_clean_shutdown(&self) -> anyhow::Result<()> {\n        if true {\n            return Ok(());\n        }\n'),
    'watermark-off-by-one': ('crates/amber-core/src/ring.rs',
        'let have = (self.written - offset) as usize;', 'let have = (self.written - offset).saturating_sub(1) as usize;'),
    'missing-journal-entry': (DAEMON,
        '"info", "session.killed", Some(&name),', '"info", "session.ended", Some(&name),'),
}


def main(wanted):
    cache = os.environ.get('XDG_CACHE_HOME') or Path.home() / '.cache'
    # Not under /tmp: another user could prepare a folder of a known name there.
    target = Path(os.environ.get('CARGO_TARGET_DIR') or Path(cache) / 'amber-daemon-tests-target')
    # Its own build directory: the faulty builds must not replace anyone's amber.
    tree, out, target = target / 'fault-tree', target / 'faults', target / 'fault-target'
    out.mkdir(parents=True, exist_ok=True)
    shutil.rmtree(tree, ignore_errors=True)
    tree.mkdir(parents=True)
    for top in ['Cargo.toml', 'Cargo.lock', 'crates', 'vendor', 'infra']:
        source = REPO / top
        if source.is_dir():
            shutil.copytree(source, tree / top, ignore=shutil.ignore_patterns('target', 'node_modules'))
        else:
            shutil.copy2(source, tree / top)

    # Copies keep their dates, and cargo would then reuse an earlier fault.
    for path in tree.rglob('*.rs'):
        os.utime(path)

    def build(name):
        subprocess.run(['cargo', 'build', '--offline', '--locked', '-q', '-j4', '-p', 'amber', '--bin', 'amber'],
                       cwd=tree, check=True, env=dict(os.environ, CARGO_TARGET_DIR=str(target), RUSTFLAGS='-Awarnings'))
        return shutil.copy2(target / 'debug/amber', out / name)

    good = build('good')
    missed = []
    for name in wanted or FAULTS:
        file, old, new, *script = FAULTS[name]
        path = tree / file
        text = path.read_text()
        if old not in text:
            sys.exit('%s: the text to change is no longer in %s' % (name, file))
        path.write_text(text.replace(old, new, 1))
        bad = build(name)
        path.write_text(text)
        os.utime(path)
        run = subprocess.run([sys.executable, str(HERE / (script or ['session.py'])[0]), str(good), str(bad), '1'],
                             capture_output=True, text=True)
        lines = run.stdout.splitlines()
        first = next((x for x in lines if x.startswith('step ')), '')
        print('%-24s %s | %s' % (name, lines[-1] if lines else run.stderr[-300:], first))
        if run.returncode != 1 or not first:
            missed.append(name)
    print('all faults noticed' if not missed else 'NOT noticed: ' + ', '.join(missed))
    return 1 if missed else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
