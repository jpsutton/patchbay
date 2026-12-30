//! SQLite storage: providers, models, chat conversations, attachments, code sessions.

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// How long a statement waits on another connection's write lock before failing with SQLITE_BUSY.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The connection, and how often each session's approval mode was written since this start (`ModeChange`).
pub struct Db(Mutex<Connection>, Mutex<std::collections::HashMap<String, u64>>);

/// Applied in order by [`migrate`], each inside a transaction: no `BEGIN`/`COMMIT`, `VACUUM` or
/// `PRAGMA foreign_keys`/`journal_mode` in here (SQLite refuses or ignores them there).
const MIGRATIONS: &[&str] = &[r#"
CREATE TABLE providers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    base_url TEXT NOT NULL,
    inline_key TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE models (
    id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    vision INTEGER NOT NULL DEFAULT 1,
    context_window INTEGER,
    UNIQUE(provider_id, model_id)
);
CREATE TABLE conversations (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    model_ref TEXT,
    system_prompt TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE messages (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    reasoning TEXT,
    model_ref TEXT,
    error TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX messages_conv ON messages(conversation_id, created_at);
CREATE TABLE attachments (
    id TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    kind TEXT NOT NULL,
    size INTEGER NOT NULL,
    path TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE message_attachments (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    attachment_id TEXT NOT NULL REFERENCES attachments(id),
    ord INTEGER NOT NULL,
    PRIMARY KEY (message_id, attachment_id)
);
CREATE TABLE code_sessions (
    id TEXT PRIMARY KEY,
    cwd TEXT NOT NULL,
    acp_session_id TEXT,
    title TEXT NOT NULL,
    model_ref TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#, r#"
ALTER TABLE messages ADD COLUMN usage_json TEXT;
ALTER TABLE code_sessions ADD COLUMN usage_json TEXT;
"#, r#"
ALTER TABLE models ADD COLUMN params_json TEXT;
"#, r#"
ALTER TABLE conversations ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
ALTER TABLE code_sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
"#, r#"
CREATE TABLE mcp_servers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    config_json TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);
CREATE TABLE permission_rules (
    id TEXT PRIMARY KEY,
    cwd TEXT NOT NULL,
    tool_kind TEXT NOT NULL,
    pattern TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE TABLE prompts (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
ALTER TABLE code_sessions ADD COLUMN transcript_json TEXT;

-- Messages form a tree: edits and regenerations add siblings instead of deleting.
ALTER TABLE messages ADD COLUMN parent_id TEXT;
ALTER TABLE conversations ADD COLUMN active_leaf_id TEXT;
UPDATE messages SET parent_id = (
    SELECT m2.id FROM messages m2
    WHERE m2.conversation_id = messages.conversation_id
      AND (m2.created_at < messages.created_at
           OR (m2.created_at = messages.created_at AND m2.rowid < messages.rowid))
    ORDER BY m2.created_at DESC, m2.rowid DESC LIMIT 1
);
UPDATE conversations SET active_leaf_id = (
    SELECT m.id FROM messages m WHERE m.conversation_id = conversations.id
    ORDER BY m.created_at DESC, m.rowid DESC LIMIT 1
);
CREATE INDEX messages_parent ON messages(parent_id);

CREATE VIRTUAL TABLE messages_fts USING fts5(content, message_id UNINDEXED, conversation_id UNINDEXED);
INSERT INTO messages_fts(rowid, content, message_id, conversation_id)
    SELECT rowid, content, id, conversation_id FROM messages;
CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content, message_id, conversation_id)
    VALUES (new.rowid, new.content, new.id, new.conversation_id);
END;
CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.rowid;
END;
CREATE TRIGGER messages_fts_au AFTER UPDATE OF content ON messages BEGIN
    UPDATE messages_fts SET content = new.content WHERE rowid = old.rowid;
END;
"#, r#"
-- What a Code session has done, for its sidebar icon: chat, edit, commit, branch or pr.
-- NULL until the UI has looked at the session's transcript.
ALTER TABLE code_sessions ADD COLUMN activity TEXT;
"#, r#"
-- Which coding agent runs the session (an AgentKind id), and its own model id for agents
-- that don't use Patchbay's models.
ALTER TABLE code_sessions ADD COLUMN agent TEXT NOT NULL DEFAULT 'grok';
ALTER TABLE code_sessions ADD COLUMN agent_model TEXT;
"#, r#"
-- Mesh sync (see src/mesh/sync.rs). `node_id` names this install; `seq` and `hlc` advance on every
-- local change; `applying` is 1 while remote changes are written, so triggers don't re-log them.
CREATE TABLE sync_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    node_id TEXT NOT NULL,
    seq INTEGER NOT NULL DEFAULT 0,
    hlc INTEGER NOT NULL DEFAULT 0,
    applying INTEGER NOT NULL DEFAULT 0
);
INSERT INTO sync_meta (id, node_id) VALUES (1, lower(hex(randomblob(16))));
-- One clock per synced cell: who wrote it last, and when. `col` '-' is a row tombstone.
CREATE TABLE sync_clock (
    tbl TEXT NOT NULL,
    pk TEXT NOT NULL,
    col TEXT NOT NULL,
    hlc INTEGER NOT NULL,
    origin TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY (tbl, pk, col)
) WITHOUT ROWID;
CREATE INDEX sync_clock_origin ON sync_clock(origin, seq);
-- Highest change seq received from each origin.
CREATE TABLE sync_vv (origin TEXT PRIMARY KEY, seq INTEGER NOT NULL);
-- Remote changes that could not be applied yet (e.g. their parent row hasn't arrived).
CREATE TABLE sync_parked (id INTEGER PRIMARY KEY, ops_json TEXT NOT NULL, created_at INTEGER NOT NULL);

-- Which node runs a Code session's agent, and a fencing token bumped on every handover.
ALTER TABLE code_sessions ADD COLUMN host_node TEXT;
ALTER TABLE code_sessions ADD COLUMN epoch INTEGER NOT NULL DEFAULT 0;
UPDATE code_sessions SET host_node = (SELECT node_id FROM sync_meta);

-- Mesh membership: signed admission (and removal) records.
CREATE TABLE mesh_members (
    node_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    sign_pub TEXT NOT NULL,
    noise_pub TEXT NOT NULL,
    mesh_id TEXT NOT NULL,
    approver TEXT NOT NULL,
    admitted_at INTEGER NOT NULL,
    sig TEXT NOT NULL,
    removed_by TEXT,
    removed_at INTEGER,
    removed_sig TEXT
);
-- Secrets (API keys, MCP secrets) sealed under the mesh data key; `account` is the keyring account.
CREATE TABLE mesh_secrets (
    account TEXT PRIMARY KEY,
    gen INTEGER NOT NULL,
    nonce TEXT NOT NULL,
    ct TEXT NOT NULL,
    digest TEXT NOT NULL
);
"#, r#"
-- A member's role: NULL for a full member, 'remote' for a phone that only drives others' work.
ALTER TABLE mesh_members ADD COLUMN role TEXT;
"#, r#"
-- Patchbay-owned approval policy for ACP permission prompts (ask / auto / always-approve).
-- Seeded from prefs on create; agents that don't expose this over ACP still honor it here.
ALTER TABLE code_sessions ADD COLUMN permission_mode TEXT NOT NULL DEFAULT 'default';
"#, r#"
-- When a chat or Code session was archived: out of the lists, kept, and restorable.
ALTER TABLE conversations ADD COLUMN archived_at INTEGER;
ALTER TABLE code_sessions ADD COLUMN archived_at INTEGER;
"#, r#"
-- 1 once someone named a Code session themselves: automatic titles leave it alone.
ALTER TABLE code_sessions ADD COLUMN title_manual INTEGER NOT NULL DEFAULT 0;
"#, r#"
-- How an Anthropic provider authenticates: stored API key, or Claude Code's subscription login.
ALTER TABLE providers ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'api_key';
"#, r#"
-- How the Code sidebar is laid out: user-made groups, which group each folder sits in, and the
-- manual order of both. `id` is `group:<uuid>` for a group or the folder's key for a folder;
-- `parent` is a group's id, or '' at the top; `pos` orders entries that share a parent.
CREATE TABLE sidebar_layout (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    parent TEXT NOT NULL DEFAULT '',
    pos INTEGER NOT NULL DEFAULT 0
);
"#, r#"
-- Preferences that follow the user across the mesh (`prefs::SYNCED`): one row per preference,
-- its value as JSON. The rest stay in the `preferences` setting, on each node.
CREATE TABLE ui_prefs (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#, r#"
-- Which Claude Code login a claude_login provider uses: a CLAUDE_CONFIG_DIR, NULL for the default.
-- Not synced: a path on one node means nothing on another.
ALTER TABLE providers ADD COLUMN claude_config_dir TEXT;
"#, r#"
-- The Code session whose agent created this one (`create_agent_session`), NULL when a person did.
ALTER TABLE code_sessions ADD COLUMN created_by TEXT;
"#, r#"
-- Which Grok login a grok_login provider uses: a Grok home directory (`$GROK_HOME`), NULL for the
-- default. Not synced: a path on one node means nothing on another.
ALTER TABLE providers ADD COLUMN grok_home TEXT;
"#, r#"
-- The NAMES of a provider's extra request headers and query parameters (JSON, `ExtraNames`), so
-- Settings can list them. The values are secrets and live only in the keyring. Not synced.
ALTER TABLE providers ADD COLUMN extra_names TEXT;
"#, r#"
-- When this session's current turn started (ms since epoch), NULL when no turn is running.
-- The continuous active set behind the graceful-close resume picker (pb-20261111-22): set when
-- a turn starts, cleared when it ends (done, error, user Stop), so a value left set means the
-- app died mid-turn — SIGKILL, crash and Force Quit included.
-- Not synced: turn liveness belongs to the node running the turn; a flag on one node means
-- nothing on another (a synced copy would pop the picker on every other node).
ALTER TABLE code_sessions ADD COLUMN active_turn_since INTEGER;
"#, r#"
-- Which Antigravity login a provider uses: its Gemini home directory (`$GEMINI_HOME`), NULL
-- for the default. Not synced: a path on one node means nothing on another.
ALTER TABLE providers ADD COLUMN gemini_home TEXT;
"#, r#"
-- Local, durable provenance for dispatched workers. Claim once before launching.
CREATE TABLE IF NOT EXISTS worker_spawn_provenance (
    session_id TEXT PRIMARY KEY REFERENCES code_sessions(id) ON DELETE CASCADE,
    claimed INTEGER NOT NULL DEFAULT 0 CHECK (claimed IN (0, 1))
);
CREATE TABLE IF NOT EXISTS session_launch_history (
    session_id TEXT PRIMARY KEY REFERENCES code_sessions(id) ON DELETE CASCADE,
    launched INTEGER NOT NULL CHECK (launched IN (0, 1))
);
"#, r#"
-- Search across Code sessions' saved transcripts (pb-20261203-03). Local and derived: rebuilt in the
-- background from `code_sessions.transcript_json` (transcript_search.rs), never synced. `transcript_rev`
-- counts writes to that cell (a trigger, so the window's save, a handoff and mesh sync all count, and
-- a same-size rewrite does too); `code_search_index.rev` is the one a session was indexed at, so a
-- missing or different entry is the whole definition of stale. Its `rid` is the FTS row. Deleting a
-- session drops both.
ALTER TABLE code_sessions ADD COLUMN transcript_rev INTEGER NOT NULL DEFAULT 0;
CREATE TRIGGER code_sessions_transcript_rev AFTER UPDATE OF transcript_json ON code_sessions BEGIN
    UPDATE code_sessions SET transcript_rev = transcript_rev + 1 WHERE id = new.id;
END;
CREATE VIRTUAL TABLE code_fts USING fts5(content);
CREATE TABLE code_search_index (
    rid INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL UNIQUE REFERENCES code_sessions(id) ON DELETE CASCADE,
    rev INTEGER NOT NULL
);
CREATE TRIGGER code_search_index_ad AFTER DELETE ON code_search_index BEGIN
    DELETE FROM code_fts WHERE rowid = old.rid;
END;
"#,
    // Member scope (a limit on a phone), signed into the record. NULL = unscoped.
    "ALTER TABLE mesh_members ADD COLUMN scope TEXT;",
    // Who made a session or conversation, as a namespaced key (`phone:<node_id>`; `web:<host>:<device>`
    // later). NULL = nobody a scoped phone can name (everything made before scopes).
    "ALTER TABLE code_sessions ADD COLUMN owner_member TEXT;",
    "ALTER TABLE conversations ADD COLUMN owner_member TEXT;",
    // Who uploaded an attachment: what lets a scoped phone use a file it uploaded before the message
    // that carries it exists.
    "ALTER TABLE attachments ADD COLUMN owner_member TEXT;",
    // Why an agent created a session: NULL = an ordinary child, `successor` = a desk's replacement for
    // itself (does not count toward the creator's live cap; at most one unarchived per creator).
    // Not mesh-synced, like `created_by`.
    "ALTER TABLE code_sessions ADD COLUMN created_purpose TEXT;",
    // The root desk of a successor chain (the first desk's id), set on a successor when it is created and
    // kept if `created_by` is later cleared. Local, not mesh-synced. At most 2 unarchived desks per lineage.
    "ALTER TABLE code_sessions ADD COLUMN lineage TEXT;",
    // Mesh-synced, ADVISORY worker provenance (pb-20261124-09): "this session was created as a worker", so a
    // computer that takes the session over can recognise it. Presence only; `recorded_at` exists because a
    // synced row needs one synced cell, and nothing reads it. Read ONLY by `classify_worker` (teams/dispatch.rs)
    // and nothing that grants authority (cap, depth, mode ceiling, successor checks, messaging): a source-scan
    // test enforces it. Not the local `worker_spawn_provenance` (its `claimed` bit stays local).
    r#"
CREATE TABLE IF NOT EXISTS worker_provenance_synced (
    session_id TEXT PRIMARY KEY REFERENCES code_sessions(id) ON DELETE CASCADE,
    recorded_at INTEGER NOT NULL
);
INSERT OR IGNORE INTO worker_provenance_synced(session_id, recorded_at)
    SELECT p.session_id, CAST(strftime('%s','now') AS INTEGER) * 1000 FROM worker_spawn_provenance p;
"#,
    // Standalone session roles (pb-20261117-04): a mesh-synced library of named prompts, and the role a
    // session was started with. `role_id` is a label only: it never grants authority and never picks a
    // takeover target. Distinct from the Teams role tables in teams.db.
    r#"
CREATE TABLE IF NOT EXISTS role_library (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    prompt TEXT NOT NULL,
    takeover INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
);
"#,
    "ALTER TABLE code_sessions ADD COLUMN role_id TEXT;",
    // Scheduled tasks and their runs (scheduler.rs). Local to this node and never synced (not in
    // `mesh::sync::TABLES`): a task is an unattended execution grant made on one computer.
    // `next_run_at` and the run row are written in one transaction before anything is spawned.
    r#"
CREATE TABLE scheduled_tasks (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    prompt TEXT NOT NULL,
    agent TEXT NOT NULL,
    model_ref TEXT,
    cwd TEXT NOT NULL,
    cadence_json TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    next_run_at INTEGER NOT NULL,
    confirmed_digest TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE scheduled_runs (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES scheduled_tasks(id) ON DELETE CASCADE,
    scheduled_for INTEGER NOT NULL,
    started_at INTEGER,
    ended_at INTEGER,
    state TEXT NOT NULL CHECK (state IN
        ('starting', 'running', 'done', 'failed', 'blocked', 'timed_out', 'skipped', 'interrupted', 'missed')),
    reason TEXT,
    session_id TEXT,
    tool TEXT,
    args_json TEXT,
    missed_last INTEGER,
    missed_count INTEGER
);
CREATE INDEX scheduled_runs_task ON scheduled_runs(task_id, scheduled_for);
CREATE INDEX scheduled_runs_session ON scheduled_runs(session_id);
"#,
    // The opaque local ChatGPT registration a chatgpt_login provider signs in with (pb-20261121-04). Local, not
    // mesh-synced: a row that arrives from another computer has none here, so it is "not signed in here".
    "ALTER TABLE providers ADD COLUMN chatgpt_registration_id TEXT;",
    // Set only when this computer's user started the session from the Patchbay window (pb-20261121-04 fence).
    // Local, not mesh-synced. NULL for every other start (mesh, phone, browser, CLI, agent, scheduler, fork).
    "ALTER TABLE code_sessions ADD COLUMN chatgpt_local_start INTEGER;",
    // The ChatGPT sign-in model this computer's window chose for the session (its create, or a switch that passed
    // the fence); NULL after any switch away. Local, not mesh-synced: a model_ref written by a peer never sets it.
    "ALTER TABLE code_sessions ADD COLUMN chatgpt_model_ref TEXT;",
    // Grok Bot conversations (docs/design/grok-bot.md): a chat whose messages come from a remote Grok Bot
    // thread instead of a provider. `kind` and `gbot_target` sync, so every node shows the conversation
    // correctly; `gbot_cursor` (the last thread entry this node read) stays local, like providers' local paths.
    "ALTER TABLE conversations ADD COLUMN kind TEXT NOT NULL DEFAULT 'llm';
     ALTER TABLE conversations ADD COLUMN gbot_target TEXT;
     ALTER TABLE conversations ADD COLUMN gbot_cursor TEXT;",
    // Optional per-role session defaults (pb-20261117-05). Additive: an existing role keeps NULL (= no
    // default), so nothing is invented for it. `agent` is an AgentKind id and `model_ref` a model id; a
    // stale model id is kept as saved and surfaced, never swapped for another model.
    "ALTER TABLE role_library ADD COLUMN agent TEXT;
     ALTER TABLE role_library ADD COLUMN model_ref TEXT;",
    // Per-session Teams state (pb-20261110-19) for the sessions API `teams` field. Written from
    // teams.db when membership changes, and mesh-synced so a peer can report a remote session's team.
    r#"
CREATE TABLE IF NOT EXISTS session_team_state (
    session_id TEXT PRIMARY KEY REFERENCES code_sessions(id) ON DELETE CASCADE,
    team_id TEXT NOT NULL,
    team_name TEXT NOT NULL,
    seat TEXT NOT NULL,
    role TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#,
    // A session has been given a user message (pb-20261216-25). Local, not synced: written where the
    // prompt is delivered, so "Set role..." can refuse a session that already has history without
    // reading its transcript. A session prompted before this table existed has no row.
    r#"
CREATE TABLE IF NOT EXISTS session_prompted (
    session_id TEXT PRIMARY KEY REFERENCES code_sessions(id) ON DELETE CASCADE,
    at INTEGER NOT NULL
);
"#,
    // Which Anthropic profile (`ant auth login`, or Claude Code's keyless Console sign-in) an anthropic_profile
    // provider uses: its config directory (`ANTHROPIC_CONFIG_DIR`, NULL for the default) and profile name (NULL
    // for the directory's active profile). Local, not mesh-synced: a path on one node means nothing on another.
    "ALTER TABLE providers ADD COLUMN anthropic_config_dir TEXT; ALTER TABLE providers ADD COLUMN anthropic_profile TEXT;",
    // Agent messages waiting for their session's usage limit to reset (held.rs). Local to the session's
    // host and never synced: exactly one computer may deliver one. Times are Unix ms.
    r#"
CREATE TABLE held_messages (
    id TEXT PRIMARY KEY,               -- message id, reused as the prompt id
    target_session_id TEXT NOT NULL,   -- no foreign key: a deleted target must still be reported
    source_node TEXT NOT NULL,
    source_session_id TEXT NOT NULL,
    body TEXT NOT NULL,                -- cleared once the row ended
    notice_title TEXT,                 -- set for Patchbay's own notice: the title of the session it is about
    held_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,   -- failed releases
    reholds INTEGER NOT NULL DEFAULT 0,    -- turns that hit a limit again
    state TEXT NOT NULL CHECK (state IN ('held', 'delivering', 'delivered', 'dropped', 'cancelled')),
    reason TEXT,
    ended_at INTEGER
);
CREATE INDEX held_messages_target ON held_messages(target_session_id, state, held_at);
"#,
    // Scan stale revisions and list sessions without reading transcript pages.
    // Add any new column selected by LIST_CODE_SESSIONS to code_sessions_list too.
    r#"
CREATE INDEX code_sessions_search_rev ON code_sessions(id, transcript_rev) WHERE transcript_json IS NOT NULL;
CREATE INDEX code_sessions_list ON code_sessions(updated_at DESC, id, cwd, acp_session_id, title, model_ref, created_at, pinned,
    activity, agent, agent_model, host_node, epoch, permission_mode, archived_at, title_manual, created_by, role_id);
"#,
];

/// The database version just before the migration containing `sql`.
#[cfg(test)]
pub(crate) fn migration_index(sql: &str) -> usize {
    MIGRATIONS.iter().position(|m| m.contains(sql)).expect("such a migration")
}

/// Bring the database to the end of `migrations`. Each one commits together with its `user_version`, so
/// one that fails or is interrupted leaves nothing behind and the next start runs it from its beginning.
fn migrate(conn: &mut Connection, migrations: &[&str]) -> Result<()> {
    let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map(|v| v as usize);
    // Without the write lock first: opening a current database must not wait for a writer.
    while version(conn)? < migrations.len() {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Again under the lock: another process may have run this one while we waited.
        let at = version(&tx)?;
        if let Some(sql) = migrations.get(at) {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (at + 1) as i64)?;
        }
        tx.commit()?;
    }
    Ok(())
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
    Gemini,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenaiChat => "openai_chat",
            Self::OpenaiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "openai_responses" => Self::OpenaiResponses,
            "anthropic" => Self::Anthropic,
            "gemini" => Self::Gemini,
            _ => Self::OpenaiChat,
        }
    }
}

/// `Db::chatgpt_provenance`: (local start by the window, `created_by`, `owner_member`).
pub type Provenance = (bool, Option<String>, Option<String>);

/// `code_sessions` rows whose agent runs on the model `?1` (`AgentKind::uses_patchbay_models`).
const RUNS_ON_MODEL: &str = "model_ref = ?1 AND agent IN ('patchbay', 'grok')";

/// A Code session that runs on a model (`Db::sessions_on_model`).
#[derive(Debug, Clone)]
pub struct ModelSession {
    pub id: String,
    pub title: String,
    pub host_node: Option<String>,
    pub archived: bool,
}

/// `Db::chatgpt_models`: (the ChatGPT model this window chose, the stored `model_ref`).
pub type ChosenAndStored = (Option<String>, Option<String>);

/// How a provider supplies credentials for Chat sampling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    ApiKey,
    /// Reuse Claude Code's subscription OAuth token from `~/.claude/.credentials.json`.
    ClaudeLogin,
    /// Reuse Grok Build's subscription OAuth token from `~/.grok/auth.json`.
    GrokLogin,
    /// Reuse Antigravity's subscription OAuth token from its Gemini home.
    AntigravityLogin,
    /// An Anthropic profile's short-lived Console OAuth token (`ant auth login`, or Claude Code's keyless Console
    /// sign-in), from `<ANTHROPIC_CONFIG_DIR>/credentials/<profile>.json`. For workspaces that allow no API keys,
    /// such as a Cyber Verification Program grant.
    AnthropicProfile,
    /// Patchbay's own Sign in with ChatGPT (`chatgpt_auth`), on an OpenAI Responses provider. The row holds only
    /// this mode; the registration id is a local-only column.
    ChatgptLogin,
}

impl AuthMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::ClaudeLogin => "claude_login",
            Self::GrokLogin => "grok_login",
            Self::AntigravityLogin => "antigravity_login",
            Self::AnthropicProfile => "anthropic_profile",
            Self::ChatgptLogin => "chatgpt_login",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "claude_login" => Self::ClaudeLogin,
            "grok_login" => Self::GrokLogin,
            "antigravity_login" => Self::AntigravityLogin,
            "anthropic_profile" => Self::AnthropicProfile,
            "chatgpt_login" => Self::ChatgptLogin,
            _ => Self::ApiKey,
        }
    }
}

