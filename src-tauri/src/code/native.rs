//! Patchbay's own coding agent (`crates/patchbay-agent`), run inside the app.
//!
//! The agent speaks ACP over an in-memory pipe, so `acp.rs` drives it like any other agent. This
//! module is its host: it gives the agent Patchbay's models, keys and settings.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use patchbay_agent::{ClaudeConfig, Host, Limits, ModelClient, ModelInfo, Settings};

use super::acp::NativeAgent;
use super::grok_cloud::delegate::Delegation;
use super::grok_config::{model_key, model_ref_from_key};
use crate::db::Db;
use crate::providers;

pub struct AppHost {
    db: Arc<Db>,
    data_dir: PathBuf,
    team_worker: bool,
    /// The Code session this agent serves, fixed for the host's life: the ChatGPT fence re-reads its row per request.
    session_id: String,
    delegation: Option<Arc<Delegation>>,
}

/// The factory `acp::spawn` calls to start the agent on its pipe.
pub fn launcher(db: Arc<Db>, data_dir: &Path, team_worker: bool, session_id: &str) -> NativeAgent {
    let delegation = (!team_worker)
        .then(|| Delegation::configured(&db, data_dir, session_id))
        .flatten()
        .map(Arc::new);
    let host = Arc::new(AppHost {
        db, data_dir: data_dir.to_path_buf(), team_worker, session_id: session_id.to_owned(), delegation,
    });
    Arc::new(move |reader, writer| {
        // A native session started on any path gets the scratch Claude home and the MCP gate first.
        #[cfg(test)]
        crate::test_support::isolate_agent_world();
        let host = host.clone();
        Box::pin(patchbay_agent::serve(host, reader, writer))
    })
}

#[cfg(test)]
impl AppHost {
    pub(crate) fn for_test(db: Arc<Db>, data_dir: &Path, session_id: &str) -> Self {
        AppHost { db, data_dir: data_dir.to_path_buf(), team_worker: false, session_id: session_id.to_owned(), delegation: None }
    }
}

/// Picker labels for `models`. A display name that more than one model shares gets its provider's
/// name in parentheses, so the same model from two providers can be told apart.
fn picker_names<'a>(models: &[crate::db::Model], provider_name: impl Fn(&str) -> Option<&'a str>) -> Vec<String> {
    models
        .iter()
        .map(|m| {
            let shared = models.iter().filter(|o| o.display_name == m.display_name).count() > 1;
            match provider_name(&m.provider_id) {
                Some(p) if shared => format!("{} ({p})", m.display_name),
                _ => m.display_name.clone(),
            }
        })
        .collect()
}

#[async_trait]
impl Host for AppHost {
    fn team_worker(&self) -> bool { self.team_worker }

    fn cloud_available(&self) -> bool {
        self.delegation.as_ref().is_some_and(|cloud| cloud.available(&self.db))
    }

    fn cloud_destination(&self) -> Option<String> {
        self.delegation.as_ref().map(|cloud| cloud.destination())
    }

    async fn cloud_agent(
        &self,
        action: &str,
        job: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let cloud = self.delegation.clone().ok_or_else(|| anyhow::anyhow!("Cloud delegation is unavailable"))?;
        let (db, action, job, prompt) = (
            self.db.clone(), action.to_owned(), job.map(str::to_owned), prompt.map(str::to_owned),
        );
        // Once submitted, let the operation finish recording remote IDs even if the turn stops.
        tokio::spawn(async move {
            cloud.execute(&db, &action, job.as_deref(), prompt.as_deref()).await
        })
        .await?
    }

    fn models(&self) -> Vec<ModelInfo> {
        let models = self.db.list_models().unwrap_or_default();
        let providers = self.db.list_providers().unwrap_or_default();
        let names = picker_names(
            &models,
            |id| providers.iter().find(|(p, _)| p.id == id).map(|(p, _)| p.name.as_str()),
        );
        models
            .into_iter()
            .zip(names)
            .map(|(m, name)| ModelInfo { id: model_key(&m.id), effort: m.params.reasoning_effort(), name })
            .collect()
    }

