use std::io::{self, Read};
use wiwi_streaming::{
    split_frames, split_sse_lines, sse_frame, IncrementalUtf8, LineSSEParser, SSELineSplitter,
};

fn unhex(s: &str) -> Vec<u8> {
    hex::decode(s).unwrap()
}
fn st(s: &str) -> String {
    String::from_utf8(unhex(s)).unwrap()
}
fn hx(b: &[u8]) -> String {
    hex::encode(b)
}

fn main() {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).unwrap();
    for line in input.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let out = match f[0] {
            "S" => {
                let mut sp = SSELineSplitter::new();
                let mut lines = Vec::new();
                for c in &f[1..] {
                    lines.extend(sp.feed(&st(c)));
                }
                lines.extend(sp.flush());
                lines
                    .iter()
                    .map(|l| hx(l.as_bytes()))
                    .collect::<Vec<_>>()
                    .join(",")
            }
            "P" => {
                let mut p = LineSSEParser::new(f[1] == "1");
                let mut events = Vec::new();
                for l in &f[2..] {
                    if let Some(e) = p.feed_line(&st(l)) {
                        events.push(format!(
                            "{}:{}",
                            hx(e.event.as_bytes()),
                            hx(e.data.as_bytes())
                        ));
                    }
                }
                if let Some(e) = p.flush() {
                    events.push(format!(
                        "{}:{}",
                        hx(e.event.as_bytes()),
                        hx(e.data.as_bytes())
                    ));
                }
                events.join(",")
            }
            "F" => {
                let event = st(f[1]);
                let payload = unhex(f[2]);
                let id = if f[3] == "-" { None } else { Some(st(f[3])) };
                hx(&sse_frame(&event, &payload, id.as_deref()))
            }
            "R" => {
                let chunk = unhex(f[1]);
                split_frames(&chunk)
                    .iter()
                    .map(|b| hx(b))
                    .collect::<Vec<_>>()
                    .join(",")
            }
            "U" => {
                let mut d = IncrementalUtf8::new();
                let mut out = String::new();
                let n = f.len() - 1;
                for (i, c) in f[1..].iter().enumerate() {
                    out.push_str(&d.decode(&unhex(c), i + 1 == n));
                }
                hx(out.as_bytes())
            }
            "L" => {
                let text = st(f[1]);
                split_sse_lines(&text)
                    .iter()
                    .map(|l| hx(l.as_bytes()))
                    .collect::<Vec<_>>()
                    .join(",")
            }
            _ => String::new(),
        };
        println!("{out}");
    }
}
