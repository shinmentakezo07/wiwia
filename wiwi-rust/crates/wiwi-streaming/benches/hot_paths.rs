//! Criterion twin of the Python hot-path suite (tests/bench/test_hot_paths.py):
//! the three streaming paths it measures, so a Rust-side performance
//! regression shows up against a recorded baseline.
//!
//! Run with: cargo bench -p wiwi-streaming

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use wiwi_streaming::{parse_partial, split_sse_lines, sse_frame};

const PARTIAL: &str = r#"{"query": "search term", "filters": {"lang": "en", "tags": ["a", "b", "c"#;
const PAYLOAD: &str = r#"{"delta": "hello world"}"#;

fn sse_input() -> String {
    let mut s = String::new();
    for i in 0..200 {
        s.push_str(&format!("data: {{\"i\": {i}, \"text\": \"token\"}}\n\n"));
    }
    s
}

fn bench_parse_partial(c: &mut Criterion) {
    c.bench_function("parse_partial", |b| {
        b.iter(|| parse_partial(black_box(PARTIAL), None))
    });
}

fn bench_sse_frame(c: &mut Criterion) {
    c.bench_function("sse_frame", |b| {
        b.iter(|| sse_frame(black_box("message"), black_box(PAYLOAD.as_bytes()), None))
    });
}

fn bench_split_sse_lines(c: &mut Criterion) {
    let sse = sse_input();
    c.bench_function("split_sse_lines", |b| {
        b.iter(|| split_sse_lines(black_box(&sse)))
    });
}

criterion_group!(
    benches,
    bench_parse_partial,
    bench_sse_frame,
    bench_split_sse_lines
);
criterion_main!(benches);