/// The names of a provider's extra request headers and query parameters. Names are not secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraNames {
    #[serde(default)]
    pub headers: Vec<String>,
    #[serde(default)]
    pub query: Vec<String>,
}

impl ExtraNames {
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty() && self.query.is_empty()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    /// True when an API key is stored (keyring or inline fallback). The key itself never leaves Rust.
    #[serde(default)]
    pub has_key: bool,
    #[serde(default)]
    pub auth_mode: AuthMode,
    /// For `ClaudeLogin`: the Claude Code config directory whose login to use (`None`: `~/.claude`).
    #[serde(default)]
    pub claude_config_dir: Option<String>,
    /// For `GrokLogin`: the Grok home directory whose login to use (`None`: `$GROK_HOME`, else `~/.grok`).
    #[serde(default)]
    pub grok_home: Option<String>,
    /// For `AntigravityLogin`: the Gemini home whose login to use (`None`: `$GEMINI_HOME`, else `~/.gemini`).
    #[serde(default)]
    pub gemini_home: Option<String>,
    /// For `AnthropicProfile`: the Anthropic config directory (`None`: `$ANTHROPIC_CONFIG_DIR`, else the default).
    #[serde(default)]
    pub anthropic_config_dir: Option<String>,
    /// For `AnthropicProfile`: the profile name (`None`: the directory's active profile).
    #[serde(default)]
    pub anthropic_profile: Option<String>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &patchbay_llm::url_for_errors(&self.base_url))
            .field("has_key", &self.has_key)
            .field("auth_mode", &self.auth_mode)
            .field("claude_config_dir", &self.claude_config_dir)
            .field("grok_home", &self.grok_home)
            .field("gemini_home", &self.gemini_home)
            .field("anthropic_config_dir", &self.anthropic_config_dir)
            .field("anthropic_profile", &self.anthropic_profile)
            .finish()
    }
}

#[cfg(test)]
mod provider_debug_tests {
    use super::*;

    #[test]
    fn provider_debug_redacts_url_but_preserves_storage() {
        let base = "https://USERSECRET:PASSSECRET@example.test/v1?key=QUERYSECRET#FRAGMENTSECRET";
        let provider = Provider {
            id: "provider".into(), name: "Provider".into(), kind: ProviderKind::OpenaiChat,
            base_url: base.into(), has_key: true, auth_mode: AuthMode::ApiKey,
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        for shown in [format!("{provider:?}"), format!("{provider:#?}")] {
            for secret in ["USERSECRET", "PASSSECRET", "QUERYSECRET", "FRAGMENTSECRET"] {
                assert!(!shown.contains(secret), "URL credential leaked into Provider Debug");
            }
            assert!(shown.contains("https://example.test/v1"));
        }
        assert_eq!(provider.base_url, base);
        assert_eq!(serde_json::to_value(&provider).unwrap()["baseUrl"], base, "storage is unchanged");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub display_name: String,
    pub vision: bool,
    pub context_window: Option<i64>,
    #[serde(default)]
    pub params: ModelParams,
    /// Read-time diagnostic, computed locally; never trusted from a synced model row.
    #[serde(default, skip_deserializing)]
    pub params_error: Option<String>,
}

impl Model {
    fn params_error_message(&self, reason: &str) -> String {
        format!("Model \"{}\" has invalid parameters: {reason}", self.display_name)
    }

    /// Shared by catalog reads and request construction, including newly added parameters.
    pub fn validate_params(&self, format: patchbay_llm::WireFormat) -> Result<()> {
        if let Some(error) = &self.params_error {
            anyhow::bail!("{error}");
        }
        self.params.validate(format).map_err(|reason| anyhow::anyhow!(self.params_error_message(&reason)))
    }
}

/// Optional per-model request parameters and user-entered pricing. `None` = provider default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelParams {
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    /// none | minimal | low | medium | high | xhigh | max
    pub reasoning_effort: Option<String>,
    /// Responses API only: none | auto | concise | detailed
    pub reasoning_summary: Option<String>,
    /// Code agent: compact the conversation when context reaches this percentage.
    pub auto_compact_percent: Option<u8>,
    /// Code agent: never compact past this many context tokens. 0 = no cap.
    pub auto_compact_cap: Option<u64>,
    /// Chat Completions only: send earlier reasoning back as `reasoning_content`. `None` = on;
    /// turn it off for a server that rejects the field.
    pub send_reasoning: Option<bool>,
    /// Cap on thinking tokens per reply, sent as `reasoning_budget_tokens` on Chat Completions and
    /// Responses to servers other than OpenAI's (Gufo, llama.cpp). Other formats ignore it.
    pub reasoning_budget: Option<u32>,
    /// Fields merged into the top level of every request body, for parameters Patchbay has no
    /// setting for (`top_k`, `min_p`, `presence_penalty`, `chat_template_kwargs`...). Objects merge
    /// one level deep; other values replace Patchbay's.
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    /// At most this many requests at once to this model's server (its base URL), across all
    /// sessions and subagents. `None` = no limit. A local server on one GPU wants 1 or 2.
    pub max_concurrent: Option<u32>,
    /// Send the session id as `prompt_cache_key` (Chat Completions and Responses). `None` = on;
    /// turn it off for a server that rejects unknown fields.
    pub send_cache_key: Option<bool>,
    pub pricing: Pricing,
}

/// The path of the first key in an extra body, at any depth (arrays of objects included), whose name
/// reads as a credential: `api_key`, `Authorization`, `chat_template_kwargs.access_token`, `a[0].secret`.
/// The extra body is saved with the model and synced to every computer, so it must not hold keys.
///
/// Matched by WORD, not by substring: a name is split at `_`, `-`, `.`, spaces, digit-to-capital and
/// lower-to-upper case changes (`apiKey` is `api` `key`, `APIKey` is `API` `Key`, `v2Token` is `v2`
/// `token`), lowercased, trailing digits dropped (`token2` is `token`), and refused when a word is
/// `token`, `secret(s)`, `password(s)`, `passwd`, `bearer`, `authorization`, `credential(s)` or `apikey`,
/// or two words in a row are `api`/`private`/`access` and `key(s)` (a word that merely ends in `api`
/// counts, for `XAPIKey`). So `max_tokens`, `budget_tokens`, `reasoning_budget_tokens` and `top_k` pass
/// (`tokens` is not `token`), and so do `tokenizer` and `author`. Only names are read: a key hidden in a
/// string value is not seen, and names such as `passphrase`, `pwd`, `jwt`, `cookie`, `session_key` and
/// `auth` are not on the list.
fn secret_key_path(extra: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    secret_path_in_map(extra, "")
}

fn secret_path_in_map(map: &serde_json::Map<String, serde_json::Value>, path: &str) -> Option<String> {
    map.iter().find_map(|(k, v)| {
        let here = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
        if is_secret_name(k) { Some(here) } else { secret_path_in(v, &here) }
    })
}

fn secret_path_in(v: &serde_json::Value, path: &str) -> Option<String> {
    match v {
        serde_json::Value::Object(m) => secret_path_in_map(m, path),
        serde_json::Value::Array(a) => a.iter().enumerate().find_map(|(i, v)| secret_path_in(v, &format!("{path}[{i}]"))),
        _ => None,
    }
}

fn is_secret_name(name: &str) -> bool {
    const WORDS: &[&str] =
        &["token", "secret", "secrets", "password", "passwords", "passwd", "bearer", "authorization", "credential", "credentials", "apikey"];
    let words: Vec<String> = name_words(name).into_iter().map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned()).collect();
    words.iter().any(|w| WORDS.contains(&w.as_str()))
        || words.windows(2).any(|p| {
            (p[0].ends_with("api") || p[0] == "private" || p[0] == "access") && (p[1] == "key" || p[1] == "keys")
        })
}

/// A name's words, lowercased: split at anything not a letter or digit and where a capital starts a
/// word (after a lowercase letter or a digit, or before the lowercase tail of `APIKey`).
fn name_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let after_lower = i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit());
        let acronym_tail = i > 0 && chars[i - 1].is_uppercase() && chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (after_lower || acronym_tail) && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// USD per 1M tokens, used to estimate cost when the provider reports none.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Pricing {
    pub input: Option<f64>,
    pub cached_input: Option<f64>,
    pub cache_write: Option<f64>,
    pub output: Option<f64>,
}

impl ModelParams {
    pub fn reasoning_effort(&self) -> Option<patchbay_llm::Effort> {
        patchbay_llm::Effort::parse(self.reasoning_effort.as_deref()?)
    }

    pub fn reasoning_summary(&self) -> Option<patchbay_llm::Summary> {
        patchbay_llm::Summary::parse(self.reasoning_summary.as_deref()?)
    }

