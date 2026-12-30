//! Patchbay's providers for agents that bring their own sign-in (Claude Code, OpenCode, Kilo),
//! when Settings → Coding agents turns it on for one. Off by default: the agent keeps its setup.
//!
//! Keys never reach a config file or the command line. OpenCode and Kilo read them from env
//! vars their inline config names (`{env:PATCHBAY_KEY_<n>}`); Claude Code reads its env.

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::agents::AgentKind;
use crate::db::{Db, ProviderKind};
use crate::providers;

/// What an agent's launch gains from a Patchbay provider.
#[derive(Debug, Default)]
pub struct Setup {
    /// Inline config to merge into OpenCode's or Kilo's (`*_CONFIG_CONTENT`).
    pub config: Map<String, Value>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// Agents that can run on a Patchbay provider instead of their own sign-in.
pub fn supported(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::ClaudeCode | AgentKind::Opencode | AgentKind::Kilo)
}

/// Provider kinds an agent can use: Claude Code speaks only the Anthropic Messages API.
pub fn takes_kind(agent: AgentKind, kind: &ProviderKind) -> bool {
    agent != AgentKind::ClaudeCode || *kind == ProviderKind::Anthropic
}

/// OpenCode's id for a Patchbay provider. Kept stable, so a session's picked model survives
/// providers being added or removed.
pub fn opencode_provider_id(provider_id: &str) -> String {
    let slug: String = provider_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    format!("patchbay-{slug}")
}

/// Whether an ACP agent may be handed `model`: one that native would run (stored parameters readable and valid for the
/// provider's wire format). ACP agents call the provider themselves, so a listed model is a runnable one: an invalid one
/// is left out of the export, and refused outright when it is the session's own.
pub(crate) fn exportable(model: &crate::db::Model, provider: &ProviderKind) -> bool {
    model.validate_params(providers::wire_format(provider)).is_ok()
}

/// The setup for `kind` running on Patchbay model `model_ref`.
pub fn setup(db: &Db, kind: AgentKind, model_ref: &str) -> Result<Setup> {
    match kind {
        AgentKind::ClaudeCode => claude_code(db, model_ref),
        AgentKind::Opencode | AgentKind::Kilo => opencode(db, model_ref),
        _ => bail!("{} can't use Patchbay's providers", kind.label()),
    }
}

/// Claude Code against an Anthropic-compatible endpoint. Every model it would pick (its default,
/// the opus/sonnet/haiku aliases, background tasks, subagents) is the chosen one.
fn claude_code(db: &Db, model_ref: &str) -> Result<Setup> {
    let r = providers::resolve(db, model_ref)?;
    if !takes_kind(AgentKind::ClaudeCode, &r.provider.kind) {
        bail!(
            "Claude Code needs an Anthropic-compatible provider, and {} isn't one. Pick another model in Settings → Coding agents → Claude Code.",
            r.provider.name
        );
    }
    // Not yet confirmed: that Claude Code takes a Console `user_oauth` profile. Without it, it would silently
    // run on its own claude.ai login, in the wrong workspace.
    if r.auth == providers::Auth::AnthropicProfile {
        bail!(
            "Claude Code can't use an Anthropic profile sign-in provider yet. Pick another model in Settings → Coding agents → Claude Code."
        );
    }
    // Without a key, Claude Code uses its own sign-in, whatever the base URL.
    providers::check_sign_in_host(r.auth, &r.provider.base_url)?;
    let own_sign_in_ok = providers::check_sign_in_host(providers::Auth::ClaudeLogin, &r.provider.base_url).is_ok();
    // Claude Code adds `/v1/messages` itself.
    let base = providers::normalize_base_url(&r.provider.base_url);
    let base = base.strip_suffix("/v1").unwrap_or(&base).to_owned();
    let model = r.model.model_id;
    let mut env = vec![("ANTHROPIC_BASE_URL".to_owned(), base)];
    let env_remove = vec!["ANTHROPIC_AUTH_TOKEN".to_owned()];
    // A server that needs no key gets a placeholder, so the user's own sign-in is never used for it.
    if let Some(key) = r.key.or_else(|| (!own_sign_in_ok).then(|| "none".to_owned())) {
        env.push(("ANTHROPIC_API_KEY".to_owned(), key));
    }
    for var in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ] {
        env.push((var.to_owned(), model.clone()));
    }
    // A bearer token from the user's environment would win over the key.
    Ok(Setup { config: Map::new(), env, env_remove })
}