    async fn model_client(&self, model_id: &str) -> Result<ModelClient, String> {
        let model_ref = model_ref_from_key(model_id).ok_or_else(|| format!("unknown model {model_id}"))?;
        let mut resolved = providers::resolve(&self.db, model_ref).map_err(|e| format!("{e:#}"))?;
        let chatgpt = resolved.auth == providers::Auth::ChatgptLogin;
        if chatgpt {
            // Refused here already (point b re-checks on every request in `chatgpt_bearer`).
            if let Some(why) = crate::chatgpt_fence::refuse(&self.db, &self.data_dir, &self.session_id) {
                return Err(why.to_owned());
            }
        } else {
            providers::ensure_token(&mut resolved).await.map_err(|e| format!("{e:#}"))?;
        }
        let prefs = crate::prefs::load(&self.db);
        let engine = prefs.agent_engine;
        // The plan's usage limit (Claude or Grok) only guards a turn while "Stop at plan limit" is on.
        let plan_guarded = matches!(resolved.auth, providers::Auth::ClaudeLogin | providers::Auth::GrokLogin) && prefs.usage_limit.enabled;
        let mut cfg = if chatgpt { providers::chatgpt_config(&resolved) } else { providers::llm_config(&resolved) }
            .map_err(|e| e.to_string())?;
        cfg.cache_ttl = providers::agent_cache_ttl(&resolved);
        if let Some(n) = engine.request_retries {
            cfg.max_retries = n.min(10);
        }
        if let Some(s) = engine.idle_timeout_secs.filter(|s| *s > 0) {
            cfg.idle_timeout = std::time::Duration::from_secs(s.into());
        }
        // Unset: never shorter than the idle timeout (it used to cover the first byte too).
        cfg.first_byte_timeout = match engine.first_byte_timeout_secs.filter(|s| *s > 0) {
            Some(s) => std::time::Duration::from_secs(s.min(7200).into()),
            None => cfg.first_byte_timeout.max(cfg.idle_timeout),
        };
        let chatgpt = if chatgpt {
            // shortcut: no 5xx retry on the ChatGPT route; add a 5xx-only retry that never retries 429 if users hit
            // transient failures. (The client's own retry would loop on a plan-limit 429.)
            cfg.max_retries = 0;
            let registry = crate::chatgpt_fence::registry(&self.data_dir);
            let provider = resolved.provider.id.clone();
            let client = registry.client(&provider, &cfg)?;
            let source = Arc::new(crate::chatgpt_fence::FenceSource {
                registry: registry.clone(),
                db: self.db.clone(),
                data_dir: self.data_dir.clone(),
                session_id: self.session_id.clone(),
                model_ref: model_ref.to_owned(),
            });
            let base = cfg.clone();
            let with_effort = Arc::new(move |e| {
                let mut c = base.clone();
                c.effort = Some(e);
                registry.client(&provider, &c)
            });
            Some(patchbay_agent::Chatgpt { client, source, with_effort })
        } else {
            None
        };
        Ok(ModelClient {
            chatgpt,
            client: patchbay_llm::Client::new(cfg),
            system_prefix: providers::system_prefix(&resolved),
            context_window: resolved.model.context_window.and_then(|c| u64::try_from(c).ok()),
            auto_compact_percent: resolved.model.params.auto_compact_percent,
            auto_compact_cap: resolved.model.params.auto_compact_cap,
            plan_guarded,
            on_unauthorized: providers::unauthorized_hook(&resolved),
        })
    }

    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn web_search_key(&self) -> Option<String> {
        providers::web_search_key(&self.db).map(|(k, _)| k)
    }

    fn native_web_search(&self, model_id: &str) -> bool {
        model_ref_from_key(model_id)
            .and_then(|r| providers::resolve(&self.db, r).ok())
            .is_some_and(|r| providers::native_web_search(&r))
    }

