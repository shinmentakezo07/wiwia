//! Criterion twin of the Python hot-path suite's chat-decode benchmark
//! (tests/bench/test_hot_paths.py, test_bench_chat_decode): a Chat
//! Completions body decoded into the IR.
//!
//! Run with: cargo bench -p wiwi-wire

use criterion::{criterion_group, criterion_main, Criterion};
use serde_json::{json, Map, Value};
use std::hint::black_box;
use wiwi_wire::openai_chat::decode_request;

fn chat_body() -> Map<String, Value> {
    let mut messages = vec![json!({"role": "system", "content": "You are helpful."})];
    for i in 0..20 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        messages.push(json!({"role": role, "content": "hello ".repeat(50)}));
    }
    let tools: Vec<Value> = (0..10)
        .map(|i| {
            json!({
                "type": "function",
                "function": {
                    "name": format!("tool_{i}"),
                    "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
                }
            })
        })
        .collect();
    let mut body = Map::new();
    body.insert("model".to_string(), json!("gpt-4o"));
    body.insert("stream".to_string(), json!(true));
    body.insert("max_tokens".to_string(), json!(512));
    body.insert("messages".to_string(), Value::Array(messages));
    body.insert("tools".to_string(), Value::Array(tools));
    body
}

fn bench_chat_decode(c: &mut Criterion) {
    let body = chat_body();
    c.bench_function("chat_decode_request", |b| {
        b.iter(|| decode_request(black_box(&body)).unwrap())
    });
}

criterion_group!(benches, bench_chat_decode);
criterion_main!(benches);
