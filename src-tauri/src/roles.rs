//! Standalone session roles (pb-20261117-04): a synced library of named prompts that a session starts
//! from, and a restart that reuses the role's CURRENT text.
//!
//! Not the Teams roles in `teams.rs` (those bind a seat and reach the agent as instructions). Role text
//! here is a FIRST PROMPT: an ordinary turn in the transcript, never a system injection. `role_id` on the
//! session is a label only: nothing here or elsewhere reads it to grant authority or to pick a takeover
//! target (the person picks the target; the backend only checks it is one of their own live sessions).

use anyhow::{Result, anyhow, bail};

use crate::db::{CodeSession, LibraryRole};
use crate::{AppState, CmdError, CmdResult, session_activity};

fn err(e: anyhow::Error) -> CmdError {
    CmdError(format!("{e:#}"))
}

pub(crate) async fn list_library_roles(state: &AppState) -> CmdResult<Vec<LibraryRole>> {
    Ok(state.db.list_library_roles()?)
}

pub(crate) async fn save_library_role(
    state: &AppState,
    id: Option<String>,
    name: String,
    prompt: String,
    takeover: bool,
) -> CmdResult<LibraryRole> {
    if name.trim().is_empty() {
        return Err(CmdError("name is required".into()));
    }
    if prompt.trim().is_empty() {
        return Err(CmdError("prompt is required".into()));
    }
    Ok(state.db.save_library_role(id.as_deref(), name.trim(), &prompt, takeover)?)
}

pub(crate) async fn delete_library_role(state: &AppState, id: String) -> CmdResult<()> {
    Ok(state.db.delete_library_role(&id)?)
}

/// Label a session with a role (or clear it). Sends nothing.
pub(crate) async fn set_session_role(state: &AppState, id: String, role_id: Option<String>) -> CmdResult<()> {
    if state.db.get_code_session(&id)?.is_none() {
        return Err(CmdError("code session not found".into()));
    }
    Ok(state.db.set_code_session_role(&id, role_id.as_deref())?)
}

/// The session a takeover role replaces, as the first prompt names it.
pub(crate) struct Predecessor {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) computer: String,
    /// Restarted away: it can no longer answer.
    pub(crate) archived: bool,
}

impl Predecessor {
    fn of(state: &AppState, s: &CodeSession) -> Self {
        let computer = s.host_node.as_deref().map(|h| state.mesh.member_name(h)).unwrap_or_else(|| "this computer".into());
        Self { id: s.id.clone(), title: s.title.clone(), computer, archived: s.archived_at.is_some() }
    }
}

/// The first prompt: the role's text, then (takeover roles only) a block built from Patchbay data alone.
/// Text only: it writes no link, lineage or creator, and gives the predecessor no authority.
pub(crate) fn first_prompt(role: &LibraryRole, predecessor: Option<&Predecessor>) -> String {
    let Some(p) = predecessor else { return role.prompt.clone() };
    let title = p.title.replace(['\n', '\r'], " ");
    let how = if p.archived {
        "It was archived when this session replaced it, so it cannot answer. Work from the files in the workspace and from what the people involved tell you."
    } else {
        "If it is still running, use send_agent_message to ask it for a handoff of its current state and open work, then tell it to stand down. If it does not answer, say so and work from the files in the workspace."
    };
    format!(
        "{}\n\n---\nYou are taking over from another session.\nPredecessor: \"{title}\" (session id {}, on {}).\n{how}",
        role.prompt, p.id, p.computer
    )
}

/// The one place a role is applied to a session: label it, then send the first prompt through the normal
/// prompt path (which routes to the session's host).
pub(crate) async fn apply_role(state: &AppState, id: &str, role: &LibraryRole, takes_over: Option<&str>) -> Result<()> {
    let predecessor = match takes_over {
        None => None,
        Some(_) if !role.takeover => bail!("role \"{}\" does not take over a session", role.name),
        Some(pid) => {
            let s = state.db.get_code_session(pid)?.ok_or_else(|| anyhow!("the session to take over from was not found"))?;
            if s.id == id {
                bail!("a session cannot take over from itself");
            }
            if s.archived_at.is_some() {
                bail!("the session to take over from is archived");
            }
            Some(Predecessor::of(state, &s))
        }
    };
    state.db.set_code_session_role(id, Some(&role.id))?;
    let text = first_prompt(role, predecessor.as_ref());
    #[cfg(test)]
    ROLE_PROMPTS.lock().unwrap().push((id.to_owned(), text.clone()));
    crate::code_prompt(state, id.to_owned(), text, Vec::new(), None, None, None)
        .await
        .map_err(|e| anyhow!(e.0))
}

