//! Patchbay's LLM client: one provider-neutral conversation model, four wire formats.
//!
//! Callers build a [`Request`] from [`Message`]s and [`Part`]s, pick a [`WireFormat`] in the
//! [`Config`], and get streamed [`Event`]s plus a final [`Response`] whose assistant message can
//! be appended to the history as it is (reasoning signatures and encrypted reasoning included).

mod chatgpt;
mod client;
mod diag;
pub mod errbody;
mod sse;
mod types;
pub mod wire;

pub use chatgpt::{Bearer, ChatgptClient, ChatgptModel};
pub use client::{Client, Config, normalized_server, require_google_https};
pub use diag::url_for_errors;
pub use types::*;
