//! What the embedding app provides.

use std::path::PathBuf;

use std::sync::Arc;

use async_trait::async_trait;
use patchbay_llm::{Bearer, ChatgptClient, Client, Effort, Event, Request, Response, SystemBlock};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
pub struct ModelInfo {
    /// The id ACP shows and `session/set_model` takes.
    pub id: String,
    pub name: String,
    /// The reasoning effort the model is set up with, shown as the session's "model default".
    pub effort: Option<Effort>,
}

/// A model ready to call.
pub struct ModelClient {
    pub client: Client,
    /// Blocks the provider needs ahead of the agent's own (Claude subscription logins).
    pub system_prefix: Vec<SystemBlock>,
    pub context_window: Option<u64>,
    /// Compact when the context reaches this percentage of the window; `None` = the host default.
    pub auto_compact_percent: Option<u8>,
    /// Never compact past this many context tokens; `None` = the host default. 0 = no cap.
    pub auto_compact_cap: Option<u64>,
    /// A Claude plan's usage limit stops runaway turns on this model, so a prompt needs no step cap
    /// of its own unless the user sets one.
    pub plan_guarded: bool,
    /// A ChatGPT plan sign-in: every request goes through here, never through `client` (which then only
    /// carries the settings the turn reads: effort, timeouts, cache TTL).
    pub chatgpt: Option<Chatgpt>,
    /// Called when the server answers the user's own turn with a 401 (a login token that was refused), so the host
    /// drops a remembered token and the next request asks for a fresh one. Not a retry.
    pub on_unauthorized: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Shown when a ChatGPT plan sign-in would serve something other than the user's own turn.
pub const CHATGPT_OWN_TURNS_ONLY: &str = "ChatGPT plan sign-in can only run your own turns in this session; Task subagents, web page reading and other background requests need another provider. Pick another model for them in Settings.";

/// A 429 on the ChatGPT plan route: stop, no retry, no invented reset time.
pub const CHATGPT_PLAN_LIMIT: &str = "Your ChatGPT plan's usage limit was reached, so Patchbay stopped this request. See your usage and when it resets at https://chatgpt.com/settings/usage, or pick another model.";

/// The host's credential for a ChatGPT plan sign-in, asked for on EVERY request. The agent never keeps a
/// `Bearer` beyond the call it was fetched for.
#[async_trait]
pub trait BearerSource: Send + Sync {
    /// A bearer for one request. `after_401`: the previous request was answered 401; the host gives a
    /// DIFFERENT (renewed) token or an error, never the one just refused.
    async fn bearer(&self, after_401: bool) -> Result<Bearer, String>;
}

/// One long-lived client per provider and model; the bearer comes from `source` per request.
#[derive(Clone)]
pub struct Chatgpt {
    pub client: Arc<ChatgptClient>,
    pub source: Arc<dyn BearerSource>,
    /// The client for this model at a session's own reasoning effort.
    pub with_effort: Arc<dyn Fn(Effort) -> Result<Arc<ChatgptClient>, String> + Send + Sync>,
}

impl Chatgpt {
    async fn complete(
        &self,
        req: &Request,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(Event) + Send,
    ) -> patchbay_llm::Result<Response> {
        let bearer = self.source.bearer(false).await.map_err(patchbay_llm::Error::new)?;
        let out = match self.client.complete(&bearer, req, cancel, &mut on_event).await {
            // One renewal and one retry: a second 401 fails as it is.
            Err(e) if e.status == Some(401) => {
                drop(bearer);
                let bearer = self.source.bearer(true).await.map_err(patchbay_llm::Error::new)?;
                self.client.complete(&bearer, req, cancel, &mut on_event).await
            }
            r => r,
        };
        out.map_err(|e| if e.status == Some(429) { patchbay_llm::Error::new(CHATGPT_PLAN_LIMIT) } else { e })
    }
}

impl ModelClient {
    /// One reply for the user's own turn (its steps, compaction, goal checks).
    pub async fn complete(
        &self,
        req: &Request,
        cancel: &CancellationToken,
        on_event: impl FnMut(Event) + Send,
    ) -> patchbay_llm::Result<Response> {
        match &self.chatgpt {
            Some(c) => c.complete(req, cancel, on_event).await,
            None => {
                let out = self.client.complete(req, cancel, on_event).await;
                if let (Err(e), Some(hook)) = (&out, &self.on_unauthorized) {
                    if e.status == Some(401) {
                        hook();
                    }
                }
                out
            }
        }
    }

