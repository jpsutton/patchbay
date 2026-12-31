//! The command dispatcher. The desktop window (through Tauri's IPC) and the daemon's web clients
//! (through a WebSocket) both call commands by name with a JSON object of camelCase arguments, as
//! `invoke(name, args)` sends them, and get JSON back.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::*;

/// Who is calling a command. Every caller names itself; there is no default, so a new transport
/// cannot inherit the desktop window's rights by leaving it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The desktop app's own window, through Tauri's IPC.
    Desktop,
    /// A local command-line tool on the IPC socket (ipc.rs).
    Socket,
    /// A browser on a web socket: patchbayd's web UI or a device paired under Browser access.
    Web,
}

tokio::task_local! {
    static CALLER: Caller;
}

/// Who called the command this task is running, or `None` off a command (mesh RPC, scheduler, teams, any
/// spawned task). Read by the ChatGPT fence: only `Desktop` is this computer's user at the Patchbay window.
pub fn caller() -> Option<Caller> {
    CALLER.try_with(|c| *c).ok()
}

/// Run `f` as if `caller` had sent the command (tests only).
#[cfg(test)]
pub async fn as_caller<T>(caller: Caller, f: impl std::future::Future<Output = T>) -> T {
    CALLER.scope(caller, f).await
}

/// Why `caller` may not run `cmd`, or `None`. Browser access (pairing, devices, listener) is the
/// desktop window's alone: a paired browser must not mint devices, read the pairing secret or
/// rebind the listener.
/// The gbot commands a non-Desktop caller may run: read-only status and roster, both flags only.
const GBOT_READS: &[&str] = &["gbot_status", "gbot_roster"];

/// Every command in the Grok Bot family. A substring, not a prefix plus known names, so a future
/// `rename_gbot_conversation` or `delete_gbot_conversation` is gated without being listed here.
fn is_gbot_command(cmd: &str) -> bool {
    cmd.contains("gbot")
}

pub fn refusal(caller: Caller, cmd: &str) -> Option<String> {
    if cmd.starts_with("browser_") && caller != Caller::Desktop {
        return Some("Browser access is managed only in the Patchbay app".to_owned());
    }
    // Grok Bot drives a desktop CLI and its MCP preset writes local files. Only the two read-only
    // status commands are open to a browser or the IPC socket; a new gbot command is Desktop-only
    // until it is added to GBOT_READS. Agents reach `gbot_send` through the injected MCP server,
    // not through these commands.
    if is_gbot_command(cmd) && caller != Caller::Desktop && !GBOT_READS.contains(&cmd) {
        return Some("Grok Bot is managed only in the Patchbay app".to_owned());
    }
    // Acceptance, allowed paths and dependencies are authority an approval freezes: an agent must not
    // be able to write its own, so only the app window sets them.
    if cmd.starts_with("team_item_brief_") && caller != Caller::Desktop {
        return Some("Item briefs are set only in the Patchbay app".to_owned());
    }
    // Trusting a folder is a person's answer: an agent with a shell reaches the socket.
    if cmd == "code_trust_folder" && caller == Caller::Socket {
        return Some(
            "Patchbay can't trust a folder from here. Run `cursor-agent` in that folder in a terminal, answer its trust \
             question, then press Restart."
                .to_owned(),
        );
    }
    // A scheduled task is a standing unattended grant: only a person at this computer's window may
    // make, change, run or even read one. No agent, mesh peer, phone, browser or CLI path exists.
    (cmd.starts_with("scheduled_") && caller != Caller::Desktop)
        .then(|| "Scheduled tasks are managed only in the Patchbay app".to_owned())
}

/// Delivers one message to a frontend channel; false once the other end is gone.
pub type ChanSend = Arc<dyn Fn(Value) -> bool + Send + Sync>;
/// Opens the frontend channel named by an id (`__CHANNEL__:<n>`, a serialized JS `Channel`).
pub type ChanFactory = Arc<dyn Fn(&str) -> Option<ChanSend> + Send + Sync>;

/// A frontend `Channel` passed as a command argument: a stream of events back to the caller.
pub struct Chan<T> {
    send: ChanSend,
    _t: PhantomData<fn(T)>,
}

impl<T> Clone for Chan<T> {
    fn clone(&self) -> Self {
        Chan { send: self.send.clone(), _t: PhantomData }
    }
}