    fn settings(&self) -> Settings {
        let prefs = crate::prefs::load(&self.db);
        let (e, d, c) = (prefs.agent_engine, Limits::default(), prefs.claude_config.clone());
        Settings {
            web_fetch: prefs.web_fetch,
            minify_prompts: prefs.minify_prompts,
            auto_compact_percent: prefs.auto_compact_percent.unwrap_or(0),
            auto_compact_cap: prefs.auto_compact_cap,
            instructions: prefs.agent_instructions,
            limits: Limits {
                max_steps: e.max_steps.map(|n| n.clamp(1, 10_000) as usize),
                subagent_max_steps: e.subagent_max_steps.map_or(d.subagent_max_steps, |n| n.clamp(1, 10_000) as usize),
                shell_timeout_ms: e.shell_timeout_secs.map_or(d.shell_timeout_ms, |s| u64::from(s.clamp(1, 600)) * 1000),
                goal_max_rounds: d.goal_max_rounds,
                image_budget_bytes: d.image_budget_bytes,
            },
            claude: agent_claude_config(c, self.team_worker),
            stable_prefix: e.stable_prefix,
            // Below 2 every repeat would be stopped before the warning could help.
            repeat_call_limit: e.repeat_call_limit.filter(|n| *n > 0).map(|n| n.clamp(2, 1000) as usize),
            mcp_park_minutes: park_minutes(e.mcp_park_minutes),
        }
    }

    fn read_pdf(&self, path: &Path, pages: Option<&str>) -> Result<String, String> {
        crate::attachments::pdf_text(path, pages).map_err(|e| format!("{e:#}"))
    }

    fn prepare_image(&self, bytes: &[u8], mime: &str) -> Result<(String, String), String> {
        match crate::attachments::prepare_image(bytes, mime).map_err(|e| format!("{e:#}"))? {
            crate::attachments::Prepared::Image { mime, b64 } => Ok((mime, b64)),
            crate::attachments::Prepared::Text { .. } => Err("not an image".into()),
        }
    }
}

/// Minutes idle before parking: unset = the agent's default, capped at a week; 0 = never.
fn park_minutes(pref: Option<u32>) -> u32 {
    pref.map_or(Settings::default().mcp_park_minutes, |n| n.min(10_080))
}

/// The preferences' Claude Code switches in the form the agent takes.
fn agent_claude_config(c: crate::prefs::ClaudeConfig, team_worker: bool) -> ClaudeConfig {
    ClaudeConfig {
        skills: c.skills && !team_worker,
        instructions: c.instructions,
        agents: c.agents && !team_worker,
        mcp_servers: c.mcp_servers && !team_worker,
        hooks: c.hooks && !team_worker,
        plugins: c.plugins && !team_worker,
        disabled_plugins: c.disabled_plugins,
        disabled_mcp_servers: c.disabled_mcp_servers,
        disabled_instructions: c.disabled_instructions,
        disabled_skills: c.disabled_skills,
    }
}

/// What goes into Patchbay's agent prompt, for Settings: the system prompt piece by piece, what
/// the Claude Code setup adds, and what is sent beside it. Built by the agent's own code from the
/// current preferences. `cwd` adds a project's instruction files and skills; `minify` overrides
/// the compact-prompts preference.
pub fn agent_prompt_preview(
    prefs: &crate::prefs::Preferences,
    cwd: Option<&Path>,
    model_name: &str,
    provider_prefix: Vec<String>,
    minify: Option<bool>,
) -> serde_json::Value {
    #[cfg(test)]
    crate::test_support::isolate_agent_world();
    let home = patchbay_agent::claude::home();
    let cwd = cwd
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.as_deref().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default());
    let config = agent_claude_config(prefs.claude_config.clone(), false);
    let preview = patchbay_agent::preview::build(&patchbay_agent::preview::PreviewRequest {
        cwd: &cwd,
        model_name,
        instructions: &prefs.agent_instructions,
        config: &config,
        minify: minify.unwrap_or(prefs.minify_prompts),
        web_fetch: prefs.web_fetch,
        provider_prefix,
    });
    serde_json::to_value(preview).unwrap_or(serde_json::Value::Null)
}