    /// The plain client, for requests that are not the user's own turn (subagents, web page reading,
    /// cache keep-warm). A ChatGPT plan sign-in refuses them.
    pub fn background(&self) -> Result<&Client, String> {
        match self.chatgpt {
            Some(_) => Err(CHATGPT_OWN_TURNS_ONLY.to_owned()),
            None => Ok(&self.client),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    /// WebFetch is offered.
    pub web_fetch: bool,
    /// Compact the conversation when the context reaches this percentage (0 = never).
    pub auto_compact_percent: u8,
    /// Never compact past this many context tokens; `None` = the default cap. 0 = no cap.
    pub auto_compact_cap: Option<u64>,
    /// The user's own instructions, appended to the system prompt.
    pub instructions: String,
    /// Send the agent's own prompts in their minified form (fewer input tokens). A session can
    /// override this.
    pub minify_prompts: bool,
    pub limits: Limits,
    /// What to load from the user's Claude Code setup.
    pub claude: ClaudeConfig,
    /// Keep the start of every request the same for the whole session, for a server whose prompt
    /// cache needs an exact prefix (llama.cpp, Gufo): the date stays the session's first, and plan
    /// mode keeps every tool listed (refusing the ones that change things, as always) and is
    /// announced in the conversation instead of the system prompt.
    pub stable_prefix: bool,
    /// End a turn whose model makes the same tool call (same tool, same input) this many times in
    /// a row, after a warning one call earlier. `None` = never.
    pub repeat_call_limit: Option<usize>,
    /// Drop a session's MCP servers after this many idle minutes (rebuilt by its next turn).
    /// 0 = never. Each set holds ~11 processes and ~22 pipes.
    pub mcp_park_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            web_fetch: true,
            auto_compact_percent: 0,
            auto_compact_cap: None,
            instructions: String::new(),
            minify_prompts: false,
            limits: Limits::default(),
            claude: ClaudeConfig::default(),
            stable_prefix: false,
            repeat_call_limit: None,
            mcp_park_minutes: 15,
        }
    }
}

/// How far the agent may go on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Model requests one prompt may make; `None` = [`DEFAULT_MAX_STEPS`], or no cap on a model
    /// whose plan usage limit already guards it.
    pub max_steps: Option<usize>,
    /// Model requests one subagent run may make.
    pub subagent_max_steps: usize,
    /// Shell commands time out after this long unless the model asks for another timeout.
    pub shell_timeout_ms: u64,
    /// Checks one start or resume of a `/goal` may make before it pauses.
    pub goal_max_rounds: usize,
    /// Inline image bytes (base64) one request may carry; past it the oldest images become text
    /// notes. 0 = no cap. Keep it under the smallest request body a provider accepts.
    pub image_budget_bytes: usize,
}

/// Default for [`Limits::image_budget_bytes`]: 16 MiB, leaving room under common ~25 MiB body caps.
pub const DEFAULT_IMAGE_BUDGET: usize = 16 << 20;

/// Model requests one prompt may make when the user sets no limit and nothing else guards the turn.
pub const DEFAULT_MAX_STEPS: usize = 100;

/// Checks one start or resume of a `/goal` may make when nothing sets another cap.
pub const DEFAULT_GOAL_ROUNDS: usize = 20;

impl Default for Limits {
    fn default() -> Self {
        Limits { max_steps: None, subagent_max_steps: 100, shell_timeout_ms: 120_000, goal_max_rounds: DEFAULT_GOAL_ROUNDS, image_budget_bytes: DEFAULT_IMAGE_BUDGET }
    }
}

impl Limits {
    /// Model requests one prompt may make on a model that is (`plan_guarded`) or is not guarded by
    /// a plan usage limit.
    pub fn steps(&self, plan_guarded: bool) -> usize {
        match self.max_steps {
            Some(n) => n.max(1),
            None if plan_guarded => usize::MAX,
            None => DEFAULT_MAX_STEPS,
        }
    }
}

/// Which parts of the user's Claude Code setup (`~/.claude`, a project's `.claude/`) to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeConfig {
    /// Skills and slash commands.
    pub skills: bool,
    /// CLAUDE.md files and `.claude/rules`.
    pub instructions: bool,
    /// Subagent definitions (`.claude/agents`).
    pub agents: bool,
    /// MCP servers from Claude's config.
    pub mcp_servers: bool,
    /// Hooks from Claude's settings; these run commands.
    pub hooks: bool,
    /// Installed Claude Code plugins, with what they bundle.
    pub plugins: bool,
    /// Plugins (`name@marketplace`) not to load, whatever Claude Code's own setting.
    pub disabled_plugins: Vec<String>,
    /// MCP servers from Claude's config not to start, by name.
    pub disabled_mcp_servers: Vec<String>,
    /// Instruction files (CLAUDE.md, AGENTS.md, rules) not to load, by full path.
    pub disabled_instructions: Vec<String>,
    /// Skills not to load, by name (`plugin:name` for a plugin's).
    pub disabled_skills: Vec<String>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        ClaudeConfig {
            skills: true,
            instructions: true,
            agents: true,
            mcp_servers: true,
            hooks: true,
            plugins: true,
            disabled_plugins: Vec::new(),
            disabled_mcp_servers: Vec::new(),
            disabled_instructions: Vec::new(),
            disabled_skills: Vec::new(),
        }
    }
}

