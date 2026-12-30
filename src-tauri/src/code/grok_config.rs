//! Render a private `$GROK_HOME/config.toml` for an external Grok Build from Patchbay's providers.
//!
//! API keys never touch this file: each provider key is passed to the child as an env var
//! (`PATCHBAY_KEY_<hash>`, see `key_var`) referenced by `env_key` (Bearer) or `env_http_headers` (x-api-key).

use std::path::Path;

use anyhow::Result;
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::db::{AuthMode, Db, ProviderKind};
use crate::providers::{self, ANTHROPIC_VERSION, Auth};

pub struct Rendered {
    pub toml: String,
    /// (env var name, secret) pairs to set on the child process.
    pub env: Vec<(String, String)>,
}

pub fn model_key(model_ref: &str) -> String {
    format!("pb-{model_ref}")
}

pub fn model_ref_from_key(key: &str) -> Option<&str> {
    key.strip_prefix("pb-")
}

fn table(pairs: &[(&str, Value)]) -> Value {
    Value::Table(pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect())
}

fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}

/// The env var that carries a provider's key. Every Grok session reads the same config.toml, and a later launch can
/// rewrite it, so the name follows what the key is for, not the row's position: a session started before the change
/// has no variable under the new name.
fn key_var(provider_id: &str, auth: &AuthMode, base_url: &str) -> String {
    let hash = Sha256::digest(format!("{provider_id}\n{}\n{base_url}", auth.as_str()).as_bytes());
    format!("PATCHBAY_KEY_{}", &hex::encode(hash)[..32])
}