    /// Reject values providers would refuse, so mistakes surface in Settings, not mid-chat.
    pub fn validate(&self, format: patchbay_llm::WireFormat) -> std::result::Result<(), String> {
        if let Some(t) = self.temperature
            && !(0.0..=2.0).contains(&t)
        {
            return Err("temperature must be between 0 and 2".into());
        }
        if let Some(p) = self.top_p
            && !(0.0..=1.0).contains(&p)
        {
            return Err("top P must be between 0 and 1".into());
        }
        if self.max_output_tokens == Some(0) {
            return Err("max output tokens must be positive".into());
        }
        if let Some(b) = self.reasoning_budget
            && b > i32::MAX as u32
        {
            return Err("reasoning budget is too large".into());
        }
        if let Some(n) = self.max_concurrent
            && !(1..=64).contains(&n)
        {
            return Err("concurrent requests must be between 1 and 64".into());
        }
        if let Some(extra) = &self.extra_body {
            let reserved = patchbay_llm::wire::reserved_body_fields(format);
            if let Some(k) = extra.keys().find(|k| reserved.contains(&k.as_str())) {
                return Err(format!("extra body field {k} is set by Patchbay and can't be overridden"));
            }
            if let Some(path) = secret_key_path(extra) {
                // The path is the user's own text (a key typed as a name would be echoed): bound it.
                let path = if path.chars().count() > 80 { format!("{}…", path.chars().take(80).collect::<String>()) } else { path };
                return Err(format!(
                    "extra body field {path} looks like a credential. The extra body is synced to your other computers, so keys don't belong here: use the provider's API key or header fields, which are kept in the keychain"
                ));
            }
            if serde_json::to_string(extra).map_or(0, |s| s.len()) > 16_384 {
                return Err("extra body must be under 16 KB".into());
            }
        }
        if let Some(p) = self.auto_compact_percent
            && !(10..=99).contains(&p)
        {
            return Err("auto-compact threshold must be between 10 and 99%".into());
        }
        if let Some(c) = self.auto_compact_cap
            && c != 0
            && !(1_000..=100_000_000).contains(&c)
        {
            return Err("auto-compact cap must be between 1000 and 100000000 tokens, or 0 for no cap".into());
        }
        if self.reasoning_effort.is_some() && self.reasoning_effort().is_none() {
            return Err("unknown reasoning effort".into());
        }
        if self.reasoning_summary.is_some() && self.reasoning_summary().is_none() {
            return Err("unknown reasoning summary".into());
        }
        let p = &self.pricing;
        if [p.input, p.cached_input, p.cache_write, p.output]
            .iter()
            .flatten()
            .any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err("prices must be zero or positive".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub model_ref: Option<String>,
    pub system_prompt: Option<String>,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// When it was archived (unix ms); archived chats stay out of the lists until restored.
    pub archived_at: Option<i64>,
    /// `"llm"` (a provider's model) or `"gbot"` (a Grok Bot thread; docs/design/grok-bot.md).
    pub kind: String,
    /// For a `"gbot"` conversation: the bot or group its messages come from.
    pub gbot_target: Option<String>,
    /// The last thread entry this node has read, as `gbot thread --after` returned it. The
    /// delta cursor: node-local like a provider's path, so it never syncs.
    #[serde(skip)]
    pub gbot_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    /// "image" | "text" | "pdf"
    pub kind: String,
    pub size: i64,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub reasoning: Option<String>,
    pub model_ref: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub attachments: Vec<Attachment>,
    /// Token usage of this assistant reply (`usage::Tokens`).
    pub usage: Option<serde_json::Value>,
    pub parent_id: Option<String>,
    /// This message and its alternatives (same parent and role), oldest first.
    pub sibling_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServer {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// `McpConfig` with secret values blanked; secrets live in the keyring.
    pub config: serde_json::Value,
}

/// One row of the Code sidebar's layout: a group or a folder, and where it sits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarEntry {
    /// `group:<id>` for a group, or the folder's key.
    pub key: String,
    /// `group` or `folder`.
    pub kind: String,
    /// A group's name; empty for a folder.
    #[serde(default)]
    pub name: String,
    /// The key of the group this entry is in; empty at the top level.
    #[serde(default)]
    pub parent: String,
    /// Order among entries with the same parent, lowest first.
    pub pos: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRule {
    pub id: String,
    /// Folder the rule applies to; `*` means every folder.
    pub cwd: String,
    /// ACP tool kind (`edit`, `execute`, `read`, …).
    pub tool_kind: String,
    /// For `execute`: command prefix; empty matches any call of this kind.
    pub pattern: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    pub id: String,
    pub name: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub conversation_id: String,
    pub conversation_title: String,
    pub message_id: String,
    pub role: String,
    /// Snippet with matches wrapped in \u{1}…\u{2}.
    pub snippet: String,
    pub created_at: i64,
}

/// One Code session whose saved transcript matches a search.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeSearchHit {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    /// Snippet with matches wrapped in \u{1}…\u{2}.
    pub snippet: String,
    pub updated_at: i64,
}

/// Hits, and how many sessions the background indexer has yet to read (so a search made while it
/// is still catching up can say so).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeSearch {
    pub hits: Vec<CodeSearchHit>,
    pub pending: i64,
}

/// A session whose index entry is missing or out of date.
pub struct StaleCodeSearch {
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatUsageRow {
    /// Local calendar day, `YYYY-MM-DD`.
    pub day: String,
    pub model_ref: Option<String>,
    pub replies: i64,
    pub usage: crate::usage::Tokens,
}

/// One session's Teams state (`session_team_state`): the team it fills a seat on, and that seat's role.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionTeamState {
    pub team_id: String,
    pub team_name: String,
    pub seat: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeUsageRow {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub model_ref: Option<String>,
    /// `AgentKind` id: only Grok Build runs on `model_ref`; other agents bring their own model.
    pub agent: String,
    pub agent_model: Option<String>,
    pub updated_at: i64,
    pub usage: crate::usage::Tokens,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeSession {
    pub id: String,
    pub cwd: String,
    pub acp_session_id: Option<String>,
    pub title: String,
    pub model_ref: Option<String>,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub activity: Option<String>,
    /// `AgentKind` id of the agent that runs this session.
    pub agent: String,
    /// The agent's own model id, for agents that keep their own model list.
    pub agent_model: Option<String>,
    /// Node running this session's agent.
    pub host_node: Option<String>,
    /// Bumped on every handover between nodes.
    pub epoch: i64,
    /// Ask / auto / always-approve: Patchbay answers ACP permission prompts for this session.
    pub permission_mode: String,
    /// When it was archived (unix ms): its agent stopped, out of the lists until restored.
    pub archived_at: Option<i64>,
    /// Someone named it: automatic titles leave it alone until "Auto-retitle".
    pub title_manual: bool,
    /// The Code session whose agent created this one; None when a person did.
    #[serde(default)]
    pub created_by: Option<String>,
    /// The library role this session was started with (a label only; the role may since be deleted).
    #[serde(default)]
    pub role_id: Option<String>,
}

/// One entry of the standalone role library (`role_library`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryRole {
    pub id: String,
    pub name: String,
    pub prompt: String,
    /// A takeover role: New Session also asks which running session this one replaces.
    pub takeover: bool,
    /// Optional defaults for a session started from this role: an agent id and a model id. NULL = no default.
    pub agent: Option<String>,
    pub model_ref: Option<String>,
    pub updated_at: i64,
}

/// `code_sessions.created_purpose` of a desk's own successor (see `create_agent_session`).
pub const PURPOSE_SUCCESSOR: &str = "successor";

/// Values `code_sessions.activity` may hold.
pub const CODE_ACTIVITIES: &[&str] = &["chat", "edit", "commit", "branch", "pr"];

/// Values `code_sessions.permission_mode` may hold.
pub const PERMISSION_MODES: &[&str] = &["default", "auto", "always-approve"];

/// How loose a mode is; an unknown one counts as the strictest.
fn mode_rank(mode: &str) -> usize {
    PERMISSION_MODES.iter().position(|m| *m == mode).unwrap_or(0)
}

/// What saving an approval mode did (`Db::set_code_session_permission_mode`).
#[derive(Debug)]
pub struct ModeChange {
    pub previous: String,
    /// The session's count of mode writes with this one.
    write: u64,
    /// The created sessions, at any depth, whose saved mode this lowered.
    pub lowered: Vec<String>,
    /// The created sessions whose agent has to be brought in line with its saved mode: after a
    /// lowering all of them, since a strict row doesn't prove that a running agent follows it.
    pub check: Vec<String>,
}

impl Db {
    /// Tests only: close the database FILE while the `Db` itself stays alive. The app state and the
    /// mesh hold each other (the mesh's RPC handler owns the app state), so a test node's `Db` is
    /// never freed and its file connection, with the WAL, stays open for the life of the process:
    /// harmless on Unix, but Windows will not delete the folder around an open file. Swapping in an
    /// in-memory connection drops the file connection (the last one closes and removes the WAL).
    #[cfg(test)]
    pub fn release_files(&self) {
        if let Ok(mem) = Connection::open_in_memory() {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = mem;
        }
    }

    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        // Set first: the statements below may wait on another connection (a second process, a test's
        // second `Db`), and must wait a known time, not whatever the driver defaults to.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let had_ui_prefs = conn
            .query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ui_prefs'", [], |_| Ok(()))
            .optional()?
            .is_some();
        migrate(&mut conn, MIGRATIONS)?;
        crate::mesh::sync::install(&conn)?;
        if !had_ui_prefs {
            crate::prefs::seed_synced(&conn)?;
        }
        Ok(Self(Mutex::new(conn), Mutex::default()))
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Raw access for the mesh sync engine.
    pub(crate) fn with_conn<R>(&self, f: impl FnOnce(&mut Connection) -> R) -> R {
        f(&mut self.conn())
    }

    /// This install's mesh node id.
    pub fn node_id(&self) -> String {
        self.conn()
            .query_row("SELECT node_id FROM sync_meta", [], |r| r.get(0))
            .unwrap_or_default()
    }

    // ---- providers ----

    pub fn list_providers(&self) -> Result<Vec<(Provider, Option<String>)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, base_url, inline_key, auth_mode, claude_config_dir, grok_home, gemini_home, anthropic_config_dir, anthropic_profile
             FROM providers ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                Provider {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    kind: ProviderKind::parse(&r.get::<_, String>(2)?),
                    base_url: r.get(3)?,
                    has_key: false,
                    auth_mode: AuthMode::parse(&r.get::<_, String>(5)?),
                    claude_config_dir: r.get(6)?,
                    grok_home: r.get(7)?,
                    gemini_home: r.get(8)?,
                    anthropic_config_dir: r.get(9)?,
                    anthropic_profile: r.get(10)?,
                },
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_provider(&self, id: &str) -> Result<Option<(Provider, Option<String>)>> {
        Ok(self.list_providers()?.into_iter().find(|(p, _)| p.id == id))
    }

    pub fn upsert_provider(&self, p: &Provider, inline_key: Option<&str>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO providers (id, name, kind, base_url, inline_key, created_at, auth_mode, claude_config_dir, grok_home, gemini_home,
               anthropic_config_dir, anthropic_profile)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET name = ?2, kind = ?3, base_url = ?4,
               inline_key = COALESCE(?5, inline_key), auth_mode = ?7, claude_config_dir = ?8, grok_home = ?9, gemini_home = ?10,
               anthropic_config_dir = ?11, anthropic_profile = ?12",
            params![
                p.id,
                p.name,
                p.kind.as_str(),
                p.base_url,
                inline_key,
                now_ms(),
                p.auth_mode.as_str(),
                p.claude_config_dir,
                p.grok_home,
                p.gemini_home,
                p.anthropic_config_dir,
                p.anthropic_profile
            ],
        )?;
        Ok(())
    }

    pub fn clear_inline_key(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE providers SET inline_key = NULL WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The names of a provider's extra headers and query parameters (never their values).
    pub fn provider_extra_names(&self, id: &str) -> Result<ExtraNames> {
        let json: Option<String> = self
            .conn()
            .query_row("SELECT extra_names FROM providers WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default())
    }

    pub fn set_provider_extra_names(&self, id: &str, names: &ExtraNames) -> Result<()> {
        let json = (!names.is_empty()).then(|| serde_json::to_string(names)).transpose()?;
        self.conn().execute("UPDATE providers SET extra_names = ?2 WHERE id = ?1", params![id, json])?;
        Ok(())
    }

    /// Code sessions pinned to one of the provider's models (its models go with it), and how many of them are archived.
    pub fn sessions_on_provider(&self, provider_id: &str) -> Result<(i64, i64)> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*), COALESCE(SUM(archived_at IS NOT NULL), 0) FROM code_sessions
             WHERE model_ref IN (SELECT id FROM models WHERE provider_id = ?1)",
            [provider_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn delete_provider(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM providers WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- models ----

    pub fn list_models(&self) -> Result<Vec<Model>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.provider_id, m.model_id, m.display_name, m.vision, m.context_window,
                    m.params_json, p.kind
             FROM models m JOIN providers p ON p.id = m.provider_id
             ORDER BY p.created_at, m.display_name",
        )?;
        let rows = stmt.query_map([], |r| {
            let raw = r.get::<_, Option<String>>(6)?;
            let (params, parse_error) = match raw {
                None => (ModelParams::default(), None),
                Some(json) => match serde_json::from_str(&json) {
                    Ok(params) => (params, None),
                    // Do not echo the JSON or serde's offending value in a user-visible error.
                    Err(_) => (ModelParams::default(), Some("parameters JSON is malformed or has invalid types")),
                },
            };
            let mut model = Model {
                id: r.get(0)?,
                provider_id: r.get(1)?,
                model_id: r.get(2)?,
                display_name: r.get(3)?,
                vision: r.get::<_, i64>(4)? != 0,
                context_window: r.get(5)?,
                params,
                params_error: None,
            };
            model.params_error = match parse_error {
                Some(reason) => Some(model.params_error_message(reason)),
                None => model.validate_params(crate::providers::wire_format(&ProviderKind::parse(&r.get::<_, String>(7)?)))
                    .err().map(|error| error.to_string()),
            };
            Ok(model)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_model(&self, id: &str) -> Result<Option<Model>> {
        Ok(self.list_models()?.into_iter().find(|m| m.id == id))
    }

    pub fn upsert_model(&self, m: &Model) -> Result<()> {
        self.conn().execute(
            "INSERT INTO models (id, provider_id, model_id, display_name, vision, context_window,
                                 params_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET model_id = ?3, display_name = ?4, vision = ?5,
               context_window = ?6, params_json = ?7",
            params![
                m.id,
                m.provider_id,
                m.model_id,
                m.display_name,
                m.vision as i64,
                m.context_window,
                serde_json::to_string(&m.params)?
            ],
        )?;
        Ok(())
    }

    pub fn delete_model(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM models WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The Code sessions that run on `model_id`, archived ones included. Other agents bring their own model: their
    /// `model_ref` is only the default of the day they were made, so they don't use it.
    pub fn sessions_on_model(&self, model_id: &str) -> Result<Vec<ModelSession>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, title, host_node, archived_at IS NOT NULL FROM code_sessions WHERE {RUNS_ON_MODEL} ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([model_id], |r| {
            Ok(ModelSession { id: r.get(0)?, title: r.get(1)?, host_node: r.get(2)?, archived: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Delete `old_id` and move the sessions other computers host from it to `replacement_id`, in one transaction.
    /// A session hosted here must have been switched before (`code_set_model_local`: the ChatGPT fence), and nothing
    /// is moved to a ChatGPT sign-in model from here (`to_chatgpt`): a session left on `old_id` then refuses it all.
    pub fn repoint_and_delete_model(&self, old_id: &str, replacement_id: &str, to_chatgpt: bool) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let replacement: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM models WHERE id = ?1 AND id <> ?2)",
            params![replacement_id, old_id],
            |r| r.get(0),
        )?;
        if !replacement {
            anyhow::bail!("the replacement model was not found");
        }
        let left: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM code_sessions WHERE {RUNS_ON_MODEL}
                 AND (?2 OR host_node IS NULL OR host_node IS (SELECT node_id FROM sync_meta))"
            ),
            params![old_id, to_chatgpt],
            |r| r.get(0),
        )?;
        if left > 0 {
            anyhow::bail!("{left} more session{} started using it; try again", if left == 1 { "" } else { "s" });
        }
        tx.execute(&format!("UPDATE code_sessions SET model_ref = ?2 WHERE {RUNS_ON_MODEL}"), params![old_id, replacement_id])?;
        if tx.execute("DELETE FROM models WHERE id = ?1", [old_id])? == 0 {
            anyhow::bail!("the model was not found");
        }
        tx.commit()?;
        Ok(())
    }

    // ---- conversations ----

    pub fn list_conversations(&self) -> Result<Vec<Conversation>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, title, model_ref, system_prompt, created_at, updated_at, pinned, archived_at,
                    kind, gbot_target, gbot_cursor
             FROM conversations ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], map_conversation)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, title, model_ref, system_prompt, created_at, updated_at, pinned, archived_at,
                        kind, gbot_target, gbot_cursor
                 FROM conversations WHERE id = ?1",
                [id],
                map_conversation,
            )
            .optional()?)
    }