/// Every Patchbay provider and model as OpenCode providers, with `model_ref` the default.
/// Written in the original config schema, which OpenCode 2 still reads and Kilo uses.
fn opencode(db: &Db, model_ref: &str) -> Result<Setup> {
    let default = db.get_model(model_ref)?.ok_or_else(|| anyhow!("model {model_ref} not found; pick one in Settings → Coding agents"))?;
    let (default_provider, _) = db.get_provider(&default.provider_id)?
        .ok_or_else(|| anyhow!("provider for selected model missing"))?;
    default.validate_params(providers::wire_format(&default_provider.kind))?;
    if default_provider.auth_mode == crate::db::AuthMode::ChatgptLogin {
        return Err(anyhow!(crate::chatgpt_fence::BACKGROUND));
    }
    if default_provider.auth_mode == crate::db::AuthMode::AnthropicProfile {
        bail!(
            "{} signs in with an Anthropic profile, whose short-lived token OpenCode and Kilo cannot renew. Pick another model in Settings → Coding agents.",
            default_provider.name
        );
    }
    let models = db.list_models()?;
    let mut provider = Map::new();
    let mut env = Vec::new();
    for (i, (p, inline)) in db.list_providers()?.into_iter().enumerate() {
        // Never exported: a ChatGPT plan sign-in serves only Patchbay's own agent (pb-20261121-04).
        // Nor an Anthropic profile: its token is short-lived, and these agents could not renew it.
        if matches!(p.auth_mode, crate::db::AuthMode::ChatgptLogin | crate::db::AuthMode::AnthropicProfile) {
            continue;
        }
        let mut entries = Map::new();
        for m in models.iter().filter(|m| m.provider_id == p.id && exportable(m, &p.kind)) {
            let mut e = json!({ "name": m.display_name });
            if let (Some(context), Some(output)) = (m.context_window, m.params.max_output_tokens) {
                e["limit"] = json!({ "context": context, "output": output });
            }
            entries.insert(m.model_id.clone(), e);
        }
        if entries.is_empty() {
            continue;
        }
        let npm = match p.kind {
            ProviderKind::OpenaiChat => "@ai-sdk/openai-compatible",
            ProviderKind::OpenaiResponses => "@ai-sdk/openai",
            ProviderKind::Anthropic => "@ai-sdk/anthropic",
            ProviderKind::Gemini => "@ai-sdk/google",
        };
        let mut options = json!({ "baseURL": providers::normalize_base_url(&p.base_url) });
        if let Some(key) = providers::load_key(&p.id, inline.as_deref()) {
            let var = format!("PATCHBAY_KEY_{i}");
            options["apiKey"] = json!(format!("{{env:{var}}}"));
            env.push((var, key));
        }
        provider.insert(
            opencode_provider_id(&p.id),
            json!({ "npm": npm, "name": format!("{} (Patchbay)", p.name), "options": options, "models": entries }),
        );
    }
    let mut config = Map::new();
    config.insert("provider".into(), Value::Object(provider));
    config.insert(
        "model".into(),
        json!(format!("{}/{}", opencode_provider_id(&default.provider_id), default.model_id)),
    );
    Ok(Setup { config, env, env_remove: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Model, ModelParams, Provider};

    fn db() -> (Db, crate::test_support::TestDir) {
        let dir = crate::test_support::TestDir::new("pb", "ap");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        for (id, kind, url) in [
            ("fw", ProviderKind::OpenaiChat, "https://api.fireworks.ai/inference/v1/"),
            ("ant", ProviderKind::Anthropic, "https://api.anthropic.com/v1"),
        ] {
            let p = Provider { id: id.into(), name: id.to_uppercase(), kind, base_url: url.into(), has_key: true, auth_mode: Default::default(), claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None, };
            db.upsert_provider(&p, Some(&format!("key-{id}"))).unwrap();
        }
        for (id, provider, model, cw, out) in [
            ("glm", "fw", "accounts/fireworks/models/glm-5", Some(200_000), Some(16_384)),
            ("son", "ant", "claude-sonnet-5-5", None, None),
        ] {
            db.upsert_model(&Model {
                params_error: None,
                id: id.into(),
                provider_id: provider.into(),
                model_id: model.into(),
                display_name: model.into(),
                vision: false,
                context_window: cw,
                params: ModelParams { max_output_tokens: out, ..Default::default() },
            })
            .unwrap();
        }
        (db, dir)
    }

    #[test]
    fn opencode_gets_every_provider_with_keys_by_env() {
        let (db, dir) = db();
        let s = setup(&db, AgentKind::Opencode, "glm").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let fw = &s.config["provider"]["patchbay-fw"];
        assert_eq!(fw["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(fw["options"]["baseURL"], "https://api.fireworks.ai/inference/v1");
        let var = fw["options"]["apiKey"].as_str().unwrap().trim_start_matches("{env:").trim_end_matches('}');
        assert!(s.env.iter().any(|(k, v)| k == var && v == "key-fw"));
        assert_eq!(fw["models"]["accounts/fireworks/models/glm-5"]["limit"], json!({ "context": 200000, "output": 16384 }));
        assert_eq!(s.config["provider"]["patchbay-ant"]["npm"], "@ai-sdk/anthropic");
        assert!(s.config["provider"]["patchbay-ant"]["models"]["claude-sonnet-5-5"].get("limit").is_none());
        assert_eq!(s.config["model"], "patchbay-fw/accounts/fireworks/models/glm-5");
        assert!(!serde_json::to_string(&s.config).unwrap().contains("key-"), "no key in the config");
    }

    /// A model is handed to an ACP agent only if native would run it: `params_error` set on read, or parameters the
    /// provider's wire format refuses, both leave it out (and refuse it as the session's own).
    #[test]
    fn only_a_model_native_would_run_is_exportable() {
        let mut m = Model { params_error: None, id: "m".into(), provider_id: "p".into(), model_id: "x".into(), display_name: "x".into(), vision: false, context_window: None, params: ModelParams::default() };
        assert!(exportable(&m, &ProviderKind::OpenaiChat));
        m.params.temperature = Some(5.0);
        assert!(!exportable(&m, &ProviderKind::OpenaiChat), "parameters the format refuses");
        m.params.temperature = None;
        m.params_error = Some("model x has unreadable parameters".into());
        assert!(!exportable(&m, &ProviderKind::Anthropic), "refused on read");
    }

    #[test]
    fn invalid_stored_params_refuse_acp_session_and_are_omitted() {
        let (db, dir) = db();
        let baseline = setup(&db, AgentKind::Opencode, "glm").unwrap();
        for kind in [AgentKind::Opencode, AgentKind::Kilo] {
            let valid = setup(&db, kind, "glm").unwrap();
            assert_eq!(valid.config["provider"]["patchbay-fw"]["models"]["accounts/fireworks/models/glm-5"]["limit"],
                json!({"context": 200000, "output": 16384}), "valid limits must export for {kind:?}");
        }
        let mut raw = serde_json::to_value(&db.get_model("glm").unwrap().unwrap().params).unwrap();
        raw["temperature"] = json!(0.5);
        raw["topP"] = json!(0.9);
        raw["autoCompactPercent"] = json!(70);
        raw["extraBody"] = json!({"messages": []});
        let writer = rusqlite::Connection::open(dir.join("db.sqlite")).unwrap();
        writer.execute("UPDATE models SET params_json = ?1 WHERE id = 'glm'", [raw.to_string()]).unwrap();
        let invalid = db.get_model("glm").unwrap().unwrap();
        let diagnostic = invalid.params_error.as_ref().expect("fixture must be refused on read");
        for kind in [AgentKind::Opencode, AgentKind::Kilo] {
            let refusal = setup(&db, kind, "glm").unwrap_err();
            assert_eq!(refusal.to_string(), *diagnostic, "invalid ACP session must return native diagnostic for {kind:?}");
            let exported = setup(&db, kind, "son").unwrap();
            assert!(exported.config["provider"].get("patchbay-fw").is_none(), "provider with only invalid models must be omitted for {kind:?}");
            assert_eq!(exported.config["provider"]["patchbay-ant"], baseline.config["provider"]["patchbay-ant"], "valid provider must be unchanged");
            // A provider with both kinds must keep its valid model and omit only the invalid one.
            let mut valid_peer = db.get_model("son").unwrap().unwrap();
            valid_peer.id = "peer".into(); valid_peer.provider_id = "fw".into();
            db.upsert_model(&valid_peer).unwrap();
            let mixed = setup(&db, kind, "son").unwrap();
            let models = mixed.config["provider"]["patchbay-fw"]["models"].as_object().unwrap();
            assert!(models.get("accounts/fireworks/models/glm-5").is_none(), "invalid non-session ACP model must be omitted");
            assert!(models.contains_key("claude-sonnet-5-5"));
            db.delete_model("peer").unwrap();
        }
        drop(writer); drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn claude_code_needs_an_anthropic_provider() {
        let (db, dir) = db();
        let err = setup(&db, AgentKind::ClaudeCode, "glm").unwrap_err();
        let s = setup(&db, AgentKind::ClaudeCode, "son").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(format!("{err:#}").contains("Anthropic-compatible"), "{err:#}");
        let env: std::collections::HashMap<_, _> = s.env.into_iter().collect();
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://api.anthropic.com");
        assert_eq!(env["ANTHROPIC_API_KEY"], "key-ant");
        assert_eq!(env["ANTHROPIC_MODEL"], "claude-sonnet-5-5");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "claude-sonnet-5-5");
        assert_eq!(s.env_remove, vec!["ANTHROPIC_AUTH_TOKEN".to_owned()]);
    }

    /// Claude Code uses its own sign-in when it gets no key, so only Anthropic's own host may go without one.
    #[test]
    fn claude_code_uses_its_own_sign_in_only_with_anthropic() {
        let (db, dir) = db();
        let put = |auth_mode: crate::db::AuthMode, base_url: &str, key: Option<&str>| {
            let p = Provider {
                id: "cl".into(), name: "CL".into(), kind: ProviderKind::Anthropic, base_url: base_url.into(),
                has_key: key.is_some(), auth_mode, claude_config_dir: None, grok_home: None, gemini_home: None,
                anthropic_config_dir: None, anthropic_profile: None,
            };
            db.upsert_provider(&p, key).unwrap();
        };
        put(crate::db::AuthMode::ClaudeLogin, "https://api.anthropic.com/v1", None);
        db.upsert_model(&Model {
            params_error: None, id: "cm".into(), provider_id: "cl".into(), model_id: "claude-opus-5-5".into(),
            display_name: "Opus".into(), vision: false, context_window: None, params: ModelParams::default(),
        })
        .unwrap();
        let env = || {
            setup(&db, AgentKind::ClaudeCode, "cm").map(|s| s.env.into_iter().collect::<std::collections::HashMap<_, _>>())
        };
        let own = env().unwrap();
        assert_eq!(own["ANTHROPIC_BASE_URL"], "https://api.anthropic.com");
        assert!(!own.contains_key("ANTHROPIC_API_KEY"), "the sign-in is used");

        put(crate::db::AuthMode::ClaudeLogin, "https://proxy.example/v1", None);
        let e = env().unwrap_err().to_string();
        assert!(e.contains("https://api.anthropic.com") && !e.contains("proxy.example"), "{e}");

        put(crate::db::AuthMode::default(), "http://127.0.0.1:9/v1", None);
        let keyless = env().unwrap();
        assert_eq!(keyless["ANTHROPIC_BASE_URL"], "http://127.0.0.1:9");
        assert_eq!(keyless["ANTHROPIC_API_KEY"], "none", "never without a key on another server");

        put(crate::db::AuthMode::default(), "https://proxy.example/v1", Some("key-cl"));
        assert_eq!(env().unwrap()["ANTHROPIC_API_KEY"], "key-cl");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_anthropic_profile_provider_is_refused_for_claude_code_and_not_exported() {
        let (db, dir) = db();
        let p = Provider {
            id: "prof".into(), name: "DEFENSE".into(), kind: ProviderKind::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(), has_key: false,
            auth_mode: crate::db::AuthMode::AnthropicProfile, claude_config_dir: None, grok_home: None, gemini_home: None,
            anthropic_config_dir: None, anthropic_profile: Some("defense".into()),
        };
        db.upsert_provider(&p, None).unwrap();
        db.upsert_model(&Model {
            params_error: None, id: "pm".into(), provider_id: "prof".into(), model_id: "claude-opus-5-5".into(),
            display_name: "Opus".into(), vision: false, context_window: None, params: ModelParams::default(),
        })
        .unwrap();
        let cc = setup(&db, AgentKind::ClaudeCode, "pm").unwrap_err();
        let oc_default = setup(&db, AgentKind::Opencode, "pm").unwrap_err();
        let exported = setup(&db, AgentKind::Opencode, "glm").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(format!("{cc:#}").contains("can't use an Anthropic profile"), "{cc:#}");
        assert!(format!("{oc_default:#}").contains("Anthropic profile"), "{oc_default:#}");
        assert!(!serde_json::Value::Object(exported.config.clone()).to_string().contains("claude-opus-5-5"), "profile models are not exported");
    }

    #[test]
    fn provider_ids_stay_valid_for_opencode() {
        assert_eq!(opencode_provider_id("a/b#c d"), "patchbay-a-b-c-d");
    }
}
