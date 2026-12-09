import type { ProviderKind } from "./ipc";

/**
 * Request fields Patchbay owns, per provider kind: the extra request body can't set them (the backend
 * refuses them on save and drops them on every request). A copy of `reserved_body_fields` in
 * `crates/patchbay-llm/src/wire/mod.rs`; a Rust test (`reserved_lists_match_the_settings_page`) fails
 * when the two differ. Keep one name per quoted string.
 */
export const RESERVED_BODY_FIELDS: Record<ProviderKind, readonly string[]> = {
  openai_chat: [
    "model", "messages", "input", "contents", "system", "systemInstruction", "system_instruction", "tools", "stream", "stream_options",
    "tool_choice", "functions", "function_call", "web_search_options", "plugins", "store",
  ],
  openai_responses: [
    "model", "messages", "input", "contents", "system", "systemInstruction", "system_instruction", "tools", "stream", "stream_options",
    "instructions", "tool_choice", "store", "previous_response_id", "conversation", "background", "prompt",
  ],
  anthropic: [
    "model", "messages", "input", "contents", "system", "systemInstruction", "system_instruction", "tools", "stream", "stream_options",
    "tool_choice", "mcp_servers", "container",
  ],
  gemini: [
    "model", "messages", "input", "contents", "system", "systemInstruction", "system_instruction", "tools", "stream", "stream_options",
    "toolConfig", "tool_config", "cachedContent", "cached_content",
  ],
};