/// What Patchbay's agent finds in the user's Claude Code setup, for Settings: everything there,
/// whatever the switches say, with what's turned off marked. `cwd` adds a project's own setup.
pub fn claude_overview(prefs: &crate::prefs::Preferences, cwd: Option<&Path>) -> serde_json::Value {
    use patchbay_agent::claude;
    use serde_json::json;
    #[cfg(test)]
    crate::test_support::isolate_agent_world();
    let home = claude::home();
    let home = home.as_deref().filter(|h| h.is_dir());
    let c = &prefs.claude_config;
    // Discover with every part on; the UI shows the switches beside what they'd load.
    let all = ClaudeConfig::default();
    let cwd = cwd.filter(|p| p.is_dir());
    let project = cwd.map(Path::to_path_buf).unwrap_or_else(|| home.and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default());
    let roots = claude::roots(home, &project, &all);
    let plugins: Vec<_> = home.map(claude::plugins).unwrap_or_default();
    let item = |name: &str, description: &str, source: &claude::Source| json!({"name": name, "description": description, "source": source.label()});
    json!({
        "home": home,
        "project": cwd,
        "instructions": claude::instructions(home, &project, &all).into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "plugins": plugins.iter().map(|p| json!({
            "id": p.id,
            "name": p.name,
            "enabledInClaude": p.enabled,
            "disabled": c.disabled_plugins.contains(&p.id),
        })).collect::<Vec<_>>(),
        "commands": claude::commands(&roots).iter().map(|x| item(&x.name, &x.description, &x.source)).collect::<Vec<_>>(),
        "skills": claude::skills(&roots).iter().map(|x| item(&x.name, &x.description, &x.source)).collect::<Vec<_>>(),
        "agents": claude::agents(&roots).iter().map(|x| item(&x.name, &x.description, &x.source)).collect::<Vec<_>>(),
        "mcpServers": claude::mcp_servers(home, &project, &roots).iter().map(|e| json!({
            "name": e.name,
            "source": e.source.label(),
            "transport": e.transport,
            "disabled": c.disabled_mcp_servers.contains(&e.name),
        })).collect::<Vec<_>>(),
        "hooks": claude::hooks(home, &project, &roots).iter().map(|h| json!({
            "event": h.event,
            "matcher": h.matcher,
            "command": h.command,
            "source": h.source.label(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn park_minutes_defaults_to_15_caps_at_a_week_and_keeps_zero() {
        assert_eq!(super::park_minutes(None), 15);
        assert_eq!(super::park_minutes(Some(0)), 0);
        assert_eq!(super::park_minutes(Some(5)), 5);
        assert_eq!(super::park_minutes(Some(99_999)), 10_080);
    }

    use super::*;

    /// Raw SQL models a row received over mesh sync, bypassing save_model's validation.
    /// The catalog must keep the model visible, while a native turn refuses the same error.
    #[tokio::test]
    async fn synced_invalid_model_params_are_listed_and_refused_at_turn_start() {
        use crate::db::{AuthMode, ModelParams, Provider, ProviderKind};
        let root = crate::test_support::TestDir::new("pb", "params-read");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("db.sqlite");
        let db = Arc::new(Db::open(&path).unwrap());
        let provider = Provider {
            id: "params-provider".into(), name: "Params test".into(),
            kind: ProviderKind::OpenaiResponses, base_url: "http://127.0.0.1:1/v1".into(),
            has_key: false, auth_mode: AuthMode::ApiKey,
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        db.upsert_provider(&provider, None).unwrap();
        let original = model("params-model", &provider.id, "Synced model");
        db.upsert_model(&original).unwrap();
        let writer = rusqlite::Connection::open(&path).unwrap();
        let host = AppHost { db: db.clone(), data_dir: root.to_path_buf(), team_worker: false, session_id: String::new(), delegation: None };
        let oversized = serde_json::json!({"extraBody": {"padding": "x".repeat(16_385)}}).to_string();
        let cases = [
            ("{", "malformed"),
            (r#"{"maxConcurrent":"PARAMS_SECRET"}"#, "invalid types"),
            (r#"{"extraBody":{"instructions":"PARAMS_SECRET"}}"#, "instructions"),
            // A credential-like key name is refused with its path; the value is never in the text.
            (r#"{"extraBody":{"api_key":"PARAMS_SECRET"}}"#, "extra body field api_key looks like a credential"),
            (r#"{"extraBody":{"chat_template_kwargs":{"Authorization":"PARAMS_SECRET"}}}"#, "chat_template_kwargs.Authorization"),
            (r#"{"extraBody":{"a":[{"accessToken":"PARAMS_SECRET"}]}}"#, "a[0].accessToken"),
            (oversized.as_str(), "16 KB"),
            (r#"{"maxConcurrent":0}"#, "concurrent requests"),
            (r#"{"maxConcurrent":65}"#, "concurrent requests"),
            (r#"{"reasoningBudget":2147483648}"#, "reasoning budget"),
            (r#"{"temperature":3}"#, "temperature"),
        ];
        for (raw, reason) in cases {
            writer.execute("UPDATE models SET params_json = ?1 WHERE id = ?2", rusqlite::params![raw, &original.id]).unwrap();
            let catalog = db.list_models().unwrap();
            assert_eq!(catalog.len(), 1, "an invalid model must remain visible");
            let listed = &catalog[0];
            let error = listed.params_error.as_ref().expect("invalid params must be visibly diagnosed");
            assert!(error.contains("Synced model") && error.contains(reason), "{error}");
            assert!(!error.contains("PARAMS_SECRET"));
            assert_eq!(serde_json::to_value(listed).unwrap()["paramsError"], error.as_str());
            let refusal = host.model_client(&model_key(&original.id)).await.err().expect("native turn must refuse invalid params");
            assert_eq!(&refusal, error, "catalog and turn must report the same diagnostic");
        }
        let valid = ModelParams {
            temperature: Some(0.4), max_concurrent: Some(2), reasoning_budget: Some(123),
            extra_body: Some(serde_json::from_value(serde_json::json!({"top_k": 20})).unwrap()),
            ..Default::default()
        };
        writer.execute("UPDATE models SET params_json = ?1 WHERE id = ?2", rusqlite::params![serde_json::to_string(&valid).unwrap(), &original.id]).unwrap();
        let listed = db.get_model(&original.id).unwrap().unwrap();
        assert_eq!(listed.params, valid);
        assert!(listed.params_error.is_none());
        let client = host.model_client(&model_key(&original.id)).await.unwrap();
        assert_eq!(client.client.config.temperature, valid.temperature);
        assert_eq!(client.client.config.max_concurrent, valid.max_concurrent);
        assert_eq!(client.client.config.extra_body, valid.extra_body);
        // NULL is the legacy representation of genuinely absent optional parameters.
        writer.execute("UPDATE models SET params_json = NULL WHERE id = ?1", [&original.id]).unwrap();
        let legacy = db.get_model(&original.id).unwrap().unwrap();
        assert_eq!(legacy.params, ModelParams::default());
        assert!(legacy.params_error.is_none());
        drop(client);
        drop(writer);
        drop(host);
        drop(db);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn model(id: &str, provider_id: &str, display_name: &str) -> crate::db::Model {
        crate::db::Model {
            params_error: None,
            id: id.into(),
            provider_id: provider_id.into(),
            model_id: id.into(),
            display_name: display_name.into(),
            vision: false,
            context_window: None,
            params: Default::default(),
        }
    }

    #[test]
    fn picker_names_tag_only_shared_names() {
        let models = [model("a", "p1", "Claude Opus 5.5"), model("b", "p2", "Claude Opus 5.5"), model("c", "p1", "Claude Mythos 5.1")];
        let provider = |id: &str| match id {
            "p1" => Some("Claude Plan"),
            "p2" => Some("Anthropic CVP"),
            _ => None,
        };
        assert_eq!(
            picker_names(&models, provider),
            ["Claude Opus 5.5 (Claude Plan)", "Claude Opus 5.5 (Anthropic CVP)", "Claude Mythos 5.1"]
        );
    }

    #[test]
    fn team_worker_claude_switches_are_forced_off_per_host_only() {
        let prefs = crate::prefs::ClaudeConfig::default();
        let regular = agent_claude_config(prefs.clone(), false);
        assert!(regular.skills && regular.agents && regular.mcp_servers && regular.hooks && regular.plugins);
        let worker = agent_claude_config(prefs, true);
        assert!(!worker.skills && !worker.agents && !worker.mcp_servers && !worker.hooks && !worker.plugins);
        assert!(worker.instructions, "project instructions are text and remain enabled");
    }
}
