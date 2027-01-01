use amber_core::proto::*;
use std::io::{Read, Write};
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let mut data = Vec::new();
    std::fs::File::open(path).unwrap().read_to_end(&mut data).unwrap();
    let out = std::io::stdout();
    let mut out = out.lock();
    let mut at = 0;
    while at < data.len() {
        let n = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let mut d = Decoder::new();
        d.feed(&data[at..at + 4 + n]);
        at += 4 + n;
        match d.next_decoded() {
            Ok(Some(Decoded::Frame(f))) => {
                let v = match &f {
                    Frame::Control(ControlMsg::PiBridgeCommand { command, .. }) => match validate_pi_command(command) {
                        Ok(()) => " V ok".to_string(),
                        Err(e) => format!(" V {}", e.to_string().bytes().map(|b| format!("{b:02x}")).collect::<String>()),
                    },
                    _ => String::new(),
                };
                out.write_all(b"A ").unwrap();
                for b in encode(&f) { write!(out, "{b:02x}").unwrap(); }
                writeln!(out, "{v}").unwrap();
            }
            Ok(Some(Decoded::UndecodableControl(_))) => writeln!(out, "S").unwrap(),
            Ok(None) => writeln!(out, "N").unwrap(),
            Err(_) => writeln!(out, "R").unwrap(),
        }
    }
}
