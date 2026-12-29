//! Property-based twin of `tests/test_property_roundtrip.py` property 6:
//! the Chat SSE encoder must emit well-formed frames for any legal delta
//! sequence (StreamStart → content* → UsageFinal → Finish → final_frame).
//!
//! The Python suite runs this under hypothesis; here proptest fills that
//! role. Properties 1-5 and 7 (adapter encode ↔ wire decode) live in
//! `wiwi-providers/tests/prop_roundtrip.rs` — they need the adapters, this
//! one is wire-only.

use proptest::prelude::*;
use wiwi_ir::types as ir;
use wiwi_streaming::deltas::*;
use wiwi_wire::openai_chat::ChatStreamEncoder;

fn text(max: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..=max).prop_map(|v| v.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    /// test_property_roundtrip.py::test_chat_stream_encoder_produces_valid_sse
    ///
    /// Any legal content sequence (text/thinking deltas, possibly none) must
    /// produce SSE frames carrying finish_reason and usage, each frame
    /// terminated by a blank line.
    #[test]
    fn chat_stream_encoder_produces_valid_sse(
        content in prop::collection::vec((any::<bool>(), text(200)), 0..=10),
    ) {
        let mut enc = ChatStreamEncoder::new("test-model", "req-123", true);

        let mut deltas: Vec<IRStreamDelta> = vec![IRStreamDelta::StreamStart(StreamStart {
            model: "test-model".into(),
            ..Default::default()
        })];
        for (is_thinking, t) in content {
            deltas.push(if is_thinking {
                IRStreamDelta::ThinkingDelta(ThinkingDelta {
                    text: t,
                    ..Default::default()
                })
            } else {
                IRStreamDelta::TextDelta(TextDelta { text: t })
            });
        }
        deltas.push(IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 10,
            output: 5,
            ..Default::default()
        }));
        deltas.push(IRStreamDelta::Finish(Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }));

        let mut frames: Vec<Vec<u8>> = Vec::new();
        for d in &deltas {
            if let Some(chunk) = enc.feed(d) {
                if !chunk.is_empty() {
                    frames.push(chunk);
                }
            }
        }
        frames.push(enc.final_frame(None, None));

        let blob: Vec<u8> = frames.concat();
        prop_assert!(
            blob.windows(13).any(|w| w == b"finish_reason"),
            "no finish_reason in stream"
        );
        prop_assert!(
            blob.windows(13).any(|w| w == b"prompt_tokens")
                || blob.windows(6).any(|w| w == b"prompt"),
            "no usage in stream"
        );
        for frame in &frames {
            prop_assert!(
                frame.ends_with(b"\n\n"),
                "frame not SSE-terminated: {:?}",
                String::from_utf8_lossy(&frame[..frame.len().min(50)])
            );
        }
    }
}
