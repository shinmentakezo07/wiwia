//! Port of `wiwi/wire/openai_completions.py` — the legacy OpenAI
//! `POST /v1/completions` dialect: a bare `prompt` in, `choices[].text` out.
//!
//! Refusals are deliberate and loud: `logprobs`, `best_of > 1`, `echo`,
//! `suffix` and a token-id prompt have no IR representation, and silently
//! dropping a parameter the caller sent is the failure class `UPDATE.md`
//! exists to record.
//!
//! The codec is split across focused submodules; this module is the facade
//! that re-exports the public surface, so `wiwi_wire::openai_completions::*`
//! paths are unchanged.

mod decode;
mod encode;
mod stream;

#[cfg(test)]
mod tests;

pub use decode::{decode_request, prompt_text, TYPED_PASSTHROUGH};
pub use encode::encode_response;
pub use stream::CompletionStreamEncoder;