pub fn render(db: &Db, default_model_ref: Option<&str>) -> Result<Rendered> {
    let models = db.list_models()?;
    // A ChatGPT plan sign-in serves only Patchbay's own agent (pb-20261121-04): never exported, so no stale key of
    // its row can stand in for it. An Anthropic profile's token is short-lived and needs headers Grok cannot send.
    let mut catalog: Vec<_> = db
        .list_providers()?
        .into_iter()
        .filter(|(p, _)| !matches!(p.auth_mode, crate::db::AuthMode::ChatgptLogin | crate::db::AuthMode::AnthropicProfile))
        .collect();
    if let Some(selected) = default_model_ref.and_then(|id| models.iter().find(|m| m.id == id)) {
        if let Some((provider, _)) = catalog.iter().find(|(p, _)| p.id == selected.provider_id) {
            selected.validate_params(providers::wire_format(&provider.kind))?;
            providers::check_sign_in_host(Auth::of(&provider.auth_mode), &provider.base_url)?;
        }
    }
    // Left out, models and all, so no token below is written beside a base URL that may not receive it.
    catalog.retain(|(p, _)| providers::check_sign_in_host(Auth::of(&p.auth_mode), &p.base_url).is_ok());
    // ACP agents send requests themselves: listing an invalid model would allow a silent fallback.
    let models: Vec<_> = models
        .into_iter()
        .filter(|m| catalog.iter().any(|(p, _)| p.id == m.provider_id && super::agent_providers::exportable(m, &p.kind)))
        .collect();
    let providers_by_id: Vec<_> = catalog.iter().map(|(p, _)| p.id.clone()).collect();
    let mut root = Table::new();
    let mut env = Vec::new();
    let prefs = crate::prefs::load(db);

    // No product telemetry, no remote catalog/asset fetches, no auto-update, no leader daemon.
    root.insert(
        "features".into(),
        table(&[
            ("telemetry", Value::Boolean(false)),
            ("remote_fetch", Value::Boolean(false)),
            ("non_git_warning", Value::Boolean(false)),
            ("web_fetch", Value::Boolean(prefs.web_fetch)),
            ("session_recap", Value::Boolean(prefs.background_summaries)),
            ("title_refresh", Value::Boolean(prefs.background_summaries)),
        ]),
    );
    // Grok always asks, and Patchbay answers from each session's approval mode
    // (code/permissions.rs). This file is shared by every session, so it can't hold theirs.
    root.insert("ui".into(), table(&[("permission_mode", s("default"))]));
    if let Some(p) = prefs.auto_compact_percent {
        root.insert(
            "session".into(),
            table(&[("auto_compact_threshold_percent", Value::Integer(p.into()))]),
        );
    }
    root.insert(
        "cli".into(),
        table(&[
            ("auto_update", Value::Boolean(false)),
            ("use_leader", Value::Boolean(false)),
        ]),
    );
    // Grok's vendor-compat cells: what it loads from Claude Code's config.
    let cc = &prefs.claude_config;
    root.insert(
        "compat".into(),
        Value::Table(Table::from_iter([(
            "claude".to_owned(),
            table(&[
                ("skills", Value::Boolean(cc.skills)),
                ("rules", Value::Boolean(cc.instructions)),
                ("agents", Value::Boolean(cc.agents)),
                ("mcps", Value::Boolean(cc.mcp_servers)),
                ("hooks", Value::Boolean(cc.hooks)),
            ]),
        )])),
    );
    if !cc.plugins {
        // No config cell for this; only builds of Grok Build that read the env var honour it.
        env.push(("GROK_CLAUDE_PLUGINS_ENABLED".to_owned(), "false".to_owned()));
    }
    root.insert(
        "telemetry".into(),
        table(&[
            ("trace_upload", Value::Boolean(false)),
            ("otel_enabled", Value::Boolean(false)),
        ]),
    );

    let mut provider_tables = Table::new();
    for (i, (p, inline)) in catalog.into_iter().enumerate() {
        if !models.iter().any(|m| m.provider_id == p.id) { continue; }
        let mut t = Table::new();
        let mut base_url = providers::normalize_base_url(&p.base_url);
        if p.kind == ProviderKind::Gemini {
            // Grok Build has no Gemini backend; Google serves the OpenAI dialect under /openai.
            base_url.push_str("/openai");
        }
        t.insert("base_url".into(), s(&base_url));
        let backend = match p.kind {
            ProviderKind::OpenaiChat | ProviderKind::Gemini => "chat_completions",
            ProviderKind::OpenaiResponses => "responses",
            ProviderKind::Anthropic => "messages",
        };
        t.insert("api_backend".into(), s(backend));
        // A Grok login has no stored key: Grok Build gets the login's token, which the caller
        // refreshed just before launch (`grok_auth::credentials`). Grok attaches no session
        // credential to a custom model's provider, so without this its requests go unsigned.
        let key = match p.auth_mode {
            crate::db::AuthMode::GrokLogin => crate::grok_auth::cached_token(p.grok_home.as_deref()),
            _ => providers::load_key(&p.id, inline.as_deref()),
        };
        if let Some(key) = key {
            let var = key_var(&p.id, &p.auth_mode, &base_url);
            if p.kind == ProviderKind::Anthropic {
                t.insert("env_http_headers".into(), table(&[("x-api-key", s(&var))]));
            } else {
                t.insert("env_key".into(), s(&var));
            }
            env.push((var, key));
        }
        if p.kind == ProviderKind::Anthropic {
            t.insert(
                "extra_headers".into(),
                table(&[("anthropic-version", s(ANTHROPIC_VERSION))]),
            );
        }
        provider_tables.insert(format!("p{i}"), Value::Table(t));
    }

    let mut model_tables = Table::new();
    for m in &models {
        let Some(idx) = providers_by_id.iter().position(|id| *id == m.provider_id) else {
            continue;
        };
        let mut t = Table::new();
        t.insert("model".into(), s(&m.model_id));
        t.insert("name".into(), s(&m.display_name));
        t.insert("model_provider".into(), s(&format!("p{idx}")));
        if let Some(cw) = m.context_window {
            t.insert("context_window".into(), Value::Integer(cw));
        }
        let p = &m.params;
        if let Some(v) = p.max_output_tokens {
            t.insert("max_completion_tokens".into(), Value::Integer(v.into()));
        }
        if let Some(v) = p.temperature {
            t.insert("temperature".into(), Value::Float(f32_to_f64(v)));
        }
        if let Some(v) = p.top_p {
            t.insert("top_p".into(), Value::Float(f32_to_f64(v)));
        }
        if let Some(v) = p.reasoning_effort.as_deref().filter(|_| p.reasoning_effort().is_some()) {
            t.insert("reasoning_effort".into(), s(v));
        }
        if let Some(v) = p.reasoning_summary.as_deref().filter(|_| p.reasoning_summary().is_some()) {
            t.insert("reasoning_summary".into(), s(v));
        }
        if let Some(v) = p.auto_compact_percent {
            t.insert("auto_compact_threshold_percent".into(), Value::Integer(v.into()));
        }
        model_tables.insert(model_key(&m.id), Value::Table(t));
    }
    root.insert("model_providers".into(), Value::Table(provider_tables));
    root.insert("model".into(), Value::Table(model_tables));

    let default = default_model_ref
        .filter(|r| models.iter().any(|m| m.id == *r))
        .or_else(|| models.first().map(|m| m.id.as_str()));
    let mut models_section = Table::new();
    // Only Patchbay-defined models are pickable; built-in xAI catalog entries are filtered out.
    models_section.insert("allowed_models".into(), Value::Array(vec![s("pb-*")]));
    if let Some(d) = default {
        let key = model_key(d);
        // Auxiliary roles default to xAI models; point them at the session model instead.
        for k in ["default", "image_description", "session_summary", "web_search"] {
            models_section.insert(k.into(), s(&key));
        }
    }
    root.insert("models".into(), Value::Table(models_section));

    Ok(Rendered {
        toml: toml::to_string_pretty(&root)?,
        env,
    })
}