impl<T: Serialize> Chan<T> {
    /// False once the frontend has gone away.
    pub fn send(&self, ev: T) -> bool {
        match serde_json::to_value(ev) {
            Ok(v) => (self.send)(v),
            Err(_) => false,
        }
    }
}

thread_local! {
    /// The caller's channel factory while its arguments deserialize (see `arg`).
    static CHANS: RefCell<Option<ChanFactory>> = const { RefCell::new(None) };
}

impl<'de, T> Deserialize<'de> for Chan<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let id = String::deserialize(d)?;
        let send = CHANS
            .with(|c| c.borrow().as_ref().and_then(|f| f(&id)))
            .ok_or_else(|| D::Error::custom("invalid channel"))?;
        Ok(Chan { send, _t: PhantomData })
    }
}

/// Take argument `name` (snake_case here, camelCase on the wire) out of `args`. A missing key
/// reads as null, so `Option` arguments may be left out and required ones fail with its name.
fn arg<T: DeserializeOwned>(args: &mut Value, name: &str, chans: &ChanFactory) -> CmdResult<T> {
    let key = camel(name);
    let v = args.get_mut(&key).map(Value::take).unwrap_or(Value::Null);
    CHANS.with(|c| *c.borrow_mut() = Some(chans.clone()));
    let r = serde_json::from_value(v);
    CHANS.with(|c| *c.borrow_mut() = None);
    r.map_err(|e| CmdError(format!("invalid argument {key}: {e}")))
}