#[async_trait]
pub trait Host: Send + Sync + 'static {
    fn models(&self) -> Vec<ModelInfo>;

    /// Whether this host is serving a Patchbay team worker session with restricted tools.
    fn team_worker(&self) -> bool { false }

    /// Whether the host has a fixed, user-configured cloud delegation target.
    fn cloud_available(&self) -> bool {
        false
    }

    /// Human-readable destination for the approval card.
    fn cloud_destination(&self) -> Option<String> {
        None
    }

    /// Delegate to the fixed target. The host must verify job ownership before remote access.
    async fn cloud_agent(
        &self,
        _action: &str,
        _job: Option<&str>,
        _prompt: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("Cloud delegation is unavailable")
    }

    /// The model a new session starts with.
    fn default_model(&self) -> Option<String> {
        self.models().into_iter().next().map(|m| m.id)
    }

    /// Resolve `model_id` to an endpoint and credentials. Called for every request, so tokens
    /// that expire can be refreshed.
    async fn model_client(&self, model_id: &str) -> Result<ModelClient, String>;

    /// Where sessions are stored.
    fn data_dir(&self) -> PathBuf;

    /// The Brave Search API key; WebSearch is offered when there is one.
    fn web_search_key(&self) -> Option<String> {
        None
    }

    /// Whether the model's provider runs web search itself (Anthropic's `web_search`, for one).
    /// Where it does, the provider's search replaces the Brave one and needs no key.
    fn native_web_search(&self, _model_id: &str) -> bool {
        false
    }

    fn settings(&self) -> Settings {
        Settings::default()
    }

    /// Text of a PDF (`pages` like "1-5"), for the Read tool.
    fn read_pdf(&self, _path: &std::path::Path, _pages: Option<&str>) -> Result<String, String> {
        Err("reading PDFs is not available in this build".into())
    }

    /// An image for the model as `(mime, base64)`, shrunk when it is too large for the model
    /// APIs (they reject images with an edge over a few thousand pixels). The default sends the
    /// bytes unchanged.
    fn prepare_image(&self, bytes: &[u8], mime: &str) -> Result<(String, String), String> {
        use base64::Engine;
        Ok((mime.to_owned(), base64::engine::general_purpose::STANDARD.encode(bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_follow_the_setting_then_the_guard() {
        let unset = Limits::default();
        assert_eq!(unset.steps(false), DEFAULT_MAX_STEPS);
        assert_eq!(unset.steps(true), usize::MAX);
        let set = Limits { max_steps: Some(7), ..Limits::default() };
        assert_eq!(set.steps(false), 7);
        assert_eq!(set.steps(true), 7);
        assert_eq!(Limits { max_steps: Some(0), ..Limits::default() }.steps(true), 1);
    }

    /// A 401 on the user's own turn calls the host's hook (so a refused login token is dropped); other statuses and
    /// successes do not.
    #[tokio::test]
    async fn a_401_calls_the_unauthorized_hook_once_and_other_answers_do_not() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, expected) in [("401 Unauthorized", 1usize), ("500 Internal Server Error", 0)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/v1", listener.local_addr().unwrap());
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { return };
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{{}}").as_bytes()).await;
                }
            });
            let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::Anthropic, &base, "m");
            cfg.max_retries = 0;
            cfg.key = Some("k".into());
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let mc = ModelClient {
                client: Client::new(cfg),
                system_prefix: Vec::new(),
                context_window: None,
                auto_compact_percent: None,
                auto_compact_cap: None,
                plan_guarded: false,
                chatgpt: None,
                on_unauthorized: Some(Arc::new(move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                })),
            };
            let req = Request { messages: vec![patchbay_llm::Message::user("hi")], ..Default::default() };
            let err = mc.complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err();
            assert!(err.status.is_some(), "{status}: {err:?}");
            assert_eq!(calls.load(Ordering::SeqCst), expected, "{status}");
        }
    }
}