    pub fn attachment_owner(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT owner_member FROM attachments WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    pub fn set_attachment_owner(&self, id: &str, owner: &str) -> Result<()> {
        self.conn().execute("UPDATE attachments SET owner_member = ?2 WHERE id = ?1", params![id, owner])?;
        Ok(())
    }

    /// Ids of the stored attachments with this content hash.
    pub fn attachment_ids_by_sha(&self, sha: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id FROM attachments WHERE sha256 = ?1")?;
        let rows = stmt.query_map([sha], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The conversations whose messages carry this attachment (none: it is not part of any chat).
    pub fn attachment_conversations(&self, attachment_id: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT m.conversation_id FROM message_attachments ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.attachment_id = ?1",
        )?;
        let rows = stmt.query_map([attachment_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The conversation a message belongs to, if it exists here.
    pub fn message_conversation(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT conversation_id FROM messages WHERE id = ?1", [id], |r| r.get::<_, String>(0)).optional()?)
    }

    /// Who created this conversation (see [`MIGRATIONS`]), if anyone a scoped phone can name.
    pub fn conversation_owner(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT owner_member FROM conversations WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    pub fn set_conversation_owner(&self, id: &str, owner: &str) -> Result<()> {
        self.conn().execute("UPDATE conversations SET owner_member = ?2 WHERE id = ?1", params![id, owner])?;
        Ok(())
    }

    /// Who created this Code session, if anyone a scoped phone can name.
    pub fn code_session_owner(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT owner_member FROM code_sessions WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    pub fn set_code_session_owner(&self, id: &str, owner: &str) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET owner_member = ?2 WHERE id = ?1", params![id, owner])?;
        Ok(())
    }

    /// The local ChatGPT registration a provider signs in with; `None` for a row synced from elsewhere.
    pub fn chatgpt_registration(&self, provider_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT chatgpt_registration_id FROM providers WHERE id = ?1", [provider_id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    #[cfg_attr(not(test), allow(dead_code))] // PR C's sign-in binds the registration.
    pub fn set_chatgpt_registration(&self, provider_id: &str, registration_id: Option<&str>) -> Result<()> {
        self.conn().execute("UPDATE providers SET chatgpt_registration_id = ?2 WHERE id = ?1", params![provider_id, registration_id])?;
        Ok(())
    }

    /// The ChatGPT sign-in model this computer's window chose for the session and its stored model, in ONE query (a
    /// consistent pair: a peer's sync that changes both can't land between them). `None`: no such session.
    pub fn chatgpt_models(&self, id: &str) -> Result<Option<ChosenAndStored>> {
        Ok(self
            .conn()
            .query_row("SELECT chatgpt_model_ref, model_ref FROM code_sessions WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Only `chatgpt_fence::record_switch` calls this.
    pub fn set_chatgpt_model_ref(&self, id: &str, model_ref: Option<&str>) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET chatgpt_model_ref = ?2 WHERE id = ?1", params![id, model_ref])?;
        Ok(())
    }

    /// What the ChatGPT fence reads, fresh on every call: (`chatgpt_local_start`, `created_by`, `owner_member`).
    /// `None` when the session does not exist.
    pub fn chatgpt_provenance(&self, id: &str) -> Result<Option<Provenance>> {
        Ok(self
            .conn()
            .query_row("SELECT chatgpt_local_start, created_by, owner_member FROM code_sessions WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, Option<i64>>(0)? == Some(1), r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    pub fn create_conversation(&self, model_ref: Option<&str>) -> Result<Conversation> {
        let now = now_ms();
        let c = Conversation {
            id: new_id(),
            title: "New chat".into(),
            model_ref: model_ref.map(str::to_owned),
            system_prompt: None,
            pinned: false,
            created_at: now,
            updated_at: now,
            archived_at: None,
            kind: "llm".into(),
            gbot_target: None,
            gbot_cursor: None,
        };
        self.conn().execute(
            "INSERT INTO conversations (id, title, model_ref, system_prompt, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4, ?4)",
            params![c.id, c.title, c.model_ref, now],
        )?;
        Ok(c)
    }

    /// A conversation whose messages come from a Grok Bot thread instead of a provider
    /// (docs/design/grok-bot.md). No model: there is no inference here to bill or pick.
    /// `target` is what `gbot` addresses it by (a roster id, or a typed name); `title` is how
    /// the sidebar shows it (the roster's name), falling back to the target itself.
    pub fn create_gbot_conversation(&self, target: &str, title: Option<&str>) -> Result<Conversation> {
        let now = now_ms();
        let c = Conversation {
            id: new_id(),
            title: title.filter(|t| !t.trim().is_empty()).unwrap_or(target).to_owned(),
            model_ref: None,
            system_prompt: None,
            pinned: false,
            created_at: now,
            updated_at: now,
            archived_at: None,
            kind: "gbot".into(),
            gbot_target: Some(target.to_owned()),
            gbot_cursor: None,
        };
        self.conn().execute(
            "INSERT INTO conversations (id, title, model_ref, system_prompt, created_at, updated_at, kind, gbot_target)
             VALUES (?1, ?2, NULL, NULL, ?3, ?3, 'gbot', ?4)",
            params![c.id, c.title, now, c.gbot_target],
        )?;
        Ok(c)
    }

    /// Where this node has read the conversation's Grok Bot thread up to. Local: never synced.
    pub fn set_gbot_cursor(&self, id: &str, cursor: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE conversations SET gbot_cursor = ?1 WHERE id = ?2", params![cursor, id])?;
        Ok(())
    }

    pub fn update_conversation(
        &self,
        id: &str,
        title: Option<&str>,
        model_ref: Option<&str>,
        system_prompt: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        if let Some(t) = title {
            conn.execute("UPDATE conversations SET title = ?2 WHERE id = ?1", params![id, t])?;
        }
        if let Some(m) = model_ref {
            conn.execute(
                "UPDATE conversations SET model_ref = ?2 WHERE id = ?1",
                params![id, m],
            )?;
        }
        if let Some(s) = system_prompt {
            conn.execute(
                "UPDATE conversations SET system_prompt = NULLIF(?2, '') WHERE id = ?1",
                params![id, s],
            )?;
        }
        Ok(())
    }

    /// Pinning doesn't count as activity, so `updated_at` is left alone.
    pub fn set_conversation_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE conversations SET pinned = ?2 WHERE id = ?1",
            params![id, pinned],
        )?;
        Ok(())
    }

    /// Archiving doesn't count as activity, so `updated_at` is left alone.
    pub fn set_conversation_archived(&self, id: &str, archived: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE conversations SET archived_at = CASE WHEN ?2 THEN ?3 END WHERE id = ?1",
            params![id, archived, now_ms()],
        )?;
        Ok(())
    }

    pub fn touch_conversation(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE conversations SET updated_at = ?2 WHERE id = ?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM conversations WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- messages ----

    /// The active branch: root to the conversation's active leaf.
    pub fn list_messages(&self, conversation_id: &str) -> Result<Vec<Message>> {
        let leaf: Option<String> = self
            .conn()
            .query_row(
                "SELECT active_leaf_id FROM conversations WHERE id = ?1",
                [conversation_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match leaf {
            Some(leaf) => self.path_to(conversation_id, &leaf),
            None => Ok(Vec::new()),
        }
    }

    /// Messages from the root down to `message_id`, inclusive.
    pub fn path_to(&self, conversation_id: &str, message_id: &str) -> Result<Vec<Message>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE path(id, depth) AS (
                 SELECT id, 0 FROM messages WHERE id = ?2 AND conversation_id = ?1
                 UNION ALL
                 SELECT m.parent_id, p.depth + 1 FROM messages m JOIN path p ON m.id = p.id
                 WHERE m.parent_id IS NOT NULL
             )
             SELECT m.id, m.conversation_id, m.role, m.content, m.reasoning, m.model_ref, m.error,
                    m.created_at, m.usage_json, m.parent_id
             FROM path p JOIN messages m ON m.id = p.id
             ORDER BY p.depth DESC",
        )?;
        let mut msgs: Vec<Message> = stmt
            .query_map(params![conversation_id, message_id], |r| {
                Ok(Message {
                    id: r.get(0)?,
                    conversation_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    reasoning: r.get(4)?,
                    model_ref: r.get(5)?,
                    error: r.get(6)?,
                    created_at: r.get(7)?,
                    attachments: Vec::new(),
                    usage: r
                        .get::<_, Option<String>>(8)?
                        .and_then(|j| serde_json::from_str(&j).ok()),
                    parent_id: r.get(9)?,
                    sibling_ids: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut att = conn.prepare(
            "SELECT a.id, a.sha256, a.name, a.mime, a.kind, a.size, a.path
             FROM message_attachments ma JOIN attachments a ON a.id = ma.attachment_id
             WHERE ma.message_id = ?1 ORDER BY ma.ord",
        )?;
        let mut sib = conn.prepare(
            "SELECT id FROM messages
             WHERE conversation_id = ?1 AND role = ?2 AND parent_id IS ?3
             ORDER BY created_at, rowid",
        )?;
        for m in &mut msgs {
            m.attachments = att
                .query_map([&m.id], map_attachment)?
                .collect::<rusqlite::Result<_>>()?;
            m.sibling_ids = sib
                .query_map(params![m.conversation_id, m.role, m.parent_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(msgs)
    }

    /// The newest leaf under `message_id` (following the latest child at each level).
    pub fn latest_leaf(&self, message_id: &str) -> Result<String> {
        let conn = self.conn();
        let mut cur = message_id.to_owned();
        loop {
            let child: Option<String> = conn
                .query_row(
                    "SELECT id FROM messages WHERE parent_id = ?1
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [&cur],
                    |r| r.get(0),
                )
                .optional()?;
            match child {
                Some(c) => cur = c,
                None => return Ok(cur),
            }
        }
    }

    pub fn set_active_leaf(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE conversations SET active_leaf_id = ?2 WHERE id = ?1",
            params![conversation_id, message_id],
        )?;
        Ok(())
    }

    pub fn active_leaf(&self, conversation_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT active_leaf_id FROM conversations WHERE id = ?1",
                [conversation_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Full-text search over message content, newest first.
    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let Some(fts) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT f.conversation_id, c.title, f.message_id, m.role,
                    snippet(messages_fts, 0, char(1), char(2), '…', 12), m.created_at
             FROM messages_fts f
             JOIN messages m ON m.rowid = f.rowid
             JOIN conversations c ON c.id = f.conversation_id
             WHERE messages_fts MATCH ?1
             ORDER BY m.created_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts, limit as i64], |r| {
            Ok(SearchHit {
                conversation_id: r.get(0)?,
                conversation_title: r.get(1)?,
                message_id: r.get(2)?,
                role: r.get(3)?,
                snippet: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Full-text search over every Code session's saved transcript, newest session first, one hit
    /// per session. Reads the index only (see `transcript_search`), so it is fast however many
    /// sessions there are; `pending` is how many it has not read yet.
    pub fn search_code_sessions(&self, query: &str, limit: usize) -> Result<CodeSearch> {
        let conn = self.conn();
        let pending = Self::stale_count(&conn)?;
        let Some(fts) = fts_query(query) else {
            return Ok(CodeSearch { hits: Vec::new(), pending });
        };
        let terms: Vec<String> = query.split_whitespace().map(|t| t.replace('"', "")).filter(|t| !t.is_empty()).collect();
        // The snippet is cut here, not by FTS5's `snippet()`: that one costs seconds for a word found tens of
        // thousands of times in one transcript (measured: 4 s a row at 36 000 hits). The window is a substring
        // around the longest term (ASCII-lowercased, as SQLite's `lower()` is; a non-ASCII term gets a window from the
        // start of the text); only the newest `limit` sessions are cut, after they are picked.
        let focus = terms.iter().max_by_key(|t| t.chars().count()).map(|t| t.to_ascii_lowercase()).unwrap_or_default();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.title, s.cwd, substr(code_fts.content, max(1, instr(lower(code_fts.content), ?3) - 40), 140),
                    max(1, instr(lower(code_fts.content), ?3) - 40) > 1, s.updated_at
             FROM code_fts
             JOIN code_search_index i ON i.rid = code_fts.rowid
             JOIN code_sessions s ON s.id = i.session_id
             WHERE code_fts.rowid IN (
                   SELECT i2.rid FROM code_search_index i2 JOIN code_sessions s2 ON s2.id = i2.session_id
                   WHERE i2.rid IN (SELECT rowid FROM code_fts WHERE code_fts MATCH ?1)
                   ORDER BY s2.updated_at DESC LIMIT ?2)
             ORDER BY s.updated_at DESC",
        )?;
        let rows = stmt.query_map(params![fts, limit as i64, focus], |r| {
            let (window, cut): (String, bool) = (r.get(3)?, r.get(4)?);
            Ok(CodeSearchHit {
                session_id: r.get(0)?,
                title: r.get(1)?,
                cwd: r.get(2)?,
                snippet: mark_snippet(&window, &terms, cut),
                updated_at: r.get(5)?,
            })
        })?;
        Ok(CodeSearch { hits: rows.collect::<rusqlite::Result<_>>()?, pending })
    }

    // Stale: never indexed, or written since (`transcript_rev`, bumped by a trigger on every write to the cell).
    const STALE: &'static str = "FROM code_sessions s LEFT JOIN code_search_index i ON i.session_id = s.id
         WHERE s.transcript_json IS NOT NULL AND (i.rid IS NULL OR i.rev != s.transcript_rev)";

    fn stale_count(conn: &Connection) -> Result<i64> {
        Ok(conn.query_row(&format!("SELECT count(*) {}", Self::STALE), [], |r| r.get(0))?)
    }

    /// Up to `limit` sessions whose search index is missing or out of date, newest first.
    pub fn stale_code_search(&self, limit: usize) -> Result<Vec<StaleCodeSearch>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id {} ORDER BY s.updated_at DESC LIMIT ?1",
            Self::STALE
        ))?;
        let rows = stmt.query_map([limit as i64], |r| Ok(StaleCodeSearch { id: r.get(0)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A session's saved transcript with the revision it is at, read together so an index entry made from
    /// it carries the revision of the text it was made from.
    pub fn code_transcript_rev(&self, id: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn()
            .query_row("SELECT transcript_rev, transcript_json FROM code_sessions WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default()))
            })
            .optional()?)
    }

    /// Replace a session's index entry with `text`, read from its transcript at revision `rev`.
    pub fn put_code_search(&self, id: &str, rev: i64, text: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        // Dropping the entry drops its FTS row (the trigger); a session deleted meanwhile has nothing to add.
        tx.execute("DELETE FROM code_search_index WHERE session_id = ?1", [id])?;
        let exists: bool = tx.query_row("SELECT count(*) > 0 FROM code_sessions WHERE id = ?1", [id], |r| r.get(0))?;
        if exists {
            tx.execute(
                "INSERT INTO code_search_index (session_id, rev) VALUES (?1, ?2)",
                params![id, rev],
            )?;
            let rid = tx.last_insert_rowid();
            tx.execute("INSERT INTO code_fts (rowid, content) VALUES (?1, ?2)", params![rid, text])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert a message under `parent_id` and make it the conversation's active leaf.
    pub fn insert_message(
        &self,
        conversation_id: &str,
        parent_id: Option<&str>,
        role: &str,
        content: &str,
        model_ref: Option<&str>,
        attachment_ids: &[String],
    ) -> Result<String> {
        let id = new_id();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, parent_id, role, content, model_ref, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, conversation_id, parent_id, role, content, model_ref, now_ms()],
        )?;
        conn.execute(
            "UPDATE conversations SET active_leaf_id = ?2 WHERE id = ?1",
            params![conversation_id, id],
        )?;
        for (ord, aid) in attachment_ids.iter().enumerate() {
            conn.execute(
                "INSERT OR IGNORE INTO message_attachments (message_id, attachment_id, ord)
                 VALUES (?1, ?2, ?3)",
                params![id, aid, ord as i64],
            )?;
        }
        Ok(id)
    }

    pub fn finish_message(
        &self,
        id: &str,
        content: &str,
        reasoning: Option<&str>,
        error: Option<&str>,
        usage: Option<&crate::usage::Tokens>,
    ) -> Result<()> {
        let usage = usage.map(serde_json::to_string).transpose()?;
        self.conn().execute(
            "UPDATE messages SET content = ?2, reasoning = ?3, error = ?4, usage_json = ?5
             WHERE id = ?1",
            params![id, content, reasoning, error, usage],
        )?;
        Ok(())
    }

    // ---- attachments ----

    pub fn insert_attachment(&self, a: &Attachment) -> Result<()> {
        self.conn().execute(
            "INSERT INTO attachments (id, sha256, name, mime, kind, size, path, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![a.id, a.sha256, a.name, a.mime, a.kind, a.size, a.path, now_ms()],
        )?;
        Ok(())
    }

    pub fn get_attachment(&self, id: &str) -> Result<Option<Attachment>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, sha256, name, mime, kind, size, path FROM attachments WHERE id = ?1",
                [id],
                map_attachment,
            )
            .optional()?)
    }

    // ---- code sessions ----

    const LIST_CODE_SESSIONS: &'static str = "SELECT id, cwd, acp_session_id, title, model_ref, created_at, updated_at, pinned, activity,
                    agent, agent_model, host_node, epoch, permission_mode, archived_at, title_manual, created_by, role_id
             FROM code_sessions ORDER BY updated_at DESC";

    pub fn list_code_sessions(&self) -> Result<Vec<CodeSession>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(Self::LIST_CODE_SESSIONS)?;
        let rows = stmt.query_map([], map_code_session)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_code_session(&self, id: &str) -> Result<Option<CodeSession>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, cwd, acp_session_id, title, model_ref, created_at, updated_at, pinned, activity,
                        agent, agent_model, host_node, epoch, permission_mode, archived_at, title_manual, created_by, role_id
                 FROM code_sessions WHERE id = ?1",
                [id],
                map_code_session,
            )
            .optional()?)
    }

    pub fn create_code_session(
        &self,
        cwd: &str,
        model_ref: Option<&str>,
        agent: &str,
        permission_mode: &str,
    ) -> Result<CodeSession> {
        self.create_code_session_marked(cwd, model_ref, agent, permission_mode, false, None)
    }

    /// `local_user`: this computer's user started it from the Patchbay window (the ChatGPT fence's marker),
    /// written by the same INSERT as the row.
    pub fn create_code_session_marked(
        &self,
        cwd: &str,
        model_ref: Option<&str>,
        agent: &str,
        permission_mode: &str,
        local_user: bool,
        chatgpt_model_ref: Option<&str>,
    ) -> Result<CodeSession> {
        let mode = if PERMISSION_MODES.contains(&permission_mode) {
            permission_mode
        } else {
            "default"
        };
        let s = self.new_code_session_row(cwd, model_ref, agent, mode);
        self.conn().execute(
            "INSERT INTO code_sessions (id, cwd, acp_session_id, title, model_ref, created_at, updated_at,
                                        agent, host_node, epoch, permission_mode, chatgpt_local_start, chatgpt_model_ref)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?5, ?6, ?7, 0, ?8, ?9, ?10)",
            params![
                s.id,
                s.cwd,
                s.title,
                s.model_ref,
                s.created_at,
                s.agent,
                s.host_node,
                s.permission_mode,
                local_user.then_some(1),
                chatgpt_model_ref.filter(|_| local_user)
            ],
        )?;
        Ok(s)
    }

    /// A session for a scheduled run: the row and its place on the run are written in ONE transaction, so there
    /// is no moment when the session can be seen (listed, synced, prompted) and is not yet the run's. Fails,
    /// creating nothing, when the run is no longer open.
    pub fn create_code_session_for_run(
        &self,
        run_id: &str,
        cwd: &str,
        model_ref: Option<&str>,
        agent: &str,
        permission_mode: &str,
    ) -> Result<CodeSession> {
        let mode = if PERMISSION_MODES.contains(&permission_mode) { permission_mode } else { "default" };
        let s = self.new_code_session_row(cwd, model_ref, agent, mode);
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO code_sessions (id, cwd, acp_session_id, title, model_ref, created_at, updated_at,
                                        agent, host_node, epoch, permission_mode)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?5, ?6, ?7, 0, ?8)",
            params![s.id, s.cwd, s.title, s.model_ref, s.created_at, s.agent, s.host_node, s.permission_mode],
        )?;
        let attached = tx.execute(
            "UPDATE scheduled_runs SET session_id = ?2 WHERE id = ?1 AND state IN ('starting', 'running')",
            params![run_id, s.id],
        )?;
        if attached != 1 {
            anyhow::bail!("the scheduled run is no longer open");
        }
        tx.commit()?;
        Ok(s)
    }

    fn new_code_session_row(&self, cwd: &str, model_ref: Option<&str>, agent: &str, mode: &str) -> CodeSession {
        let now = now_ms();
        // The sidebar groups sessions under their folder; the first prompt retitles it.
        let title = "New session".to_owned();
        CodeSession {
            id: new_id(),
            cwd: cwd.to_owned(),
            acp_session_id: None,
            title,
            model_ref: model_ref.map(str::to_owned),
            pinned: false,
            created_at: now,
            updated_at: now,
            activity: None,
            agent: agent.to_owned(),
            agent_model: None,
            host_node: Some(self.node_id()),
            epoch: 0,
            permission_mode: mode.to_owned(),
            archived_at: None,
            title_manual: false,
            created_by: None,
            role_id: None,
        }
    }

    /// Detaches `id` from its creator, so a session that couldn't be removed stops counting toward its
    /// creator's cap and its lineage's. `created_by` is pointed at a row that never exists (`cleared:<id>`),
    /// NOT set to NULL: NULL reads as "started by a person", depth 0, which would let a retained depth-2
    /// worker create as a root. The create-depth walk fails closed on a missing creator.
    pub fn clear_code_session_created_by(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET created_by = 'cleared:' || ?1, created_purpose = NULL, lineage = NULL WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// A replacement session (a team restart) takes over `old`'s place in the creation tree: its creator, its
    /// successor purpose and its lineage. A root hands its own id on as the lineage (even before it has a
    /// successor), so the replacement and the archived original stay one lineage and the 2-desk cap holds
    /// across a restore.
    pub fn inherit_code_session_provenance(&self, old: &str, new: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET
                 created_by = (SELECT created_by FROM code_sessions WHERE id = ?1),
                 created_purpose = (SELECT created_purpose FROM code_sessions WHERE id = ?1),
                 lineage = COALESCE((SELECT lineage FROM code_sessions WHERE id = ?1), ?1)
             WHERE id = ?2",
            params![old, new],
        )?;
        Ok(())
    }

    /// Records that `id` was created as a successor in the lineage rooted at `root` ([`PURPOSE_SUCCESSOR`]).
    pub fn set_code_session_successor(&self, id: &str, root: &str) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET created_purpose = ?2, lineage = ?3 WHERE id = ?1", params![id, PURPOSE_SUCCESSOR, root])?;
        Ok(())
    }

    /// The ids of `creator`'s successors that are not archived (running state does not matter).
    pub fn unarchived_successors_created_by(&self, creator: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut q = conn.prepare("SELECT id FROM code_sessions WHERE created_by = ?1 AND created_purpose = ?2 AND archived_at IS NULL")?;
        Ok(q.query_map(params![creator, PURPOSE_SUCCESSOR], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// The lineage root recorded on `id` (a successor), `None` for a session that never was one.
    pub fn lineage_of(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT lineage FROM code_sessions WHERE id = ?1", [id], |r| r.get(0)).optional()?.flatten())
    }

    /// The unarchived members of the lineage rooted at `root`, the root included. A deleted row is absent,
    /// so it counts as archived.
    pub fn unarchived_in_lineage(&self, root: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut q = conn.prepare("SELECT id FROM code_sessions WHERE (id = ?1 OR lineage = ?1) AND archived_at IS NULL ORDER BY created_at, id")?;
        Ok(q.query_map([root], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether `id` was created as a successor.
    pub fn is_successor(&self, id: &str) -> Result<bool> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM code_sessions WHERE id = ?1 AND created_purpose = ?2",
            params![id, PURPOSE_SUCCESSOR],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// How many sessions `creator` has created, archived ones included.
    pub fn count_created_by(&self, creator: &str) -> Result<i64> {
        Ok(self.conn().query_row("SELECT COUNT(*) FROM code_sessions WHERE created_by = ?1", [creator], |r| r.get(0))?)
    }

    /// The ids of `creator`'s created sessions that are not archived (a deleted one has no row).
    pub fn unarchived_created_by(&self, creator: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut q = conn.prepare("SELECT id FROM code_sessions WHERE created_by = ?1 AND archived_at IS NULL")?;
        Ok(q.query_map([creator], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Records the session whose agent created `id`.
    pub fn set_code_session_created_by(&self, id: &str, creator: &str) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET created_by = ?2 WHERE id = ?1", params![id, creator])?;
        Ok(())
    }

    /// Save a session's approval mode, and lower the sessions it created, at any depth, that are
    /// looser. All of it is saved, or none.
    pub fn set_code_session_permission_mode(&self, id: &str, mode: &str) -> Result<ModeChange> {
        if !PERMISSION_MODES.contains(&mode) {
            anyhow::bail!("unknown permission mode {mode:?}");
        }
        self.write_mode(&self.conn(), id, mode)
    }

    /// Undo `change` after the agent refused it: `None`, and nothing written, when the session's mode
    /// was written again since, even with the same value. Never looser than its creator is now.
    pub fn restore_code_session_permission_mode(&self, id: &str, change: &ModeChange) -> Result<Option<ModeChange>> {
        let conn = self.conn();
        if self.mode_writes(id) != change.write {
            return Ok(None);
        }
        let creator: Option<String> = conn
            .query_row(
                "SELECT c.permission_mode FROM code_sessions s JOIN code_sessions c ON c.id = s.created_by WHERE s.id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let rank = creator.map_or(usize::MAX, |c| mode_rank(&c)).min(mode_rank(&change.previous));
        self.write_mode(&conn, id, PERMISSION_MODES[rank]).map(Some)
    }

    fn mode_writes(&self, id: &str) -> u64 {
        self.1.lock().unwrap_or_else(|e| e.into_inner()).get(id).copied().unwrap_or(0)
    }

    /// Count a write of `id`'s approval mode. Only with the connection locked, so a count and the
    /// value it belongs to never come apart.
    fn count_mode_write(&self, id: &str) -> u64 {
        let mut writes = self.1.lock().unwrap_or_else(|e| e.into_inner());
        let n = writes.entry(id.to_owned()).or_default();
        *n += 1;
        *n
    }

    fn write_mode(&self, conn: &Connection, id: &str, mode: &str) -> Result<ModeChange> {
        const SET: &str = "UPDATE code_sessions SET permission_mode = ?2 WHERE id = ?1";
        let tx = conn.unchecked_transaction()?;
        let previous: Option<String> =
            tx.query_row("SELECT permission_mode FROM code_sessions WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        let previous = previous.unwrap_or_else(|| mode.to_owned());
        // Like activity: a setting change shouldn't move the session to the top of the list.
        tx.execute(SET, params![id, mode])?;
        // Sessions an agent created never hold a looser mode than their creator, so lowering the
        // creator's mode lowers theirs too (raising it leaves them as they are). A stricter one is
        // walked through: what it created may be looser again.
        let (mut created, mut lowered) = (Vec::new(), Vec::new());
        let mut seen = std::collections::HashSet::from([id.to_owned()]);
        let mut creators = vec![id.to_owned()];
        while let Some(creator) = creators.pop() {
            let mut stmt = tx.prepare("SELECT id, permission_mode FROM code_sessions WHERE created_by = ?1")?;
            let rows = stmt
                .query_map([&creator], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (kid, own) in rows {
                if !seen.insert(kid.clone()) {
                    continue;
                }
                if mode_rank(&own) > mode_rank(mode) {
                    tx.execute(SET, params![kid, mode])?;
                    lowered.push(kid.clone());
                }
                creators.push(kid.clone());
                created.push(kid);
            }
        }
        tx.commit()?;
        for kid in &lowered {
            self.count_mode_write(kid);
        }
        let write = self.count_mode_write(id);
        // A raised mode, or the loosest one, restrains nobody who wasn't lowered just now.
        let restrains = mode_rank(mode) <= mode_rank(&previous) && mode_rank(mode) + 1 < PERMISSION_MODES.len();
        let check = if restrains { created } else { lowered.clone() };
        Ok(ModeChange { previous, write, lowered, check })
    }

    /// Lower `id` to its creator's current mode when it is looser, and return the mode it now has. For
    /// a session being created, once `created_by` is set: a creator lowered before that did not reach
    /// it. Read and written under one lock, so it can't undo a lowering that comes in between.
    pub fn cap_code_session_mode_to_creator(&self, id: &str) -> Result<String> {
        self.cap_mode(id, None)
    }

    /// The same for a session that replaces `old`, whose mode was copied earlier: no looser than
    /// `old` is now, either.
    pub fn cap_replacement_mode(&self, id: &str, old: &str) -> Result<String> {
        self.cap_mode(id, Some(old))
    }

    fn cap_mode(&self, id: &str, old: Option<&str>) -> Result<String> {
        let conn = self.conn();
        let (own, creator, old): (String, Option<String>, Option<String>) = conn.query_row(
            "SELECT s.permission_mode, c.permission_mode, o.permission_mode FROM code_sessions s
             LEFT JOIN code_sessions c ON c.id = s.created_by
             LEFT JOIN code_sessions o ON o.id = ?2 WHERE s.id = ?1",
            params![id, old],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let cap = [creator, old].into_iter().flatten().map(|m| mode_rank(&m)).min();
        let Some(cap) = cap.filter(|c| *c < mode_rank(&own)) else { return Ok(own) };
        conn.execute("UPDATE code_sessions SET permission_mode = ?2 WHERE id = ?1", params![id, PERMISSION_MODES[cap]])?;
        self.count_mode_write(id);
        Ok(PERMISSION_MODES[cap].to_owned())
    }

    pub fn update_code_session(
        &self,
        id: &str,
        acp_session_id: Option<&str>,
        title: Option<&str>,
        model_ref: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        if let Some(a) = acp_session_id {
            conn.execute(
                "UPDATE code_sessions SET acp_session_id = ?2 WHERE id = ?1",
                params![id, a],
            )?;
        }
        if let Some(t) = title {
            conn.execute("UPDATE code_sessions SET title = ?2 WHERE id = ?1", params![id, t])?;
        }
        if let Some(m) = model_ref {
            conn.execute(
                "UPDATE code_sessions SET model_ref = ?2 WHERE id = ?1",
                params![id, m],
            )?;
        }
        conn.execute(
            "UPDATE code_sessions SET updated_at = ?2 WHERE id = ?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    /// Dates for a session made from an import, so it sorts where the original did.
    pub fn set_code_session_times(&self, id: &str, created_at: i64, updated_at: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET created_at = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, created_at, updated_at],
        )?;
        Ok(())
    }

    /// A title someone typed (`manual`) pins it; an automatic one only lands while it isn't pinned.
    /// Returns whether it was written. Doesn't touch `updated_at`: naming isn't activity.
    /// Set (Some) or clear (None) the active-turn flag: set when a turn starts, cleared when it
    /// ends (done, error, user Stop). A value left set after a death means "was mid-turn".
    pub fn set_code_session_active_turn(&self, id: &str, since: Option<i64>) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET active_turn_since = ?2 WHERE id = ?1",
            params![id, since],
        )?;
        Ok(())
    }

    /// The active-turn flag for one session (the resume picker reads it per row).
    pub fn code_session_active_turn(&self, id: &str) -> Result<Option<i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT active_turn_since FROM code_sessions WHERE id = ?1")?;
        let mut rows = stmt.query([id])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    }

    /// Sessions whose active-turn flag is still set: the relaunch picker's list, in creation order.
    pub fn code_sessions_with_active_turn(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM code_sessions WHERE active_turn_since IS NOT NULL AND archived_at IS NULL ORDER BY created_at",
        )?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn set_code_session_title(&self, id: &str, title: &str, manual: bool) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE code_sessions SET title = ?2, title_manual = ?3 WHERE id = ?1 AND (?3 OR NOT title_manual)",
            params![id, title, manual],
        )?;
        Ok(n > 0)
    }

    /// Pin a role title while preserving an existing manual title.
    pub(crate) fn pin_code_session_title_if_automatic(
        &self,
        id: &str,
        title: &str,
    ) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE code_sessions SET title = ?2, title_manual = 1 WHERE id = ?1 AND NOT title_manual",
            params![id, title],
        )?;
        Ok(n > 0)
    }

    /// Whether any Code session, archived ones included, has exactly this title.
    pub fn code_session_title_exists(&self, title: &str) -> Result<bool> {
        Ok(self.conn().query_row("SELECT EXISTS(SELECT 1 FROM code_sessions WHERE title = ?1)", [title], |r| r.get(0))?)
    }

    /// Unpin the title so automatic titles apply again.
    pub fn unpin_code_session_title(&self, id: &str) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET title_manual = 0 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Doesn't touch `updated_at`: recording what a session did isn't new activity in it.
    pub fn set_code_session_activity(&self, id: &str, activity: &str) -> Result<()> {
        if !CODE_ACTIVITIES.contains(&activity) {
            anyhow::bail!("unknown session activity {activity:?}");
        }
        self.conn().execute(
            "UPDATE code_sessions SET activity = ?2 WHERE id = ?1",
            params![id, activity],
        )?;
        Ok(())
    }

    /// Give a session another agent. Its agent model and ACP session id only meant something to
    /// the old agent, so both go.
    pub fn set_code_session_agent(&self, id: &str, agent: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET agent = ?2, agent_model = NULL, acp_session_id = NULL WHERE id = ?1",
            params![id, agent],
        )?;
        Ok(())
    }

    pub fn set_code_session_agent_model(&self, id: &str, model: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET agent_model = ?2 WHERE id = ?1",
            params![id, model],
        )?;
        Ok(())
    }

    /// Hand a session to `host`: bump the fencing epoch and record where its folder is there.
    pub fn set_code_session_host(&self, id: &str, host: &str, cwd: &str, acp_session_id: Option<&str>) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "UPDATE code_sessions SET host_node = ?2, epoch = epoch + 1, cwd = ?3, acp_session_id = ?4
             WHERE id = ?1",
            params![id, host, cwd, acp_session_id],
        )?;
        Ok(conn.query_row("SELECT epoch FROM code_sessions WHERE id = ?1", [id], |r| r.get(0))?)
    }

    /// Record a newly created worker before any launch. Never reset an existing claim.
    pub fn record_worker_provenance(&self, id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("INSERT INTO worker_spawn_provenance(session_id, claimed) VALUES (?1, 0)", [id])?;
        // The advisory copy other computers sync (see the migration). Never reset, never read for authority.
        conn.execute("INSERT OR IGNORE INTO worker_provenance_synced(session_id, recorded_at) VALUES (?1, ?2)", params![id, now_ms()])?;
        Ok(())
    }

    /// Whether a computer recorded `id` as a worker and that reached this one by sync (or was recorded here).
    /// ADVISORY: only worker recognition on take-over may read this ([`classify_worker`]); see the migration.
    pub fn worker_provenance_synced(&self, id: &str) -> Result<bool> {
        Ok(self.conn().query_row("SELECT 1 FROM worker_provenance_synced WHERE session_id=?1", [id], |_| Ok(())).optional()?.is_some())
    }

    pub fn worker_provenance_claimed(&self, id: &str) -> Result<Option<bool>> {
        Ok(self.conn().query_row("SELECT claimed FROM worker_spawn_provenance WHERE session_id=?1", [id], |r| r.get::<_, bool>(0)).optional()?)
    }

    /// Atomically consume the only permitted start of this fresh worker session.
    pub fn claim_worker_start(&self, id: &str) -> Result<bool> {
        Ok(self.conn().execute("UPDATE worker_spawn_provenance SET claimed=1 WHERE session_id=?1 AND claimed=0", [id])? == 1)
    }

    /// Only the creation path can record an agent-created session as never launched.
    pub fn record_pending_first_launch(&self, id: &str) -> Result<()> {
        self.conn().execute("INSERT INTO session_launch_history(session_id, launched) VALUES (?1, 0)", [id])?;
        Ok(())
    }

    /// Consume the first-launch exception once, before the agent can run.
    pub fn claim_pending_first_launch(&self, id: &str) -> Result<bool> {
        Ok(self.conn().execute("UPDATE session_launch_history SET launched=1 WHERE session_id=?1 AND launched=0", [id])? == 1)
    }

    /// Record all other starts; missing legacy history must never imply a first launch.
    pub fn record_session_launched(&self, id: &str) -> Result<()> {
        self.conn().execute("INSERT INTO session_launch_history(session_id, launched) VALUES (?1, 1) ON CONFLICT(session_id) DO UPDATE SET launched=1", [id])?;
        Ok(())
    }

    /// Record that a user message reached this session (any delivery). The first one wins.
    pub fn mark_code_session_prompted(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR IGNORE INTO session_prompted(session_id, at) SELECT id, ?2 FROM code_sessions WHERE id = ?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    /// Whether `mark_code_session_prompted` ever ran for this session.
    pub fn code_session_prompted(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT 1 FROM session_prompted WHERE session_id = ?1")?;
        Ok(stmt.exists([id])?)
    }

    /// Archiving doesn't count as activity, so `updated_at` is left alone.
    pub fn set_code_session_archived(&self, id: &str, archived: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET archived_at = CASE WHEN ?2 THEN ?3 END WHERE id = ?1",
            params![id, archived, now_ms()],
        )?;
        Ok(())
    }

    /// Ids of unarchived, unpinned sessions this node hosts that nobody prompted since `cutoff`
    /// (unix ms). Sessions another node hosts are left to that node.
    pub fn stale_code_session_ids(&self, cutoff: i64) -> Result<Vec<String>> {
        let node = self.node_id();
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM code_sessions
             WHERE archived_at IS NULL AND NOT pinned AND updated_at < ?1
               AND (host_node IS NULL OR host_node = ?2)",
        )?;
        let rows = stmt.query_map(params![cutoff, node], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_code_session_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET pinned = ?2 WHERE id = ?1",
            params![id, pinned],
        )?;
        Ok(())
    }

    pub fn code_usage(&self, id: &str) -> Result<crate::usage::CodeUsageState> {
        let raw: Option<String> = self
            .conn()
            .query_row(
                "SELECT usage_json FROM code_sessions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default())
    }

    pub fn set_code_usage(&self, id: &str, u: &crate::usage::CodeUsageState) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET usage_json = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(u)?],
        )?;
        Ok(())
    }

    /// Context fill per session, for the read-only status surfaces. One query for the whole
    /// list; a session the agent never reported for is absent (the caller fills nulls).
    pub fn code_context_fills(&self) -> Result<std::collections::HashMap<String, crate::usage::ContextFill>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, usage_json FROM code_sessions WHERE usage_json IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, raw) = row?;
            if let Ok(u) = serde_json::from_str::<crate::usage::CodeUsageState>(&raw) {
                out.insert(id, u.context_fill());
            }
        }
        Ok(out)
    }

    /// Replace this host's per-session Teams state rows with `rows` (session id -> state). Rows for
    /// sessions hosted elsewhere are left alone: they belong to the peer that synced them. A row
    /// that cannot be attributed (host_node NULL) is never deleted.
    pub fn replace_session_team_state(&self, node_id: &str, rows: &[(String, SessionTeamState)]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM session_team_state WHERE session_id IN \
             (SELECT id FROM code_sessions WHERE host_node = ?1)",
            [node_id],
        )?;
        {
            // A membership can outlive the move of its session to another host: that host now owns
            // the row, so never overwrite it.
            let mut st = tx.prepare(
                "INSERT INTO session_team_state(session_id, team_id, team_name, seat, role, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(session_id) DO NOTHING",
            )?;
            let now = now_ms();
            for (session_id, s) in rows {
                st.execute(params![session_id, s.team_id, s.team_name, s.seat, s.role, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Per-session Teams state, one query for the whole sessions list.
    pub fn session_team_states(&self) -> Result<std::collections::HashMap<String, SessionTeamState>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT session_id, team_id, team_name, seat, role FROM session_team_state")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                SessionTeamState { team_id: r.get(1)?, team_name: r.get(2)?, seat: r.get(3)?, role: r.get(4)? },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_code_session(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM code_sessions WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Delete the session unless it is archived, in one statement. Returns whether it was deleted.
    pub fn delete_unarchived_code_session(&self, id: &str) -> Result<bool> {
        let n = self.conn().execute("DELETE FROM code_sessions WHERE id = ?1 AND archived_at IS NULL", [id])?;
        Ok(n > 0)
    }

    pub fn code_transcript(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT transcript_json FROM code_sessions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// How far the saved transcript goes (see `remote::saved_through`), from its first bytes only.
    pub fn code_transcript_through(&self, id: &str) -> Option<patchbay_mesh::remote::Point> {
        let head: Option<String> = self
            .conn()
            .query_row("SELECT substr(transcript_json, 1, 200) FROM code_sessions WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
            .flatten();
        patchbay_mesh::remote::saved_through(&head?)
    }

    pub fn set_code_transcript(&self, id: &str, json: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE code_sessions SET transcript_json = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(())
    }

    // ---- MCP servers ----

    pub fn list_mcp_servers(&self) -> Result<Vec<McpServer>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, enabled, config_json FROM mcp_servers ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(McpServer {
                id: r.get(0)?,
                name: r.get(1)?,
                enabled: r.get(2)?,
                config: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn upsert_mcp_server(&self, m: &McpServer) -> Result<()> {
        self.conn().execute(
            "INSERT INTO mcp_servers (id, name, enabled, config_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET name = ?2, enabled = ?3, config_json = ?4",
            params![m.id, m.name, m.enabled, serde_json::to_string(&m.config)?, now_ms()],
        )?;
        Ok(())
    }

    pub fn delete_mcp_server(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM mcp_servers WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- permission rules ----

    pub fn list_permission_rules(&self) -> Result<Vec<PermissionRule>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, cwd, tool_kind, pattern, created_at FROM permission_rules
             ORDER BY cwd, tool_kind, pattern",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PermissionRule {
                id: r.get(0)?,
                cwd: r.get(1)?,
                tool_kind: r.get(2)?,
                pattern: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_permission_rule(&self, cwd: &str, tool_kind: &str, pattern: &str) -> Result<PermissionRule> {
        let rule = PermissionRule {
            id: new_id(),
            cwd: cwd.to_owned(),
            tool_kind: tool_kind.to_owned(),
            pattern: pattern.to_owned(),
            created_at: now_ms(),
        };
        self.conn().execute(
            "INSERT INTO permission_rules (id, cwd, tool_kind, pattern, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![rule.id, rule.cwd, rule.tool_kind, rule.pattern, rule.created_at],
        )?;
        Ok(rule)
    }

    pub fn delete_permission_rule(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM permission_rules WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- sidebar layout ----

    pub fn list_sidebar_layout(&self) -> Result<Vec<SidebarEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, kind, name, parent, pos FROM sidebar_layout ORDER BY parent, pos, id")?;
        let rows = stmt.query_map([], |r| {
            Ok(SidebarEntry { key: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, parent: r.get(3)?, pos: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Write `put` (insert or update by key) and delete `remove`, all or nothing.
    pub fn apply_sidebar_layout(&self, put: &[SidebarEntry], remove: &[String]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for e in put {
            tx.execute(
                "INSERT INTO sidebar_layout (id, kind, name, parent, pos) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET kind = ?2, name = ?3, parent = ?4, pos = ?5",
                params![e.key, e.kind, e.name, e.parent, e.pos],
            )?;
        }
        for key in remove {
            tx.execute("DELETE FROM sidebar_layout WHERE id = ?1", [key])?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- synced preferences ----

    /// (key, JSON value) for every preference the mesh has a value for.
    pub fn list_ui_prefs(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT key, value FROM ui_prefs")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_ui_pref(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO ui_prefs (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- prompts ----

    pub fn list_prompts(&self) -> Result<Vec<Prompt>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, content, created_at, updated_at FROM prompts ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Prompt {
                id: r.get(0)?,
                name: r.get(1)?,
                content: r.get(2)?,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_prompt(&self, id: Option<&str>, name: &str, content: &str) -> Result<Prompt> {
        let now = now_ms();
        let id = id.map(str::to_owned).unwrap_or_else(new_id);
        self.conn().execute(
            "INSERT INTO prompts (id, name, content, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET name = ?2, content = ?3, updated_at = ?4",
            params![id, name, content, now],
        )?;
        Ok(self
            .conn()
            .query_row(
                "SELECT id, name, content, created_at, updated_at FROM prompts WHERE id = ?1",
                [&id],
                |r| {
                    Ok(Prompt {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        content: r.get(2)?,
                        created_at: r.get(3)?,
                        updated_at: r.get(4)?,
                    })
                },
            )?)
    }

    pub fn delete_prompt(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM prompts WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---- role library ----

    pub fn list_library_roles(&self) -> Result<Vec<LibraryRole>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, prompt, takeover, agent, model_ref, updated_at FROM role_library ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], map_library_role)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_library_role(&self, id: &str) -> Result<Option<LibraryRole>> {
        Ok(self
            .conn()
            .query_row("SELECT id, name, prompt, takeover, agent, model_ref, updated_at FROM role_library WHERE id = ?1", [id], map_library_role)
            .optional()?)
    }

    pub fn save_library_role(
        &self,
        id: Option<&str>,
        name: &str,
        prompt: &str,
        takeover: bool,
        agent: Option<&str>,
        model_ref: Option<&str>,
    ) -> Result<LibraryRole> {
        let id = id.map(str::to_owned).unwrap_or_else(new_id);
        self.conn().execute(
            "INSERT INTO role_library (id, name, prompt, takeover, agent, model_ref, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET name = ?2, prompt = ?3, takeover = ?4, agent = ?5, model_ref = ?6, updated_at = ?7",
            params![id, name, prompt, takeover, agent, model_ref, now_ms()],
        )?;
        Ok(self.get_library_role(&id)?.expect("just saved"))
    }

    /// Sessions keep a dangling `role_id`; restart is disabled for them.
    pub fn delete_library_role(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM role_library WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn set_code_session_role(&self, id: &str, role_id: Option<&str>) -> Result<()> {
        self.conn().execute("UPDATE code_sessions SET role_id = ?2 WHERE id = ?1", params![id, role_id])?;
        Ok(())
    }

    // ---- usage report ----

    /// Chat replies since `since_ms`, summed per local day and model.
    pub fn chat_usage_since(&self, since_ms: i64) -> Result<Vec<ChatUsageRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT created_at, model_ref, usage_json FROM messages
             WHERE role = 'assistant' AND usage_json IS NOT NULL AND created_at >= ?1",
        )?;
        let rows: Vec<(i64, Option<String>, String)> = stmt
            .query_map([since_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut by: std::collections::BTreeMap<(String, Option<String>), ChatUsageRow> = Default::default();
        for (ts, model_ref, json) in rows {
            let Ok(t) = serde_json::from_str::<crate::usage::Tokens>(&json) else { continue };
            let day = chrono::DateTime::from_timestamp_millis(ts)
                .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            let row = by.entry((day.clone(), model_ref.clone())).or_insert_with(|| ChatUsageRow {
                day,
                model_ref,
                replies: 0,
                usage: Default::default(),
            });
            row.replies += 1;
            row.usage = row.usage.add(&t);
        }
        Ok(by.into_values().collect())
    }

    pub fn code_usage_rows(&self) -> Result<Vec<CodeUsageRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, title, cwd, model_ref, agent, agent_model, updated_at, usage_json FROM code_sessions
             WHERE usage_json IS NOT NULL ORDER BY updated_at DESC",
        )?;
        type Row = (String, String, String, Option<String>, String, Option<String>, i64, String);
        let rows: Vec<Row> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, title, cwd, model_ref, agent, agent_model, updated_at, json)| {
                let u: crate::usage::CodeUsageState = serde_json::from_str(&json).ok()?;
                Some(CodeUsageRow { id, title, cwd, model_ref, agent, agent_model, updated_at, usage: u.view().totals })
            })
            .collect())
    }

    // ---- settings ----

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }
}

/// `window` (a stretch of a transcript's text) on one line, each of `terms` wrapped in \u{1}…\u{2} (ASCII
/// case-insensitive), and a leading `…` when `cut` says it starts mid-text.
fn mark_snippet(window: &str, terms: &[String], cut: bool) -> String {
    let flat: String = window.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
    let lower = flat.to_ascii_lowercase();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        let t = t.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = lower[from..].find(&t) {
            spans.push((from + at, from + at + t.len()));
            from += at + t.len().max(1);
        }
    }
    spans.sort();
    let mut out = String::with_capacity(flat.len() + 8);
    if cut {
        out.push('…');
    }
    let mut at = 0;
    for (a, b) in spans {
        if a < at {
            continue;
        }
        out.push_str(&flat[at..a]);
        out.push('\u{1}');
        out.push_str(&flat[a..b]);
        out.push('\u{2}');
        at = b;
    }
    out.push_str(&flat[at..]);
    out
}

/// Turn free text into an FTS5 query: each term quoted, the last one a prefix match.
fn fts_query(q: &str) -> Option<String> {
    let terms: Vec<String> = q
        .split_whitespace()
        .map(|t| t.replace('"', ""))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    let (last, rest) = terms.split_last()?;
    let mut out = rest.join(" ");
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(last);
    out.push('*');
    Some(out)
}

fn map_conversation(r: &rusqlite::Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: r.get(0)?,
        title: r.get(1)?,
        model_ref: r.get(2)?,
        system_prompt: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        pinned: r.get(6)?,
        archived_at: r.get(7)?,
        kind: r.get(8)?,
        gbot_target: r.get(9)?,
        gbot_cursor: r.get(10)?,
    })
}

fn map_attachment(r: &rusqlite::Row<'_>) -> rusqlite::Result<Attachment> {
    Ok(Attachment {
        id: r.get(0)?,
        sha256: r.get(1)?,
        name: r.get(2)?,
        mime: r.get(3)?,
        kind: r.get(4)?,
        size: r.get(5)?,
        path: r.get(6)?,
    })
}

fn map_library_role(r: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryRole> {
    Ok(LibraryRole { id: r.get(0)?, name: r.get(1)?, prompt: r.get(2)?, takeover: r.get(3)?, agent: r.get(4)?, model_ref: r.get(5)?, updated_at: r.get(6)? })
}

fn map_code_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<CodeSession> {
    Ok(CodeSession {
        id: r.get(0)?,
        cwd: r.get(1)?,
        acp_session_id: r.get(2)?,
        title: r.get(3)?,
        model_ref: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        pinned: r.get(7)?,
        activity: r.get(8)?,
        agent: r.get(9)?,
        agent_model: r.get(10)?,
        host_node: r.get(11)?,
        epoch: r.get(12)?,
        permission_mode: r.get(13)?,
        archived_at: r.get(14)?,
        title_manual: r.get(15)?,
        created_by: r.get(16)?,
        role_id: r.get(17)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pb-20261223-05: the last step of deleting a model in use moves only what other computers host, and does all or
    /// nothing.
    #[test]
    fn delete_model_repoints_other_hosts_sessions_or_changes_nothing() {
        let dir = crate::test_support::TestDir::new("pb", "db-delete-model");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO providers (id, name, kind, base_url, created_at) VALUES ('p', 'p', 'anthropic', 'https://example.invalid', 0);
                 INSERT INTO models (id, provider_id, model_id, display_name) VALUES ('a', 'p', 'a', 'a'), ('b', 'p', 'b', 'b');",
            )
        })
        .unwrap();
        let mk = |model: &str, agent: &str, host: Option<&str>| {
            let id = db.create_code_session("/tmp", Some(model), agent, "default").unwrap().id;
            if let Some(h) = host {
                db.with_conn(|c| c.execute("UPDATE code_sessions SET host_node = ?2 WHERE id = ?1", [id.as_str(), h])).unwrap();
            }
            id
        };
        let on = |id: &str| db.get_code_session(id).unwrap().unwrap().model_ref.unwrap();
        let (far, far_archived) = (mk("a", "patchbay", Some("far")), mk("a", "grok", Some("far")));
        db.set_code_session_archived(&far_archived, true).unwrap();
        let (other, claude) = (mk("b", "patchbay", None), mk("a", "claude-code", None));
        let listed = db.sessions_on_model("a").unwrap();
        assert_eq!(listed.len(), 2, "an agent with its own models does not use it");
        assert_eq!(listed.iter().filter(|s| s.archived).count(), 1);
        // The query's agents are the ones that run on Patchbay's models.
        for k in crate::code::agents::AgentKind::ALL {
            assert_eq!(RUNS_ON_MODEL.contains(&format!("'{}'", k.id())), k.uses_patchbay_models(), "{}", k.id());
        }

        let unchanged = |why: &str| {
            assert!(db.get_model("a").unwrap().is_some(), "{why}");
            assert_eq!((on(&far).as_str(), on(&far_archived).as_str()), ("a", "a"), "{why}");
        };
        for bad in ["a", "nope"] {
            assert!(db.repoint_and_delete_model("a", bad, false).is_err());
            unchanged(bad);
        }
        assert!(db.repoint_and_delete_model("a", "b", true).is_err());
        unchanged("nothing is moved to a ChatGPT model here");
        let here = mk("a", "patchbay", None);
        assert!(db.repoint_and_delete_model("a", "b", false).is_err());
        unchanged("a session hosted here was not switched");
        assert_eq!(on(&here), "a");
        db.update_code_session(&here, None, None, Some("b")).unwrap();
        db.with_conn(|c| c.execute_batch("CREATE TEMP TRIGGER no_delete BEFORE DELETE ON models BEGIN SELECT RAISE(ABORT, 'no'); END")).unwrap();
        assert!(db.repoint_and_delete_model("a", "b", false).is_err());
        unchanged("the delete failed after the move");
        db.with_conn(|c| c.execute_batch("DROP TRIGGER no_delete")).unwrap();

        db.repoint_and_delete_model("a", "b", false).unwrap();
        assert!(db.get_model("a").unwrap().is_none());
        for id in [&far, &far_archived, &other, &here] {
            assert_eq!(on(id), "b");
        }
        assert_eq!(on(&claude), "a", "left as it was");
    }

    /// Saving model settings refuses every reserved extra body field of the provider's wire format, and
    /// one format's field is fine in another (`mcp_servers` on Gemini, `instructions` on Anthropic).
    #[test]
    fn extra_body_reserved_fields_are_refused_on_save_per_format() {
        use patchbay_llm::WireFormat::*;
        let with = |key: &str| ModelParams {
            extra_body: Some(serde_json::Map::from_iter([(key.to_owned(), serde_json::json!(1))])),
            ..Default::default()
        };
        for format in [ChatCompletions, Responses, Anthropic, Gemini] {
            for field in patchbay_llm::wire::reserved_body_fields(format) {
                let e = with(field).validate(format).unwrap_err();
                assert!(e.contains(field), "{format:?} {field}: {e}");
            }
            assert!(with("top_k").validate(format).is_ok());
        }
        for (format, field) in [
            (Responses, "instructions"),
            (Responses, "previous_response_id"),
            (Responses, "conversation"),
            (Responses, "store"),
            (Anthropic, "mcp_servers"),
            (Anthropic, "container"),
            (ChatCompletions, "web_search_options"),
            (Gemini, "cachedContent"),
        ] {
            assert!(with(field).validate(format).is_err(), "{format:?} {field}");
        }
        // Not reserved where the format has no such field.
        assert!(with("mcp_servers").validate(Gemini).is_ok());
        assert!(with("instructions").validate(Anthropic).is_ok());
    }

    /// The extra body is synced to every computer, so a key in it is refused at save: any depth, any
    /// case, by word (`max_tokens` stays allowed). The error names the path and points at the key fields.
    #[test]
    fn extra_body_refuses_credential_like_keys_at_any_depth() {
        use patchbay_llm::WireFormat::*;
        let with = |v: serde_json::Value| ModelParams { extra_body: v.as_object().cloned(), ..Default::default() };
        for key in [
            "api_key", "apikey", "API_KEY", "apiKey", "APIKey", "api-key", "x-api-key", "api_keys", "Authorization", "authorization",
            "token", "Token", "access_token", "accessToken", "auth_token", "secret", "client_secret", "secrets", "password", "passwd",
            "bearer", "Bearer", "credentials", "credential", "private_key", "privateKey", "access_key", "accessKey", "secret_access_key",
            "v2Token", "2Token", "token2", "secret2", "apikey2", "XAPIKey", "OPENAIAPIKey", "X-Auth-Token",
        ] {
            let e = with(serde_json::json!({ key: "x" })).validate(ChatCompletions).unwrap_err();
            assert!(e.contains(&format!("extra body field {key} ")) && e.contains("keychain") && e.contains("header fields"), "{key}: {e}");
            let nested = with(serde_json::json!({"chat_template_kwargs": {"deep": [{ key: "x" }]}}));
            let e = nested.validate(Gemini).unwrap_err();
            assert!(e.contains(&format!("chat_template_kwargs.deep[0].{key} ")), "{key} nested: {e}");
            // The same key one level down in an object (no array).
            let e = with(serde_json::json!({"headers": { key: "x" }})).validate(Anthropic).unwrap_err();
            assert!(e.contains(&format!("headers.{key} ")), "{key} in an object: {e}");
        }
        for key in [
            "max_tokens", "max_completion_tokens", "budget_tokens", "reasoning_budget_tokens", "maxTokens", "top_k", "min_p",
            "presence_penalty", "chat_template_kwargs", "enable_thinking", "tokenizer", "author", "keyboard", "secretary", "seed",
            "thinking_budget",
        ] {
            for format in [ChatCompletions, Responses, Anthropic, Gemini] {
                assert!(with(serde_json::json!({ key: 1 })).validate(format).is_ok(), "{key} must be allowed ({format:?})");
                assert!(with(serde_json::json!({"outer": [{ key: 1 }]})).validate(format).is_ok(), "{key} nested must be allowed ({format:?})");
            }
        }
        // A very long key name (a pasted key) is cut short in the error.
        let long = format!("sk-{}", "a".repeat(200));
        let e = with(serde_json::json!({ long.as_str(): {"token": 1} })).validate(Gemini).unwrap_err();
        assert!(!e.contains(&"a".repeat(100)) && e.contains('…'), "{e}");
        // The refusal names the key path and the rule, never the value it was given.
        for planted in [
            serde_json::json!({"api_key": "PARAMS_SECRET"}),
            serde_json::json!({"headers": {"Authorization": "Bearer PARAMS_SECRET"}}),
            serde_json::json!({"a": [{"client_secret": "PARAMS_SECRET"}]}),
        ] {
            let e = with(planted).validate(Responses).unwrap_err();
            assert!(!e.contains("PARAMS_SECRET") && !e.contains("Bearer"), "the value leaked into the error: {e}");
        }
        // A key only in a value is not read (documented limit).
        assert!(with(serde_json::json!({"note": "api_key"})).validate(ChatCompletions).is_ok());
        // A reserved field is still reported as reserved, not as a credential.
        assert!(with(serde_json::json!({"model": "x"})).validate(ChatCompletions).unwrap_err().contains("set by Patchbay"));
    }

    #[test]
    fn name_words_split_like_a_reader_would() {
        assert_eq!(name_words("apiKey"), ["api", "key"]);
        assert_eq!(name_words("APIKey"), ["api", "key"]);
        assert_eq!(name_words("x-api_key"), ["x", "api", "key"]);
        assert_eq!(name_words("max_tokens"), ["max", "tokens"]);
        assert_eq!(name_words("accessToken2"), ["access", "token2"]);
        assert_eq!(name_words("v2Token"), ["v2", "token"]);
        assert_eq!(name_words("XAPIKey"), ["xapi", "key"]);
        assert_eq!(name_words("top_k"), ["top", "k"]);
    }

    /// The settings page keeps a copy of the reserved lists (`src/lib/reservedBodyFields.ts`); it must
    /// hold exactly what `reserved_body_fields` says for the format each provider kind uses.
    #[test]
    fn reserved_lists_match_the_settings_page() {
        let ts = include_str!("../../src/lib/reservedBodyFields.ts");
        for kind in [ProviderKind::OpenaiChat, ProviderKind::OpenaiResponses, ProviderKind::Anthropic, ProviderKind::Gemini] {
            let key = format!("  {}: [", kind.as_str());
            let start = ts.find(&key).unwrap_or_else(|| panic!("{} missing from reservedBodyFields.ts", kind.as_str())) + key.len();
            let list = &ts[start..start + ts[start..].find(']').expect("list end")];
            let mut page: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
            let mut rust = patchbay_llm::wire::reserved_body_fields(crate::providers::wire_format(&kind));
            page.sort_unstable();
            rust.sort_unstable();
            assert_eq!(page, rust, "{}: the settings page and the backend disagree", kind.as_str());
        }
    }

    /// The folder is the second value: keep it for the whole test, it is removed when dropped.
    fn temp_db() -> (Db, crate::test_support::TestDir) {
        let dir = crate::test_support::TestDir::new("pb", "db");
        (Db::open(&dir.join("db.sqlite")).unwrap(), dir)
    }

    fn reset_cache_misses(db: &Db) -> i32 {
        let conn = db.conn();
        let mut misses = 0;
        let mut highwater = 0;
        // The connection stays open and locked for the duration of the call.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                conn.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                &mut misses,
                &mut highwater,
                1,
            )
        };
        assert_eq!(rc, rusqlite::ffi::SQLITE_OK);
        misses
    }

    #[test]
    fn the_stale_check_and_the_session_list_do_not_read_transcripts() {
        let (db, dir) = temp_db();
        db.with_conn(|conn| {
            // Revisions 0 and 1 store no payload bytes and may hide overflow reads.
            conn.execute_batch(
                "WITH RECURSIVE sessions(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM sessions WHERE n < 20)
                 INSERT INTO code_sessions (id, cwd, title, created_at, updated_at, transcript_json, activity, agent, transcript_rev)
                 SELECT 'session-' || n, '/work', 'Session', n, n,
                        char(34) || hex(zeroblob(524288)) || char(34), 'idle', 'claude-code', 2 FROM sessions;
                 INSERT INTO code_search_index (session_id, rev) SELECT id, transcript_rev FROM code_sessions;",
            )
            .unwrap();
        });
        drop(db);

        // Reopen for each measurement so an earlier query cannot warm the SQLite page cache.
        let measure = |query: fn(&Db)| {
            let db = Db::open(&dir.join("db.sqlite")).unwrap();
            reset_cache_misses(&db);
            query(&db);
            reset_cache_misses(&db)
        };
        let count = measure(|db| assert_eq!(Db::stale_count(&db.conn()).unwrap(), 0));
        let stale = measure(|db| assert!(db.stale_code_search(1).unwrap().is_empty()));
        let list = measure(|db| assert_eq!(db.list_code_sessions().unwrap().len(), 20));
        assert!(
            [count, stale, list].into_iter().all(|misses| misses < 200),
            "expected fewer than 200 page reads each: stale_count={count}, stale_code_search={stale}, list_code_sessions={list}"
        );
    }

    #[test]
    fn the_session_list_is_answered_from_its_index() {
        let (db, _dir) = temp_db();
        let conn = db.conn();
        let plan = |sql: &str| {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n")
        };
        let list = plan(Db::LIST_CODE_SESSIONS);
        let stale = plan(&format!("SELECT count(*) {}", Db::STALE));
        assert!(
            list.contains("USING COVERING INDEX code_sessions_list") && stale.contains("code_sessions_search_rev"),
            "expected session indexes in query plans:\nlist:\n{list}\nstale:\n{stale}"
        );
    }

    #[test]
    fn session_scans_preserve_staleness_and_newest_first_order() {
        let (db, _dir) = temp_db();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO code_sessions (id, cwd, title, created_at, updated_at, transcript_json, transcript_rev) VALUES
                 ('current', '/work', 'Current', 0, 3, '[]', 2),
                 ('never-indexed', '/work', 'Never indexed', 0, 1, '[]', 2),
                 ('no-transcript', '/work', 'No transcript', 0, 4, NULL, 0),
                 ('stale', '/work', 'Stale', 0, 2, '[]', 3);
                 INSERT INTO code_search_index (session_id, rev) VALUES ('stale', 2), ('current', 2);",
            )
            .unwrap();
        });
        assert_eq!(Db::stale_count(&db.conn()).unwrap(), 2);
        let ids = |limit| db.stale_code_search(limit).unwrap().into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(1), ["stale"]);
        assert_eq!(ids(4), ["stale", "never-indexed"]);
        let listed: Vec<_> = db.list_code_sessions().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(listed, ["no-transcript", "current", "stale", "never-indexed"]);
    }

    /// pb-20261230-02: a role title is pinned over an automatic title, never over one a person typed.
    #[test]
    fn pinning_a_role_title_never_replaces_a_typed_title() {
        let (db, _dir) = temp_db();
        let id = db.create_code_session("/tmp/proj", None, "grok", "default").unwrap().id;
        let row = || db.get_code_session(&id).unwrap().map(|s| (s.title, s.title_manual)).unwrap();
        db.set_code_session_title(&id, "automatic", false).unwrap();
        assert!(db.pin_code_session_title_if_automatic(&id, "Plain: proj - 2026-12-30").unwrap());
        assert_eq!(row(), ("Plain: proj - 2026-12-30".into(), true));
        db.set_code_session_title(&id, "typed", true).unwrap();
        assert!(!db.pin_code_session_title_if_automatic(&id, "Plain: proj - 2026-12-31").unwrap());
        assert_eq!(row(), ("typed".into(), true));
    }

    /// pb-20261117-04: the role library round-trips, a session carries a role label, a delete leaves the label
    /// dangling, and reopening the database (the migration list runs again) keeps everything.
    #[test]
    fn the_role_library_round_trips_and_survives_a_reopen() {
        let (db, dir) = temp_db();
        let path = dir.join("db.sqlite");
        let r = db.save_library_role(None, "Desk", "text", true, Some("grok"), Some("pb-m1")).unwrap();
        assert_eq!((r.agent.as_deref(), r.model_ref.as_deref()), (Some("grok"), Some("pb-m1")));
        let again = db.save_library_role(Some(&r.id), "Desk 2", "text 2", false, None, None).unwrap();
        assert_eq!((again.id.as_str(), again.name.as_str(), again.prompt.as_str(), again.takeover), (r.id.as_str(), "Desk 2", "text 2", false));
        assert_eq!((again.agent.as_deref(), again.model_ref.as_deref()), (None, None), "cleared defaults stay cleared");
        let s = db.create_code_session("/w", None, "grok", "default").unwrap();
        assert!(s.role_id.is_none());
        db.set_code_session_role(&s.id, Some(&r.id)).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.list_library_roles().unwrap().len(), 1);
        assert_eq!(db.get_code_session(&s.id).unwrap().unwrap().role_id.as_deref(), Some(r.id.as_str()));
        db.delete_library_role(&r.id).unwrap();
        assert!(db.get_library_role(&r.id).unwrap().is_none());
        assert_eq!(db.get_code_session(&s.id).unwrap().unwrap().role_id.as_deref(), Some(r.id.as_str()), "the label dangles");
    }

    /// pb-20261111-22: migrations apply BY INDEX — a DB already migrated through #434's
    /// `extra_names` (user_version 19) must gain `active_turn_since` LAST (user_version 20),
    /// keep the provider's ExtraNames data, and not re-migrate on reopen. The migration-swap
    /// plant (mine before #434's) turns this red while the rest of the suite stays green.
    #[test]
    fn upgrade_from_extra_names_adds_active_turn_since_last() {
        let dir = crate::test_support::TestDir::new("pb", "migrate-upgrade");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let idx = MIGRATIONS.iter().position(|m| m.contains("extra_names")).expect("#434 migration present");
        let mine = MIGRATIONS
            .iter()
            .position(|m| m.contains("active_turn_since"))
            .expect("active_turn_since migration present");
        assert_eq!(idx + 1, 19, "extra_names ends the staging era at user_version 19");
        assert!(mine > idx, "active_turn_since must be APPENDED after extra_names (index order)");
        {
            // A DB exactly as David's staging build has it: through extra_names, with data.
            let conn = Connection::open(&path).unwrap();
            for (i, sql) in MIGRATIONS.iter().enumerate().take(idx + 1) {
                conn.execute_batch(sql).unwrap();
                conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
            }
            conn.execute(
                "INSERT INTO providers (id, name, kind, base_url, created_at, extra_names) VALUES ('p1', 'P', 'openai-chat', 'http://x', 1, '[\"X-Api-Key\"]')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO code_sessions (id, cwd, title, created_at, updated_at) VALUES ('s1', '/w', 'T', 1, 1)",
                [],
            )
            .unwrap();
        }
        // The upgrade: Db::open applies whatever is left (from index 19 on).
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.with_conn(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).unwrap(),
            MIGRATIONS.len() as i64,
            "the remaining migrations ran"
        );
        db.with_conn(|c| {
            let cols: Vec<String> = c
                .prepare("SELECT name FROM pragma_table_info('code_sessions')")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(cols.iter().any(|c| c == "active_turn_since"), "the column exists: {cols:?}");
            let names: String = c
                .query_row("SELECT extra_names FROM providers WHERE id = 'p1'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(names, r#"["X-Api-Key"]"#, "ExtraNames data intact");
        });
        db.set_code_session_active_turn("s1", Some(7)).unwrap();
        assert_eq!(db.code_sessions_with_active_turn().unwrap(), vec!["s1".to_string()]);
        // Reopen: re-running a migration would fail on a duplicate column — opening twice and
        // staying at the same version proves it does not re-migrate.
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.with_conn(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).unwrap(),
            MIGRATIONS.len() as i64,
            "reopen does not re-migrate"
        );
        assert_eq!(db.code_session_active_turn("s1").unwrap(), Some(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_session_activity_is_stored_without_bumping_updated_at() {
        let (db, _dir) = temp_db();
        let s = db.create_code_session("/tmp", None, "grok", "default").unwrap();
        assert_eq!(db.get_code_session(&s.id).unwrap().unwrap().activity, None);
        db.set_code_session_activity(&s.id, "branch").unwrap();
        let got = db.get_code_session(&s.id).unwrap().unwrap();
        assert_eq!(got.activity.as_deref(), Some("branch"));
        assert_eq!(got.updated_at, s.updated_at);
        assert!(db.set_code_session_activity(&s.id, "nonsense").is_err());
    }

    #[test]
    fn code_usage_rows_carry_the_agent() {
        let (db, _dir) = temp_db();
        let s = db.create_code_session("/tmp", Some("m1"), "claude-code", "default").unwrap();
        db.set_code_usage(&s.id, &Default::default()).unwrap();
        let rows = db.code_usage_rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent, "claude-code");
        assert_eq!(rows[0].model_ref.as_deref(), Some("m1"));
    }

    #[test]
    fn lowering_a_creators_mode_lowers_the_sessions_it_created() {
        let (db, _dir) = temp_db();
        let creator = db.create_code_session("/p", None, "grok", "always-approve").unwrap();
        let child = db.create_code_session("/p", None, "grok", "always-approve").unwrap();
        let grand = db.create_code_session("/p", None, "grok", "auto").unwrap();
        db.set_code_session_created_by(&child.id, &creator.id).unwrap();
        db.set_code_session_created_by(&grand.id, &child.id).unwrap();
        let mode = |id: &str| db.get_code_session(id).unwrap().unwrap().permission_mode;
        db.set_code_session_permission_mode(&creator.id, "auto").unwrap();
        assert_eq!((mode(&child.id), mode(&grand.id)), ("auto".into(), "auto".into()));
        db.set_code_session_permission_mode(&creator.id, "default").unwrap();
        assert_eq!((mode(&child.id), mode(&grand.id)), ("default".into(), "default".into()));
        // Raising the creator's mode leaves them alone.
        db.set_code_session_permission_mode(&creator.id, "always-approve").unwrap();
        assert_eq!(mode(&child.id), "default");
    }

    #[test]
    fn setting_a_mode_returns_exactly_the_created_sessions_it_lowered() {
        let (db, _dir) = temp_db();
        let mk = |mode: &str, by: Option<&str>| {
            let id = db.create_code_session("/p", None, "grok", mode).unwrap().id;
            if let Some(by) = by {
                db.set_code_session_created_by(&id, by).unwrap();
            }
            id
        };
        let creator = mk("always-approve", None);
        let child = mk("always-approve", Some(&creator));
        let grand = mk("auto", Some(&child));
        let strict = mk("default", Some(&creator));
        let _other = mk("always-approve", None);
        let set = |mode: &str| {
            let mut ids = db.set_code_session_permission_mode(&creator, mode).unwrap().lowered;
            ids.sort();
            ids
        };
        let sorted = |mut ids: Vec<String>| {
            ids.sort();
            ids
        };
        assert_eq!(set("auto"), [child.clone()], "the grandchild was at auto already");
        assert_eq!(set("default"), sorted(vec![child, grand]));
        assert!(set("default").is_empty(), "nothing left to lower");
        assert!(set("always-approve").is_empty(), "raising lowers nobody");
        assert_eq!(db.get_code_session(&strict).unwrap().unwrap().permission_mode, "default");
    }

    #[test]
    fn a_looser_session_below_a_stricter_one_is_lowered_too() {
        let (db, _dir) = temp_db();
        let mk = |mode: &str, by: Option<&str>| {
            let id = db.create_code_session("/p", None, "grok", mode).unwrap().id;
            if let Some(by) = by {
                db.set_code_session_created_by(&id, by).unwrap();
            }
            id
        };
        let creator = mk("always-approve", None);
        let child = mk("default", Some(&creator));
        let grand = mk("always-approve", Some(&child));
        // A loop in the creation tree ends the walk instead of repeating it.
        db.set_code_session_created_by(&creator, &grand).unwrap();
        let change = db.set_code_session_permission_mode(&creator, "auto").unwrap();
        assert_eq!(change.lowered, [grand.clone()]);
        assert_eq!(change.check, [child.clone(), grand.clone()], "a strict row is still checked");
        let mode = |id: &str| db.get_code_session(id).unwrap().unwrap().permission_mode;
        assert_eq!((mode(&child).as_str(), mode(&grand).as_str()), ("default", "auto"));
        // Saved again: nothing to lower, all to check. Raised: neither.
        let again = db.set_code_session_permission_mode(&creator, "auto").unwrap();
        assert_eq!((again.lowered.len(), again.check.len()), (0, 2));
        let raised = db.set_code_session_permission_mode(&creator, "always-approve").unwrap();
        assert!(raised.lowered.is_empty() && raised.check.is_empty());
    }

    #[test]
    fn a_mode_is_restored_only_when_nothing_wrote_it_since_and_within_the_creators() {
        let (db, _dir) = temp_db();
        let creator = db.create_code_session("/p", None, "codex", "always-approve").unwrap().id;
        let child = db.create_code_session("/p", None, "codex", "always-approve").unwrap().id;
        db.set_code_session_created_by(&child, &creator).unwrap();
        let mode = || db.get_code_session(&child).unwrap().unwrap().permission_mode;
        // Written again, with the same value: that one stands.
        let first = db.set_code_session_permission_mode(&child, "default").unwrap();
        db.set_code_session_permission_mode(&child, "default").unwrap();
        assert!(db.restore_code_session_permission_mode(&child, &first).unwrap().is_none());
        assert_eq!(mode(), "default");
        // Untouched: restored.
        db.set_code_session_permission_mode(&child, "always-approve").unwrap();
        let change = db.set_code_session_permission_mode(&child, "default").unwrap();
        assert!(db.restore_code_session_permission_mode(&child, &change).unwrap().is_some());
        assert_eq!(mode(), "always-approve");
        // The creator was lowered meanwhile, which didn't write the (stricter) child.
        let change = db.set_code_session_permission_mode(&child, "default").unwrap();
        db.set_code_session_permission_mode(&creator, "auto").unwrap();
        assert!(db.restore_code_session_permission_mode(&child, &change).unwrap().is_some());
        assert_eq!(mode(), "auto");
    }

    #[test]
    fn a_created_session_is_capped_to_its_creators_mode_and_never_raised() {
        let (db, _dir) = temp_db();
        let creator = db.create_code_session("/p", None, "grok", "auto").unwrap().id;
        let child = db.create_code_session("/p", None, "grok", "always-approve").unwrap().id;
        let cap = || db.cap_code_session_mode_to_creator(&child).unwrap();
        assert_eq!(cap(), "always-approve", "no creator, no cap");
        db.set_code_session_created_by(&child, &creator).unwrap();
        assert_eq!(cap(), "auto");
        assert_eq!(db.get_code_session(&child).unwrap().unwrap().permission_mode, "auto");
        db.set_code_session_permission_mode(&creator, "always-approve").unwrap();
        assert_eq!(cap(), "auto");
    }

    #[test]
    fn code_session_permission_mode_is_stored() {
        let (db, _dir) = temp_db();
        let s = db.create_code_session("/tmp", None, "grok", "auto").unwrap();
        assert_eq!(s.permission_mode, "auto");
        db.set_code_session_permission_mode(&s.id, "always-approve").unwrap();
        let got = db.get_code_session(&s.id).unwrap().unwrap();
        assert_eq!(got.permission_mode, "always-approve");
        assert_eq!(got.updated_at, s.updated_at);
        assert!(db.set_code_session_permission_mode(&s.id, "yolo").is_err());
    }

    /// A Grok Bot conversation: no model, the target addressed by `gbot` under a readable
    /// title, and a cursor that stays local to this node (docs/design/grok-bot.md).
    #[test]
    fn a_gbot_conversation_keeps_its_target_title_and_local_cursor() {
        let (db, _dir) = temp_db();
        let c = db.create_gbot_conversation("bot-123", Some("Researcher")).unwrap();
        assert_eq!(c.kind, "gbot");
        assert_eq!(c.gbot_target.as_deref(), Some("bot-123"));
        assert_eq!(c.title, "Researcher");
        assert_eq!(c.model_ref, None);
        assert_eq!(c.gbot_cursor, None);

        // No title given: the target itself is the title.
        let t = db.create_gbot_conversation("Launch", None).unwrap();
        assert_eq!(t.title, "Launch");

        // The cursor round-trips through both reads and never leaves the struct's local half.
        db.set_gbot_cursor(&c.id, "entry-9").unwrap();
        let got = db.get_conversation(&c.id).unwrap().unwrap();
        assert_eq!(got.gbot_cursor.as_deref(), Some("entry-9"));
        assert!(db
            .list_conversations()
            .unwrap()
            .iter()
            .any(|x| x.id == c.id && x.kind == "gbot" && x.gbot_cursor.as_deref() == Some("entry-9")));

        // An ordinary conversation is `llm` by default, so every existing reader keeps working.
        let plain = db.create_conversation(None).unwrap();
        assert_eq!(plain.kind, "llm");
        assert_eq!(plain.gbot_target, None);
    }

    #[test]
    fn archiving_keeps_the_row_and_its_place() {
        let (db, _dir) = temp_db();
        let c = db.create_conversation(None).unwrap();
        let s = db.create_code_session("/tmp", None, "grok", "default").unwrap();
        db.set_conversation_archived(&c.id, true).unwrap();
        db.set_code_session_archived(&s.id, true).unwrap();
        let got_c = db.get_conversation(&c.id).unwrap().unwrap();
        let got_s = db.get_code_session(&s.id).unwrap().unwrap();
        assert!(got_c.archived_at.is_some() && got_s.archived_at.is_some());
        // Not activity: the lists keep their order.
        assert_eq!((got_c.updated_at, got_s.updated_at), (c.updated_at, s.updated_at));
        assert!(db.list_conversations().unwrap().iter().any(|x| x.id == c.id && x.archived_at.is_some()));
        db.set_conversation_archived(&c.id, false).unwrap();
        db.set_code_session_archived(&s.id, false).unwrap();
        assert_eq!(db.get_conversation(&c.id).unwrap().unwrap().archived_at, None);
        assert_eq!(db.get_code_session(&s.id).unwrap().unwrap().archived_at, None);
    }

    #[test]
    fn stale_sessions_skip_pinned_archived_fresh_and_foreign_ones() {
        let (db, _dir) = temp_db();
        let mk = || db.create_code_session("/tmp", None, "grok", "default").unwrap().id;
        let (old, pinned, archived, fresh, foreign) = (mk(), mk(), mk(), mk(), mk());
        db.set_code_session_pinned(&pinned, true).unwrap();
        db.set_code_session_archived(&archived, true).unwrap();
        db.set_code_session_host(&foreign, "other-node", "/tmp", None).unwrap();
        let cutoff = now_ms() + 1000;
        // Everything is older than the cutoff but `fresh`, whose cutoff is in the past.
        db.conn()
            .execute("UPDATE code_sessions SET updated_at = ?1 WHERE id = ?2", params![cutoff + 5000, fresh])
            .unwrap();
        assert_eq!(db.stale_code_session_ids(cutoff).unwrap(), [old]);
    }

    #[test]
    fn branches_and_switching() {
        let (db, _dir) = temp_db();
        let c = db.create_conversation(None).unwrap();
        let u1 = db.insert_message(&c.id, None, "user", "hello", None, &[]).unwrap();
        let a1 = db.insert_message(&c.id, Some(&u1), "assistant", "hi", None, &[]).unwrap();
        let u2 = db.insert_message(&c.id, Some(&a1), "user", "first question", None, &[]).unwrap();
        let _a2 = db.insert_message(&c.id, Some(&u2), "assistant", "first answer", None, &[]).unwrap();
        // Edit u2: a sibling under a1.
        let u2b = db.insert_message(&c.id, Some(&a1), "user", "edited question", None, &[]).unwrap();
        let a2b = db.insert_message(&c.id, Some(&u2b), "assistant", "second answer", None, &[]).unwrap();

        let path = db.list_messages(&c.id).unwrap();
        let texts: Vec<&str> = path.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(texts, ["hello", "hi", "edited question", "second answer"]);
        assert_eq!(path[2].sibling_ids, vec![u2.clone(), u2b.clone()]);
        assert_eq!(path[0].sibling_ids, vec![u1.clone()]);

        // Switch back to the first branch: its newest leaf becomes active.
        let leaf = db.latest_leaf(&u2).unwrap();
        db.set_active_leaf(&c.id, &leaf).unwrap();
        let texts: Vec<String> = db.list_messages(&c.id).unwrap().into_iter().map(|m| m.content).collect();
        assert_eq!(texts, ["hello", "hi", "first question", "first answer"]);
        assert_eq!(db.latest_leaf(&u2b).unwrap(), a2b);
    }

    #[test]
    fn full_text_search_tracks_inserts_updates_and_deletes() {
        let (db, _dir) = temp_db();
        let c = db.create_conversation(None).unwrap();
        db.update_conversation(&c.id, Some("Borrow checker"), None, None).unwrap();
        let u = db.insert_message(&c.id, None, "user", "explain lifetimes please", None, &[]).unwrap();
        let a = db.insert_message(&c.id, Some(&u), "assistant", "", None, &[]).unwrap();
        db.finish_message(&a, "Lifetimes scope borrows.", None, None, None).unwrap();

        let hits = db.search_messages("lifetim", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].conversation_title, "Borrow checker");
        assert!(hits.iter().any(|h| h.snippet.contains('\u{1}')));
        assert!(db.search_messages("scope borrow", 10).unwrap().len() == 1);
        assert!(db.search_messages("\"\"", 10).unwrap().is_empty());
        db.delete_conversation(&c.id).unwrap();
        assert!(db.search_messages("lifetimes", 10).unwrap().is_empty());
    }

    /// The file's schema version: it moves on every CREATE or DROP, so it shows a start that rewrote triggers.
    fn schema_version(db: &Db) -> i64 {
        db.with_conn(|c| c.query_row("PRAGMA schema_version", [], |r| r.get(0))).unwrap()
    }

    fn sync_triggers(db: &Db) -> Vec<String> {
        db.with_conn(|c| {
            c.prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'sync\\_a_\\_%' ESCAPE '\\' ORDER BY name")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    /// pb-20261202-04: opening a database whose sync triggers are current writes nothing, so a second
    /// connection that is writing is not held up by the open, and every connection has a busy timeout.
    #[test]
    fn opening_current_triggers_is_not_a_write_and_the_connection_waits_a_known_time() {
        let dir = crate::test_support::TestDir::new("pb", "open");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let first = Db::open(&path).unwrap();
        assert_eq!(first.with_conn(|c| c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))).unwrap(), 10_000);
        let before = schema_version(&first);
        let triggers = sync_triggers(&first);
        assert_eq!(triggers.len(), 3 * crate::mesh::sync::TABLES.len());
        drop(first);

        let again = Db::open(&path).unwrap();
        assert_eq!(schema_version(&again), before, "a start with current triggers rewrites no schema");
        assert_eq!(sync_triggers(&again), triggers);

        // A writer holds the file's write lock; the open must not wait for it.
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let third = Db::open(&path).unwrap();
        let took = started.elapsed();
        writer.execute_batch("COMMIT").unwrap();
        assert!(took < std::time::Duration::from_millis(500), "the open waited {took:?} on another connection's write");
        drop((again, third));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The compare is not a skip: a trigger that is missing or differs from what `TABLES` calls for is
    /// rewritten at the next start, and the change capture works after it.
    #[test]
    fn a_missing_or_changed_sync_trigger_is_put_right_at_open() {
        let dir = crate::test_support::TestDir::new("pb", "open-fix");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let db = Db::open(&path).unwrap();
        let triggers = sync_triggers(&db);
        let clocks = |db: &Db| -> i64 { db.with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'prompts'", [], |r| r.get(0))).unwrap() };
        drop(db);
        {
            let conn = Connection::open(&path).unwrap();
            // One gone (a migration that rebuilt a table does this), one with another body.
            conn.execute_batch("DROP TRIGGER sync_ai_prompts; DROP TRIGGER sync_au_prompts;
                 CREATE TRIGGER sync_au_prompts AFTER UPDATE ON prompts BEGIN SELECT 1; END;").unwrap();
        }
        let fixed = Db::open(&path).unwrap();
        assert_eq!(sync_triggers(&fixed), triggers, "all of them are back");
        let before = clocks(&fixed);
        fixed.with_conn(|c| c.execute("INSERT INTO prompts (id, name, content, created_at, updated_at) VALUES ('p', 'n', 'c', 1, 1)", [])).unwrap();
        assert!(clocks(&fixed) > before, "an insert is captured again");
        let n = clocks(&fixed);
        fixed.with_conn(|c| c.execute("UPDATE prompts SET content = 'd' WHERE id = 'p'", [])).unwrap();
        assert!(clocks(&fixed) >= n);
        let hlc_moved: i64 = fixed
            .with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'prompts' AND col = 'content' AND seq = (SELECT seq FROM sync_meta)", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(hlc_moved, 1, "the update is captured with the newest seq");
        drop(fixed);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worker_provenance_migration_is_idempotent() {
        let dir = crate::test_support::TestDir::new("pb", "provenance");
        let path = dir.join("db.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            // The database as it was just before the provenance migration (later migrations run on open).
            let at = MIGRATIONS.iter().position(|m| m.contains("CREATE TABLE IF NOT EXISTS worker_provenance_synced")).unwrap();
            for sql in &MIGRATIONS[..at] { conn.execute_batch(sql).unwrap(); }
            conn.pragma_update(None, "user_version", at as i64).unwrap();
        }
        let first = Db::open(&path).unwrap();
        let session = first.create_code_session("/tmp", None, "grok", "default").unwrap();
        first.record_worker_provenance(&session.id).unwrap();
        first.record_pending_first_launch(&session.id).unwrap();
        assert!(first.claim_pending_first_launch(&session.id).unwrap());
        let version = first.with_conn(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).unwrap();
        let schema: String = first.with_conn(|c| c.query_row("SELECT sql FROM sqlite_master WHERE name='worker_spawn_provenance'", [], |r| r.get(0))).unwrap();
        drop(first);
        let second = Db::open(&path).unwrap();
        assert_eq!(second.worker_provenance_claimed(&session.id).unwrap(), Some(false));
        assert!(!second.claim_pending_first_launch(&session.id).unwrap());
        assert_eq!(second.with_conn(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))).unwrap(), version);
        assert_eq!(second.with_conn(|c| c.query_row("SELECT sql FROM sqlite_master WHERE name='worker_spawn_provenance'", [], |r| r.get::<_, String>(0))).unwrap(), schema);
        drop(second);
        let _ = std::fs::remove_file(path);
    }

    /// The migration backfills the synced advisory table from existing local worker rows, and the backfilled
    /// row reaches peers (it shows up in `ops_since`).
    #[test]
    fn worker_provenance_backfill_migrates_existing_workers_and_syncs() {
        let dir = crate::test_support::TestDir::new("pb", "provenance-backfill");
        let path = dir.join("db.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            // The database as it was just before the provenance migration (later migrations run on open).
            let at = MIGRATIONS.iter().position(|m| m.contains("CREATE TABLE IF NOT EXISTS worker_provenance_synced")).unwrap();
            for sql in &MIGRATIONS[..at] { conn.execute_batch(sql).unwrap(); }
            conn.pragma_update(None, "user_version", at as i64).unwrap();
            conn.execute("INSERT INTO code_sessions (id, cwd, title, created_at, updated_at) VALUES ('w1', '/tmp', 't', 1, 1), ('p1', '/tmp', 't', 1, 1)", []).unwrap();
            conn.execute("INSERT INTO worker_spawn_provenance (session_id, claimed) VALUES ('w1', 1)", []).unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert!(db.worker_provenance_synced("w1").unwrap(), "an existing worker is backfilled");
        assert!(!db.worker_provenance_synced("p1").unwrap(), "an ordinary session is not");
        let ops = db.with_conn(|c| crate::mesh::sync::ops_since(c, &Default::default(), 10_000)).unwrap().ops;
        assert!(ops.iter().any(|o| o.t == crate::mesh::sync::WORKER_PROVENANCE_TABLE && o.k == "w1" && o.c == "recorded_at"), "the backfilled row syncs");
        assert!(!ops.iter().any(|o| o.t == crate::mesh::sync::WORKER_PROVENANCE_TABLE && o.k == "p1"));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn migration_links_existing_messages_into_a_chain() {
        let dir = crate::test_support::TestDir::new("pb", "db");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        {
            // A database as it was before message trees.
            let conn = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..4] {
                conn.execute_batch(sql).unwrap();
            }
            conn.pragma_update(None, "user_version", 4).unwrap();
            conn.execute_batch(
                "INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('c', 't', 1, 1);
                 INSERT INTO messages (id, conversation_id, role, content, created_at) VALUES
                   ('m1', 'c', 'user', 'one', 10), ('m2', 'c', 'assistant', 'two', 11),
                   ('m3', 'c', 'user', 'three', 12);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let ids: Vec<String> = db.list_messages("c").unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["m1", "m2", "m3"]);
        assert_eq!(db.search_messages("three", 5).unwrap().len(), 1);
    }

    /// The first `n` migrations without a transaction, as versions before pb-20261225-19 ran them.
    fn migrate_unguarded(conn: &Connection, n: usize) {
        for (i, sql) in MIGRATIONS[..n].iter().enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
        }
    }

    /// `user_version` and everything in `sqlite_master`.
    fn version_and_schema(conn: &Connection) -> (i64, Vec<(String, String, Option<String>)>) {
        let version = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        let schema = conn
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (version, schema)
    }

    /// pb-20261225-19: a migration that fails after its first statement leaves neither its schema change
    /// nor a new version, so the next start can run it from its beginning.
    #[test]
    fn a_migration_that_fails_halfway_leaves_nothing_and_can_run_again() {
        let dir = crate::test_support::TestDir::new("pb", "migrate-fail");
        let path = dir.join("db.sqlite");
        let first = "CREATE TABLE t (a INTEGER);";
        let mut conn = Connection::open(&path).unwrap();
        migrate(&mut conn, &[first]).unwrap();
        let before = version_and_schema(&conn);
        assert_eq!(before.0, 1);

        let bad = "ALTER TABLE t ADD COLUMN b INTEGER; INSERT INTO missing VALUES (1);";
        assert!(migrate(&mut conn, &[first, bad]).is_err());
        drop(conn);

        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(version_and_schema(&conn), before, "nothing of the failed migration stays");
        let good = "ALTER TABLE t ADD COLUMN b INTEGER; INSERT INTO t VALUES (1, 2);";
        migrate(&mut conn, &[first, good]).unwrap();
        assert_eq!(version_and_schema(&conn).0, 2);
        assert_eq!(conn.query_row("SELECT b FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }

    /// Every older version, an empty database included, ends with the schema and version that running the
    /// migrations without transactions gives.
    #[test]
    fn migrating_from_every_version_gives_the_same_schema_as_without_transactions() {
        let at_version = |n| {
            let conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            migrate_unguarded(&conn, n);
            conn
        };
        let want = version_and_schema(&at_version(MIGRATIONS.len()));
        assert_eq!(want.0, MIGRATIONS.len() as i64);
        for n in 0..=MIGRATIONS.len() {
            let mut conn = at_version(n);
            migrate(&mut conn, MIGRATIONS).unwrap_or_else(|e| panic!("from version {n}: {e}"));
            assert_eq!(version_and_schema(&conn), want, "from version {n}");
        }
    }

    /// Run `open` on two threads that both find the old version: a third connection holds the write lock
    /// until both have had time to read it and wait.
    fn open_twice_at_once<T: Send>(path: &Path, open: impl Fn() -> Result<T> + Sync) -> [Result<T>; 2] {
        let blocker = Connection::open(path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::scope(|s| {
            let (a, b) = (s.spawn(&open), s.spawn(&open));
            std::thread::sleep(std::time::Duration::from_millis(500));
            blocker.execute_batch("COMMIT").unwrap();
            [a.join().unwrap(), b.join().unwrap()]
        })
    }

    #[test]
    fn two_opens_at_once_run_each_migration_once() {
        let dir = crate::test_support::TestDir::new("pb", "migrate-twice");

        // Counted: the migration adds a row every time it runs.
        let path = dir.join("count.sqlite");
        let list = ["CREATE TABLE ran (n INTEGER);", "INSERT INTO ran VALUES (1);"];
        let mut conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        migrate(&mut conn, &list[..1]).unwrap();
        for r in open_twice_at_once(&path, || {
            let mut conn = Connection::open(&path)?;
            conn.busy_timeout(BUSY_TIMEOUT)?;
            migrate(&mut conn, &list)
        }) {
            r.unwrap();
        }
        assert_eq!(conn.query_row("SELECT count(*) FROM ran", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(version_and_schema(&conn).0, 2);

        // The real thing, on a database as version 19 left it. A repeated ALTER TABLE would fail.
        let path = dir.join("db.sqlite");
        let old = Connection::open(&path).unwrap();
        old.pragma_update(None, "journal_mode", "WAL").unwrap();
        migrate_unguarded(&old, 19);
        for db in open_twice_at_once(&path, || Db::open(&path)) {
            assert_eq!(db.unwrap().with_conn(|c| version_and_schema(c).0), MIGRATIONS.len() as i64);
        }
    }
}