fn camel(snake: &str) -> String {
    let mut out = String::with_capacity(snake.len());
    let mut up = false;
    for c in snake.chars() {
        if c == '_' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

macro_rules! commands {
    ($($name:ident($($a:ident),*);)*) => {
        /// Every command `call` serves.
        pub const COMMANDS: &[&str] = &[$(stringify!($name)),*];

        /// Run command `cmd` with `args` (a JSON object).
        #[allow(unused_mut, unused_variables)]
        pub async fn call(state: &AppState, caller: Caller, cmd: &str, mut args: Value, chans: &ChanFactory) -> CmdResult<Value> {
            if let Some(why) = refusal(caller, cmd) {
                return Err(CmdError(why));
            }
            // Interrupted sessions are offered by the desktop app's own window, so a browser that app
            // serves is offered none and cannot continue them. patchbayd has no window: its browser
            // keeps both.
            if caller == Caller::Web && state.desktop.get().is_some() {
                match cmd {
                    "resume_candidates" => return Ok(Value::Array(Vec::new())),
                    "resume_apply" => return Err(CmdError("Continue interrupted sessions in the Patchbay app".to_owned())),
                    _ => {}
                }
            }
            // A browser reads a session's pictures only from inside its folder (pb-20261203-06).
            let cmd = if caller == Caller::Web && cmd == "code_session_image" { "code_session_image_web" } else { cmd };
            CALLER.scope(caller, async move {
                match cmd {
                    $(stringify!($name) => {
                        let r = $name(state, $(arg(&mut args, stringify!($a), chans)?),*).await?;
                        Ok(serde_json::to_value(r)?)
                    })*
                    other => Err(CmdError(format!("unknown command {other}"))),
                }
            })
            .await
        }
    };
}

commands! {
    list_providers();
    save_provider(input);
    delete_provider(id);
    provider_extras(id);
    set_provider_extras(id, headers, query);
    discover_models(provider_id);
    list_models();
    save_model(input);
    model_session_usage(id);
    delete_model(id, replacement_id);
    get_preferences();
    set_preferences(prefs);
    synthesize_speech(provider_id, base_url, model, voice, text, stream_id, on_audio);
    cancel_speech(stream_id);
    rewrite_for_speech(model_ref, text);
    get_setting(key);
    set_setting(key, value);
    web_search_status();
    claude_overview(cwd);
    agent_prompt_preview(cwd, model_ref, minify);
    set_web_search_key(key);
    clear_web_search_key();
    list_conversations();
    create_conversation(model_ref);
    update_conversation(id, title, model_ref, system_prompt, pinned, archived);
    delete_conversation(id);
    list_messages(conversation_id);
    switch_branch(conversation_id, message_id);
    search_messages(query, limit);
    search_code_sessions(query, limit);
    send_chat_message(conversation_id, model_ref, text, attachment_ids, parent_id, reasoning_effort, on_event);
    regenerate_reply(conversation_id, model_ref, user_message_id, reasoning_effort, on_event);
    cancel_chat(conversation_id);
    add_attachment_path(path);
    add_attachment_bytes(name, data_base64);
    attachment_thumbnail(id);
    attachment_image(id);
    create_share(path, cwd, ttl_secs);
    list_shares();
    revoke_share(token);
    list_code_sessions();
    create_code_session(cwd, model_ref, agent, host, permission_mode);
    list_agents(host);
    install_antigravity_agent();
    clear_antigravity_auth();
    list_claude_sessions();
    import_claude_sessions(ids, agent);
    update_code_session(id, title, model_ref, pinned, activity, archived);
    delete_code_session(id);
    code_auto_title(id);
    code_start(id);
    code_attach(id, catch_up, history);
    code_history(id, before, prompts);
    code_resume(id, point, running);
    code_is_running(id);
    code_live();
    code_stop(id);
    code_prompt(id, text, attachment_ids, mentions, prompt_id, force);
    code_unqueue(id, prompt_id);
    resume_candidates();
    resume_apply(checked);
    code_send_now(id, prompt_id);
    code_cancel(id);
    code_cancel_tool(id, tool_call_id);
    code_kill_shell(id, shell_id);
    code_set_model(id, model_id);
    code_set_config_option(id, config_id, value);
    code_authenticate(id, method_id, api_key);
    code_trust_folder(id, folder);
    code_set_agent(id, agent, model_ref);
    code_set_mode(id, mode_id);
    code_set_permission_mode(id, mode);
    code_rewind(id, ordinal, preview, revert_files);
    code_fork(id, ordinal, preview);
    code_usage(id);
    plan_accounts();
    cursor_plan_limits();
    cursor_plan_watching(open);
    antigravity_plan_limits();
    antigravity_plan_watching(open);
    session_plan_usage(id);
    pipe_pressure();
    wire_log_status();
    wire_log_set(on);
    wire_log_frames(session, last);
    wire_log_clear();
    wire_log_save();
    code_permission_respond(request_id, option_id, id);
    code_session_image(id, path);
    code_session_image_web(id, path);
    code_question_respond(request_id, answers, id);
    code_move(id, target, cwd);
    code_take_over(id, cwd);
    mesh_status();
    mesh_create(passphrase, name);
    mesh_join(url, passphrase, name);
    mesh_cancel_join();
    mesh_approve(node_id);
    mesh_reject(node_id);
    mesh_remove(node_id);
    mesh_leave();
    mesh_set_config(name, listen, advertise);
    mesh_add_address(url);
    mesh_set_passphrase(passphrase);
    mesh_chat_streams();
    browser_access_status();
    browser_access_set(enabled, listen);
    browser_pair_start(url);
    browser_pair_cancel();
    browser_pair_finish(name);
    browser_device_remove(id);
    browser_rotate_all();
    term_open(id, cwd, cols, rows, on_event, session_id, auth_method, login_provider);
    provider_sign_in_status(id);
    term_write(id, data);
    term_resize(id, cols, rows);
    term_close(id);
    get_code_transcript(id);
    save_code_transcript(id, json);
    list_project_files(cwd, session_id);
    list_mcp_servers();
    save_mcp_server(input);
    delete_mcp_server(id);
    gbot_status();
    gbot_setup_mcp();
    gbot_roster();
    create_gbot_conversation(target, title);
    send_gbot_message(conversation_id, text, parent_id, on_event);
    gbot_refresh(conversation_id);
    list_permission_rules();
    add_permission_rule(cwd, tool_kind, pattern);
    delete_permission_rule(id);
    list_sidebar_layout();
    apply_sidebar_layout(put, remove);
    list_roles();
    save_role(input);
    delete_role(id);
    save_template(input);
    delete_template(id);
    team_session_roles();
    list_team_templates();
    list_teams();
    create_team(input);
    team_attach(team_id, session_id, seat);
    team_detach(team_id, session_id);
    team_restart_member(team_id, session_id);
    team_archive(team_id);
    team_detail(team_id);
    team_board(team_id);
    team_decision_answer(team_id, decision_id, answer);
    team_item_brief_set(team_id, item_id, brief);
    list_library_roles();
    save_library_role(id, name, prompt, takeover, agent, model_ref);
    delete_library_role(id);
    set_session_role(id, role_id);
    apply_session_role(id, role_id, takes_over);
    restart_session_with_role(session_id, summary);
    list_prompts();
    save_prompt(id, name, content);
    delete_prompt(id);
    usage_report(days);
    list_dirs(path, host);
    new_session_options(host);
    host_info(host);
    scheduled_tasks();
    scheduled_task_preview(draft);
    scheduled_task_save(id, draft, digest);
    scheduled_task_set_enabled(id, enabled);
    scheduled_task_delete(id);
    scheduled_run_now(id, digest);
    scheduled_take_over(run_id);
}

async fn browser_access_status(state: &AppState) -> CmdResult<Value> {
    browser_access::cmd::status(state)
}

async fn browser_access_set(state: &AppState, enabled: Option<bool>, listen: Option<String>) -> CmdResult<Value> {
    browser_access::cmd::set(state, enabled, listen)
}

async fn browser_pair_start(state: &AppState, url: Option<String>) -> CmdResult<Value> {
    browser_access::cmd::pair_start(state, url)
}

async fn browser_pair_cancel(state: &AppState) -> CmdResult<Value> {
    browser_access::cmd::pair_cancel(state)
}

async fn browser_pair_finish(state: &AppState, name: String) -> CmdResult<Value> {
    browser_access::cmd::pair_finish(state, name)
}

async fn browser_device_remove(state: &AppState, id: String) -> CmdResult<Value> {
    browser_access::cmd::device_remove(state, id)
}

async fn browser_rotate_all(state: &AppState) -> CmdResult<Value> {
    browser_access::cmd::rotate_all(state)
}

// ---------------- scheduled tasks ----------------
//
// Desktop window only: `refusal` keys on the `scheduled_` prefix. The scheduler runs only in the
// desktop app's own backend (scheduler::spawn_loop), never in patchbayd.

/// How many runs the Scheduled page is given; the rest of the history stays in the database.
const SCHEDULED_HISTORY: i64 = 200;

/// The page's snapshot: every task and the newest runs.
async fn scheduled_tasks(state: &AppState) -> CmdResult<Value> {
    Ok(serde_json::json!({
        "tasks": scheduler::list_tasks(&state.db)?,
        "runs": scheduler::recent_runs(&state.db, SCHEDULED_HISTORY)?,
    }))
}

/// The card a person confirms, and its digest. No write.
async fn scheduled_task_preview(_state: &AppState, draft: scheduler::TaskDraft) -> CmdResult<scheduler::Preview> {
    Ok(draft.preview()?)
}

/// Save a new task (`id` null) or an edit. `digest` is the one from the card that showed this content.
async fn scheduled_task_save(state: &AppState, id: Option<String>, draft: scheduler::TaskDraft, digest: String) -> CmdResult<String> {
    let (now, tz) = (crate::db::now_ms(), scheduler::SystemLocal);
    let id = match id {
        Some(id) => {
            scheduler::update_task(&state.db, &id, &draft, &digest, now, &tz)?;
            id
        }
        None => scheduler::create_task(&state.db, &draft, &digest, now, &tz)?,
    };
    scheduler::announce(state, &[]);
    Ok(id)
}

async fn scheduled_task_set_enabled(state: &AppState, id: String, enabled: bool) -> CmdResult<()> {
    scheduler::set_enabled(&state.db, &id, enabled, crate::db::now_ms(), &scheduler::SystemLocal)?;
    scheduler::announce(state, &[]);
    Ok(())
}

async fn scheduled_task_delete(state: &AppState, id: String) -> CmdResult<()> {
    scheduler::delete_task(&state.db, &id)?;
    scheduler::announce(state, &[]);
    Ok(())
}

/// One immediate run of the stored prompt, through the clock's own claim path. The digest must be
/// the task's confirmed one, and `next_run_at` is left alone.
async fn scheduled_run_now(state: &AppState, id: String, digest: String) -> CmdResult<String> {
    let runner = scheduler::AppRunner(state.clone());
    let run = scheduler::run_now(&state.db, &runner, &id, &digest, crate::db::now_ms(), &scheduler::SystemLocal)?;
    scheduler::announce(state, &[&run]);
    Ok(run)
}

/// End an open run and hand its session to the person (scheduler::take_over).
async fn scheduled_take_over(state: &AppState, run_id: String) -> CmdResult<Option<String>> {
    let session = scheduler::take_over(state, &run_id).await?;
    scheduler::announce(state, &[&run_id]);
    Ok(session)
}

/// The Patchbay version and operating system of this computer, or with `host` of that computer.
async fn host_info(state: &AppState, host: Option<String>) -> CmdResult<Value> {
    match host.filter(|h| h != state.mesh.node_id()) {
        Some(h) => Ok(gateway::on_host(state, &serde_json::json!({ "host": h }), "host.info").await?),
        None => Ok(gateway::host_info_local()),
    }
}

/// Folders under `path` (default: home), for choosing a project folder without a native dialog;
/// with `host`, on that computer.
async fn list_dirs(state: &AppState, path: Option<String>, host: Option<String>) -> CmdResult<Value> {
    match host.filter(|h| h != state.mesh.node_id()) {
        Some(h) => Ok(gateway::on_host(state, &serde_json::json!({ "host": h, "path": path }), "fs.dirs").await?),
        None => Ok(gateway::list_dirs_local(path.as_deref(), &[])?),
    }
}

/// What starting a Code session here, or with `host` on that computer, offers: its installed
/// agents, default agent, home folder and recent folders.
async fn new_session_options(state: &AppState, host: Option<String>) -> CmdResult<Value> {
    match host.filter(|h| h != state.mesh.node_id()) {
        Some(h) => Ok(gateway::on_host(state, &serde_json::json!({ "host": h }), "code.new_options").await?),
        None => Ok(gateway::new_session_options_local(state, &[]).await?),
    }
}

/// The runtime background work runs on; the daemon sets it at startup.
pub static RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

/// Spawn a task from anywhere, including threads outside the async runtime.
pub fn spawn<F>(fut: F)
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(feature = "desktop")]
    if RUNTIME.get().is_none() {
        tauri::async_runtime::spawn(fut);
        return;
    }
    match tokio::runtime::Handle::try_current().ok().or_else(|| RUNTIME.get().cloned()) {
        Some(h) => {
            h.spawn(fut);
        }
        None => tracing::error!("no async runtime to spawn on"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every scheduled command, pinned. The `scheduled_` prefix is what `refusal` keys on, so a
    /// command that reaches the scheduler under another name would bypass every caller check.
    const SCHEDULED_COMMANDS: &[&str] = &[
        "scheduled_tasks",
        "scheduled_task_preview",
        "scheduled_task_save",
        "scheduled_task_set_enabled",
        "scheduled_task_delete",
        "scheduled_run_now",
        "scheduled_take_over",
    ];

    /// The body of `async fn name(...)` in api.rs source, up to its closing brace at column 0.
    fn body_of<'a>(src: &'a str, name: &str) -> &'a str {
        let head = format!("async fn {name}(");
        let start = src.find(&head).unwrap_or_else(|| panic!("no wrapper for {name}"));
        let rest = &src[start..];
        &rest[..rest.find("\n}").unwrap()]
    }

    #[test]
    fn every_command_that_reaches_the_scheduler_is_scheduled_prefixed_and_pinned() {
        let src = include_str!("api.rs");
        // Only commands with a wrapper here can reach the scheduler from this file.
        let wrappers = COMMANDS.iter().copied().filter(|c| src.contains(&format!("async fn {c}(")));
        let reaching: Vec<&str> = wrappers.filter(|c| body_of(src, c).contains("scheduler::")).collect();
        assert_eq!(reaching, SCHEDULED_COMMANDS, "each pinned, and each pinned one reaches the scheduler");
        for cmd in reaching {
            assert!(cmd.starts_with("scheduled_"), "{cmd} would bypass the refusal gate");
        }
        for cmd in SCHEDULED_COMMANDS {
            assert!(COMMANDS.contains(cmd), "{cmd} is not served");
        }
    }

    #[test]
    fn item_brief_set_is_the_desktop_windows_alone() {
        assert!(COMMANDS.contains(&"team_item_brief_set"));
        assert!(refusal(Caller::Desktop, "team_item_brief_set").is_none());
        for caller in [Caller::Socket, Caller::Web] {
            assert!(refusal(caller, "team_item_brief_set").is_some(), "{caller:?}");
        }
    }

    #[test]
    fn a_folder_is_never_trusted_from_the_local_socket() {
        assert!(refusal(Caller::Socket, "code_trust_folder").is_some());
        assert!(refusal(Caller::Desktop, "code_trust_folder").is_none());
        assert!(refusal(Caller::Web, "code_trust_folder").is_none());
    }

    #[test]
    fn scheduled_commands_are_the_desktop_windows_alone() {
        for cmd in SCHEDULED_COMMANDS {
            assert!(refusal(Caller::Desktop, cmd).is_none(), "{cmd}");
            for caller in [Caller::Socket, Caller::Web] {
                assert!(refusal(caller, cmd).is_some(), "{cmd} for {caller:?}");
            }
        }
        assert!(refusal(Caller::Web, "list_providers").is_none());
    }

    /// The 4 gbot commands that send, write files or persist a thread are Desktop-only; the 2
    /// reads are open. Pinned by name so a rename cannot quietly move one side of the line.
    const GBOT_MUTATING: &[&str] =
        &["gbot_setup_mcp", "create_gbot_conversation", "send_gbot_message", "gbot_refresh"];

    #[test]
    fn gbot_commands_are_desktop_only_except_the_two_reads() {
        for cmd in GBOT_READS {
            assert!(COMMANDS.contains(cmd), "{cmd} is not served");
            for caller in [Caller::Socket, Caller::Web] {
                assert!(refusal(caller, cmd).is_none(), "{cmd} for {caller:?}");
            }
        }
        for cmd in GBOT_MUTATING {
            assert!(COMMANDS.contains(cmd), "{cmd} is not served");
            for caller in [Caller::Socket, Caller::Web] {
                assert!(refusal(caller, cmd).is_some(), "{cmd} for {caller:?}");
            }
        }
        for cmd in GBOT_MUTATING {
            assert!(refusal(Caller::Desktop, cmd).is_none(), "{cmd} for Desktop");
        }
    }

    /// Every gbot-related name in `commands!` must be gated or in the read allowlist: a new
    /// command is Desktop-only by default, never silently open.
    #[test]
    fn every_gbot_command_is_gated_or_allowlisted() {
        let gbot: Vec<&str> = COMMANDS.iter().copied().filter(|c| is_gbot_command(c)).collect();
        assert!(gbot.len() >= 6, "the gbot family went missing: {gbot:?}");
        for cmd in gbot {
            if GBOT_READS.contains(&cmd) {
                continue;
            }
            for caller in [Caller::Socket, Caller::Web] {
                assert!(
                    refusal(caller, cmd).is_some(),
                    "{cmd} is neither gated nor in GBOT_READS for {caller:?}"
                );
            }
        }
        // A name that is not served yet is gated by the substring, so the guard is not circular.
        assert!(refusal(Caller::Web, "delete_gbot_conversation").is_some());
    }

    #[test]
    fn camel_case_keys() {
        assert_eq!(camel("provider_id"), "providerId");
        assert_eq!(camel("data_base64"), "dataBase64");
        assert_eq!(camel("id"), "id");
    }

    #[test]
    fn args_read_by_camel_case_name() {
        let chans: ChanFactory = Arc::new(|_| None);
        let mut args = serde_json::json!({ "conversationId": "c1", "limit": 5 });
        let id: String = arg(&mut args, "conversation_id", &chans).unwrap();
        let missing: Option<String> = arg(&mut args, "parent_id", &chans).unwrap();
        assert_eq!(id, "c1");
        assert_eq!(missing, None);
        let err = arg::<String>(&mut args, "model_ref", &chans).unwrap_err();
        assert!(err.0.contains("modelRef"), "{}", err.0);
    }

    #[test]
    fn channels_come_from_the_callers_factory() {
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let g = got.clone();
        let chans: ChanFactory = Arc::new(move |id| {
            let g = g.clone();
            let id = id.to_owned();
            Some(Arc::new(move |v: Value| {
                g.lock().unwrap().push((id.clone(), v));
                true
            }) as ChanSend)
        });
        let mut args = serde_json::json!({ "onEvent": "__CHANNEL__:7" });
        let ch: Chan<u32> = arg(&mut args, "on_event", &chans).unwrap();
        assert!(ch.send(3));
        assert_eq!(got.lock().unwrap()[0], ("__CHANNEL__:7".to_owned(), serde_json::json!(3)));
    }
}