/// Widen via the shortest decimal, so 0.9f32 is written as 0.9, not 0.8999999761581421.
fn f32_to_f64(v: f32) -> f64 {
    v.to_string().parse().unwrap_or(v as f64)
}

pub fn write(grok_home: &Path, rendered: &Rendered) -> Result<()> {
    std::fs::create_dir_all(grok_home)?;
    let path = grok_home.join("config.toml");
    std::fs::write(&path, &rendered.toml)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::db::{Db, Model, ModelParams, Pricing, Provider, ProviderKind};

    #[test]
    fn renders_model_params() {
        let dir = crate::test_support::TestDir::new("pb", "gc");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        db.upsert_provider(
            &Provider {
                id: "p".into(),
                name: "p".into(),
                kind: ProviderKind::OpenaiResponses,
                base_url: "http://x/v1".into(),
                has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        },
            None,
        )
        .unwrap();
        db.upsert_model(&Model {
            params_error: None,
            id: "m".into(),
            provider_id: "p".into(),
            model_id: "gpt-x".into(),
            display_name: "X".into(),
            vision: true,
            context_window: Some(64000),
            params: ModelParams {
                max_output_tokens: Some(4096),
                temperature: Some(0.5),
                top_p: Some(0.9),
                reasoning_effort: Some("high".into()),
                reasoning_summary: Some("detailed".into()),
                auto_compact_percent: Some(70),
                send_reasoning: None,
                pricing: Pricing::default(),
                ..Default::default()
            },
        })
        .unwrap();
        crate::prefs::save(
            &db,
            &crate::prefs::Preferences {
                permission_mode: "auto".into(),
                web_fetch: true,
                auto_compact_percent: Some(60),
                background_summaries: false,
                ..Default::default()
            },
        )
        .unwrap();
        let t = super::render(&db, Some("m")).unwrap().toml;
        let _ = std::fs::remove_dir_all(&dir);
        let cfg: toml::Table = toml::from_str(&t).unwrap();
        // The preference is only new sessions' default; Grok itself always asks.
        assert_eq!(cfg["ui"]["permission_mode"].as_str(), Some("default"));
        assert_eq!(cfg["features"]["web_fetch"].as_bool(), Some(true));
        assert_eq!(cfg["features"]["session_recap"].as_bool(), Some(false));
        assert_eq!(cfg["compat"]["claude"]["skills"].as_bool(), Some(true));
        assert_eq!(cfg["compat"]["claude"]["hooks"].as_bool(), Some(true));
        assert_eq!(cfg["session"]["auto_compact_threshold_percent"].as_integer(), Some(60));
        for want in [
            "max_completion_tokens = 4096",
            "temperature = 0.5",
            "top_p = 0.9",
            "reasoning_effort = \"high\"",
            "reasoning_summary = \"detailed\"",
            "auto_compact_threshold_percent = 70",
        ] {
            assert!(t.contains(want), "missing {want} in\n{t}");
        }
    }

    #[test]
    fn invalid_stored_params_refuse_grok_session_and_are_omitted() {
        let dir = crate::test_support::TestDir::new("pb", "gc-invalid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let db = Db::open(&path).unwrap();
        db.upsert_provider(&Provider {
            id: "p".into(), name: "provider".into(), kind: ProviderKind::OpenaiResponses,
            base_url: "http://local/v1".into(), has_key: false, auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        }, None).unwrap();
        let params = ModelParams {
            max_output_tokens: Some(4096), temperature: Some(0.5), top_p: Some(0.9),
            reasoning_effort: Some("high".into()), reasoning_summary: Some("detailed".into()),
            auto_compact_percent: Some(70), ..Default::default()
        };
        for id in ["valid", "invalid"] {
            db.upsert_model(&Model {
                id: id.into(), provider_id: "p".into(), model_id: id.into(), display_name: id.into(),
                vision: false, context_window: Some(64000), params: params.clone(), params_error: None,
            }).unwrap();
        }
        let before: toml::Table = toml::from_str(&super::render(&db, Some("valid")).unwrap().toml).unwrap();
        let mut raw = serde_json::to_value(&params).unwrap();
        raw["extraBody"] = serde_json::json!({"instructions": "reserved"});
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute("UPDATE models SET params_json = ?1 WHERE id = 'invalid'", [raw.to_string()]).unwrap();
        let invalid = db.get_model("invalid").unwrap().unwrap();
        let diagnostic = invalid.params_error.as_ref().expect("fixture must be refused on read");
        let refusal = super::render(&db, Some("invalid")).err().expect("invalid Grok session must refuse");
        assert_eq!(refusal.to_string(), *diagnostic, "selected model must return native diagnostic");
        let after: toml::Table = toml::from_str(&super::render(&db, Some("valid")).unwrap().toml).unwrap();
        assert_eq!(after["model"]["pb-valid"], before["model"]["pb-valid"], "valid overrides must be unchanged");
        assert!(after["model"].get("pb-invalid").is_none(), "invalid non-session Grok model must be omitted");
        for selection in [None, Some("missing")] {
            let fallback: toml::Table = toml::from_str(&super::render(&db, selection).unwrap().toml).unwrap();
            assert_eq!(fallback["models"]["default"].as_str(), Some("pb-valid"), "fallback must skip invalid models");
        }
        db.delete_model("valid").unwrap();
        let empty: toml::Table = toml::from_str(&super::render(&db, None).unwrap().toml).unwrap();
        assert!(empty["model"].as_table().unwrap().is_empty());
        assert!(empty["model_providers"].as_table().unwrap().is_empty(), "provider with only invalid models must be omitted");
        assert!(empty["models"].get("default").is_none());
        drop(writer); drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_grok_login_provider_gets_its_token_in_the_environment() {
        let dir = crate::test_support::TestDir::new("pb", "gc-grok");
        let home = dir.join("grok-home");
        std::fs::create_dir_all(&home).unwrap();
        let login = serde_json::json!({ "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
            "key": "tok-123", "auth_mode": "oidc", "refresh_token": "r", "user_id": "user-1",
            "expires_at": "2099-01-01T00:00:00Z"
        }});
        std::fs::write(home.join("auth.json"), login.to_string()).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        db.upsert_provider(
            &Provider {
                id: "g".into(),
                name: "Grok".into(),
                kind: ProviderKind::OpenaiResponses,
                base_url: "https://cli-chat-proxy.grok.com/v1".into(),
                has_key: false,
                auth_mode: crate::db::AuthMode::GrokLogin,
                claude_config_dir: None,
                grok_home: Some(home.to_string_lossy().into_owned()), gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            None,
        )
        .unwrap();
        db.upsert_model(&Model {
            params_error: None,
            id: "m".into(),
            provider_id: "g".into(),
            model_id: "grok-4.7".into(),
            display_name: "Grok 4.7".into(),
            vision: false,
            context_window: None,
            params: ModelParams::default(),
        })
        .unwrap();
        let keys = |r: &super::Rendered| r.env.iter().filter(|(k, _)| k.starts_with("PATCHBAY_KEY_")).cloned().collect::<Vec<_>>();

        // Before the login was read there is no token to hand over.
        let before = super::render(&db, Some("m")).unwrap();
        assert!(keys(&before).is_empty());
        assert!(!before.toml.contains("env_key"), "{}", before.toml);

        crate::grok_auth::credentials(home.to_str()).await.unwrap();
        let after = super::render(&db, Some("m")).unwrap();
        let var = super::key_var("g", &crate::db::AuthMode::GrokLogin, "https://cli-chat-proxy.grok.com/v1");
        assert_eq!(keys(&after), vec![(var.clone(), "tok-123".to_owned())]);
        let cfg: toml::Table = toml::from_str(&after.toml).unwrap();
        assert_eq!(cfg["model_providers"]["p0"]["env_key"].as_str(), Some(var.as_str()));
        assert_eq!(cfg["model_providers"]["p0"]["api_backend"].as_str(), Some("responses"));
        assert_eq!(cfg["model_providers"]["p0"]["base_url"].as_str(), Some("https://cli-chat-proxy.grok.com/v1"));

        // The row's base URL changes (an edit elsewhere arrives by sync) while the token is still remembered: a
        // session on it is refused, and any other session's config has neither the provider nor the token.
        let (mut p, _) = db.get_provider("g").unwrap().unwrap();
        p.base_url = "https://proxy.example/v1".into();
        db.upsert_provider(&p, None).unwrap();
        let e = super::render(&db, Some("m")).err().expect("a session on it is refused").to_string();
        assert!(e.starts_with("A Grok sign-in may only be used with https://cli-chat-proxy.grok.com;"), "{e}");
        let other = super::render(&db, None).unwrap();
        assert!(keys(&other).is_empty(), "no token is handed over");
        assert!(!other.toml.contains("proxy.example") && !other.toml.contains("pb-m\""), "{}", other.toml);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_variable_name_depends_on_provider_sign_in_type_and_base_url() {
        use crate::db::AuthMode;
        let url = "https://one.example/v1";
        let name = super::key_var("a", &AuthMode::default(), url);
        assert_eq!(name, super::key_var("a", &AuthMode::default(), url));
        assert_ne!(name, super::key_var("b", &AuthMode::default(), url), "provider");
        assert_ne!(name, super::key_var("a", &AuthMode::GrokLogin, url), "sign-in type");
        assert_ne!(name, super::key_var("a", &AuthMode::default(), "https://two.example/v1"), "base URL");
    }

    /// All Grok sessions read one config.toml: a name a running session holds never stands for another base URL.
    #[test]
    fn a_key_variable_name_is_never_reused_for_another_base_url() {
        use std::collections::BTreeMap;
        let dir = crate::test_support::TestDir::new("pb", "gc-key-names");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let db = Db::open(&path).unwrap();
        let put = |id: &str, kind: ProviderKind, base_url: &str| {
            db.upsert_provider(
                &Provider {
                    id: id.into(), name: id.into(), kind, base_url: base_url.into(), has_key: true, auth_mode: Default::default(),
                    claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
                },
                Some(&format!("key-{id}")),
            )
            .unwrap();
            db.upsert_model(&Model {
                params_error: None, id: format!("m-{id}"), provider_id: id.into(), model_id: "x".into(), display_name: "x".into(),
                vision: false, context_window: None, params: ModelParams::default(),
            })
            .unwrap();
        };
        // Variable name -> base URL it is sent to, for every provider in the file; each one is in the environment.
        let render = || {
            let r = super::render(&db, None).unwrap();
            let cfg: toml::Table = toml::from_str(&r.toml).unwrap();
            let vars: BTreeMap<String, String> = cfg["model_providers"]
                .as_table()
                .unwrap()
                .values()
                .map(|t| {
                    let var = t.get("env_key").or_else(|| t.get("env_http_headers").map(|h| &h["x-api-key"])).unwrap();
                    (var.as_str().unwrap().to_owned(), t["base_url"].as_str().unwrap().to_owned())
                })
                .collect();
            for v in vars.keys() {
                assert!(r.env.iter().any(|(k, _)| k == v), "{v} is set for the session");
                assert!(v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'), "{v}");
            }
            vars
        };
        let same_use = |old: &BTreeMap<String, String>, new: &BTreeMap<String, String>| {
            for (var, url) in old {
                assert!(new.get(var).is_none_or(|u| u == url), "{var} was for {url}, now for {:?}", new.get(var));
            }
        };
        put("m1", ProviderKind::OpenaiChat, "https://one.example/v1");
        put("m2", ProviderKind::Anthropic, "https://two.example/v1");
        let first = render();
        assert_eq!(first.len(), 2);
        assert_eq!(render(), first, "unchanged rows keep their names");

        // A row before the others (the list is in order of creation).
        put("m0", ProviderKind::OpenaiChat, "https://zero.example/v1");
        rusqlite::Connection::open(&path).unwrap().execute("UPDATE providers SET created_at = 0 WHERE id = 'm0'", []).unwrap();
        assert_eq!(db.list_providers().unwrap()[0].0.id, "m0");
        let added = render();
        assert_eq!(added.len(), 3);
        same_use(&first, &added);
        assert!(first.keys().all(|v| added.contains_key(v)), "the older rows keep their names");

        // One row's base URL changes: its old name is gone.
        put("m1", ProviderKind::OpenaiChat, "https://moved.example/v1");
        let moved = render();
        assert_eq!(moved.len(), 3);
        same_use(&added, &moved);
        assert!(!moved.values().any(|u| u == "https://one.example/v1"));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_params() {
        let bad = |f: fn(&mut ModelParams)| {
            let mut p = ModelParams::default();
            f(&mut p);
            p.validate(patchbay_llm::WireFormat::ChatCompletions).is_err()
        };
        assert!(bad(|p| p.temperature = Some(3.0)));
        assert!(bad(|p| p.top_p = Some(1.5)));
        assert!(bad(|p| p.reasoning_effort = Some("extreme".into())));
        assert!(bad(|p| p.pricing.input = Some(-1.0)));
        assert!(ModelParams::default().validate(patchbay_llm::WireFormat::ChatCompletions).is_ok());
    }
}
