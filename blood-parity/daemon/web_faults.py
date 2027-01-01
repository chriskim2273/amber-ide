#!/usr/bin/env python3
"""web_faults.py [name...]: build Rust programs with one fault each in `amber web`,
attach or their exit, and show that web_session.py or tty_session.py fails every
one of them. Builds as faults.py does."""
import sys

import faults

WEB = 'crates/amber/src/web.rs'
ATTACH = 'crates/amber/src/attach.rs'
faults.FAULTS = {
    'missing-header': (WEB,
        '\\r\\nX-Content-Type-Options: nosniff\\r\\n",', '\\r\\n",', 'web_session.py'),
    'wrong-close-code': (WEB,
        '        let _ = ws.close(None);\n        let _ = ws.flush();\n',
        '        let _ = ws.close(Some(tungstenite::protocol::CloseFrame {\n'
        '            code: tungstenite::protocol::frame::coding::CloseCode::Away,\n'
        '            reason: "".into(),\n        }));\n        let _ = ws.flush();\n', 'web_session.py'),
    'accepted-instead-of-refused': (WEB,
        'const RESIZE_MIN_COLS: u16 = 10;', 'const RESIZE_MIN_COLS: u16 = 9;', 'web_session.py'),
    'lost-borrowed-grid': (WEB,
        '        for n in names {\n            Self::release_borrow(inner, id, &n);',
        '        for n in names.into_iter().skip(1) {\n            Self::release_borrow(inner, id, &n);', 'web_session.py'),
    'duplicated-replay': ('crates/amber/src/web/viewer.rs',
        'AttachResume { epoch: cursor.epoch, offset: cursor.offset }',
        'AttachResume { epoch: 0, offset: cursor.offset }', 'web_session.py'),
    'wrong-cache-header': (WEB,
        '"public, max-age=31536000, immutable"', '"public, max-age=31536000"', 'web_session.py'),
    'host-not-checked': (WEB,
        '    ts_net_host(host) && req.header("x-forwarded-host").is_none_or(|h| Some(h) == host)',
        '    ts_net_host(req.header("x-forwarded-host").or(host))',
        'web_session.py'),
    'header-name-repaired': (WEB,
        "line.split_once(':').filter(|(k, _)| is_header_name(k))",
        "line.split_once(':').map(|(k, v)| (k.trim(), v)).filter(|(k, _)| is_header_name(k))", 'web_session.py'),
    'terminal-not-restored': (ATTACH,
        '        let _ = termios::tcsetattr(&stdin, SetArg::TCSANOW, &self.original);',
        '        let mut left = self.original.clone();\n'
        '        left.control_chars[nix::sys::termios::SpecialCharacterIndices::VTIME as usize] = 9;\n'
        '        let _ = termios::tcsetattr(&stdin, SetArg::TCSANOW, &left);', 'tty_session.py'),
    'wrong-exit-code': (ATTACH,
        '            eprintln!("[amber] {msg}");\n            std::process::exit(1);',
        '            eprintln!("[amber] {msg}");\n            std::process::exit(2);', 'tty_session.py'),
}

if __name__ == '__main__':
    sys.exit(faults.main(sys.argv[1:]))
