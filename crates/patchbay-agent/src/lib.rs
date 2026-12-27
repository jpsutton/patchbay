//! Patchbay's own coding agent.
//!
//! An ACP server (JSON-RPC over any async byte stream) that runs the model loop itself: it
//! builds the prompt, streams a reply through [`patchbay_llm`], asks the client for permission,
//! runs file, search, shell, web and MCP tools, and persists the conversation. The host app
//! supplies providers and keys through [`Host`]; nothing about providers lives here.

mod agent;
mod cache;
mod cachewatch;
mod compact;
mod extract;
mod goal;
mod history;
mod host;
mod mcp;
mod park;
pub use mcp::{McpChildEvent, McpChildInfo, McpObserver, McpSet, RETRY_AFTER_META, SpawnGate, set_child_registry, set_observer, set_spawn_gate, sweep_child_registry};
#[cfg(unix)]
mod mcp_children;
mod prompt;
mod prompts;
mod reqlog;
mod rpc;
mod session;
#[cfg(test)]
mod stop_tests;
mod store;
mod subagent;
#[cfg(test)]
mod test_trap;
mod tools;
mod turn;

pub mod claude;
pub mod preview;
#[cfg(test)]
mod test_dir;
pub mod proc;
pub use agent::serve;
pub use compact::{drop_media, evict_old_images, strip_reasoning};
pub use history::{HistoryWindow, history_window};
pub use store::sessions_dir;
#[cfg(windows)]
pub use tools::{ambiguous_windows_name, ambiguous_windows_path};
pub use tools::{AGENT_CONFIG, fold_name, same_name};
pub use tools::{LinkReader, LiveDatabases, OsLinks, foreign_location, foreign_target, foreign_target_with, live_database_refusal, normalize_windows_path, resolve_for_open};
pub use tools::web::{brave_search, web_search_spec};
pub use host::{BearerSource, CHATGPT_OWN_TURNS_ONLY, CHATGPT_PLAN_LIMIT, Chatgpt, ClaudeConfig, DEFAULT_MAX_STEPS, Host, Limits, ModelClient, ModelInfo, Settings};