/// The prompt `apply_role` sent each session, so a test can compare it with the role text.
#[cfg(test)]
pub(crate) static ROLE_PROMPTS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// New Session: label the fresh session with the role and send its first prompt. A failure to send leaves
/// the session in place with its role; the caller tells the person.
pub(crate) async fn apply_session_role(
    state: &AppState,
    id: String,
    role_id: String,
    takes_over: Option<String>,
) -> CmdResult<()> {
    let role = state.db.get_library_role(&role_id)?.ok_or_else(|| CmdError("that role no longer exists".into()))?;
    apply_role(state, &id, &role, takes_over.as_deref()).await.map_err(err)
}

/// Restart with fresh context: a new session with the same folder, agent, model and mode, the role's CURRENT
/// text as its first prompt, and the old one archived. A team seat uses the team path instead.
pub(crate) async fn restart_session_with_role(state: &AppState, session_id: String) -> CmdResult<CodeSession> {
    restart_inner(state, &session_id).await.map_err(err)
}

fn mid_turn(state: &AppState, id: &str) -> bool {
    state.code.is_busy(id)
        || matches!(
            session_activity(state, id),
            crate::code::stall::Activity::Running | crate::code::stall::Activity::Waiting | crate::code::stall::Activity::Stalled
        )
}

async fn restart_inner(state: &AppState, old_id: &str) -> Result<CodeSession> {
    let old = state.db.get_code_session(old_id)?.ok_or_else(|| anyhow!("unknown Code session {old_id}"))?;
    if old.archived_at.is_some() {
        bail!("session {old_id} is archived");
    }
    if old.host_node.as_deref().is_some_and(|h| h != state.mesh.node_id()) {
        bail!("session {old_id} runs on another computer; restart it there");
    }
    if crate::teams::is_active_team_member(&state.data_dir, old_id) {
        bail!("this session holds a team seat; restart it from the team");
    }
    let role_id = old.role_id.clone().ok_or_else(|| anyhow!("this session has no role"))?;
    let role = state
        .db
        .get_library_role(&role_id)?
        .ok_or_else(|| anyhow!("its role was deleted, so there is nothing to restart from"))?;
    if mid_turn(state, old_id) {
        bail!("refused: session is currently mid-turn");
    }
    // A takeover role points at the session it replaces: the old one, now archived.
    let predecessor = role.takeover.then(|| Predecessor { archived: true, ..Predecessor::of(state, &old) });

    if !state.code.stop_and_wait(old_id, std::time::Duration::from_millis(crate::code::acp::AGENT_MANAGER_STOP_MS)) {
        bail!("refused: the previous agent process did not exit");
    }
    if let Some(bridge) = state.agent_message_bridge.get() {
        bridge.revoke(old_id);
    }
    crate::archive_code_session(state, old_id, true).await?;
    if mid_turn(state, old_id) {
        let _ = crate::archive_code_session(state, old_id, false).await;
        bail!("refused: session is currently mid-turn");
    }

    let model = old.agent_model.as_deref().or(old.model_ref.as_deref()).map(str::to_owned);
    let new = match crate::create_code_session_local(state, &old.cwd, model.as_deref(), Some(old.agent.clone()), Some(&old.permission_mode)) {
        Ok(s) => s,
        Err(e) => {
            let _ = crate::archive_code_session(state, old_id, false).await;
            return Err(e);
        }
    };
    let setup: Result<()> = async {
        state.db.inherit_code_session_provenance(old_id, &new.id)?;
        state.db.set_code_session_title(&new.id, &old.title, true)?;
        crate::teams::start_agent(state, &new.id).await?;
        let text = first_prompt(&role, predecessor.as_ref());
        #[cfg(test)]
        ROLE_PROMPTS.lock().unwrap().push((new.id.clone(), text.clone()));
        state.db.set_code_session_role(&new.id, Some(&role.id))?;
        crate::code_prompt_local(
            state,
            new.id.clone(),
            text,
            Vec::new(),
            Vec::new(),
            state.mesh.node_id().to_owned(),
            None,
            false,
        )
        .await?;
        Ok(())
    }
    .await;
    if let Err(e) = setup {
        state.code.stop(&new.id);
        let _ = crate::delete_code_session(state, new.id.clone()).await;
        let _ = crate::archive_code_session(state, old_id, false).await;
        return Err(e);
    }
    (state.emit)("mesh://changed", serde_json::json!({ "tables": ["code_sessions"] }));
    Ok(state.db.get_code_session(&new.id)?.unwrap_or(new))
}
