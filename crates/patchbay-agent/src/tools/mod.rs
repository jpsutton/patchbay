//! The tools the agent offers the model.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::BufRead;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use patchbay_llm::{Part, ToolSpec};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::session::Session;

pub mod ask;
pub mod fs;
pub mod misc;
pub mod notebook;
pub mod search;
pub mod shell;
pub mod shell_lint;
pub mod skill;
pub mod task;
pub mod web;

/// What a tool hands back: the model's view, the client's view, and raw data for the card.
pub struct ToolOutput {
    /// What the model reads: `Text` and `Image` parts.
    pub content: Vec<Part>,
    /// ACP tool-call content for the card; empty means "show the text".
    pub ui: Vec<Value>,
    pub raw: Value,
    pub is_error: bool,
    /// Merged into the final update's `_meta` (a command's exit code).
    pub meta: Option<Value>,
}

impl ToolOutput {
    pub fn text(s: impl Into<String>) -> Self {
        ToolOutput { content: vec![Part::Text(s.into())], ui: Vec::new(), raw: Value::Null, is_error: false, meta: None }
    }

    pub fn error(s: impl Into<String>) -> Self {
        ToolOutput { is_error: true, ..Self::text(s) }
    }

    pub fn with_ui(mut self, ui: Vec<Value>) -> Self {
        self.ui = ui;
        self
    }

    pub fn text_of(&self) -> String {
        let mut out = String::new();
        for p in &self.content {
            if let Part::Text(t) = p {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        out
    }
}

pub struct ToolCtx {
    pub session: Arc<Session>,
    pub call_id: String,
    pub cancel: CancellationToken,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// ACP tool kind: read, edit, delete, move, search, execute, think, fetch, switch_mode, other.
    fn kind(&self) -> &'static str;
    fn title(&self, input: &Value) -> String;
    /// The card title when the session can add to it (a call that names an earlier one by id).
    fn title_in(&self, input: &Value, _session: &Session) -> String {
        self.title(input)
    }
    /// Extra card `_meta` for a call that names an earlier one by id: what that one is.
    fn meta_in(&self, _input: &Value, _session: &Session) -> Option<Value> {
        None
    }
    fn locations(&self, _input: &Value, _session: &Session) -> Vec<String> {
        Vec::new()
    }
    /// Safe to run next to other read-only calls.
    fn read_only(&self) -> bool {
        false
    }
    /// Whether this call may run beside other calls of the same step.
    fn concurrent(&self, _input: &Value) -> bool {
        self.read_only()
    }
    /// Plan mode offers only tools that report true.
    fn allowed_in_plan(&self) -> bool {
        self.read_only()
    }
    /// Whether the client must approve this call first.
    fn needs_permission(&self, _input: &Value, _session: &Session) -> bool {
        false
    }
    /// ACP content for the permission request (a diff of the change).
    async fn preview(&self, _input: &Value, _session: &Session) -> Vec<Value> {
        Vec::new()
    }
    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput;
}

pub struct Registry {
    tools: Vec<Arc<dyn Tool>>,
    /// Offered to the model but refused when called (see [`Registry::refuse`]).
    refused: Vec<String>,
}

/// A tool still offered to the model but refused when called: a fork keeps the main agent's exact
/// tool list so its request shares the main agent's cached prefix.
struct Refused(Arc<dyn Tool>);

#[async_trait]
impl Tool for Refused {
    fn spec(&self) -> ToolSpec {
        self.0.spec()
    }
    fn kind(&self) -> &'static str {
        self.0.kind()
    }
    fn title(&self, input: &Value) -> String {
        self.0.title(input)
    }
    fn title_in(&self, input: &Value, session: &Session) -> String {
        self.0.title_in(input, session)
    }
    fn meta_in(&self, input: &Value, session: &Session) -> Option<Value> {
        self.0.meta_in(input, session)
    }
    fn allowed_in_plan(&self) -> bool {
        self.0.allowed_in_plan()
    }
    async fn run(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
        ToolOutput::error(ctx.session.prompts().msg("fork_refused", &[("name", &self.0.spec().name)]))
    }
}

impl Registry {
    pub fn builtin(web_fetch: bool, web_search: bool) -> Registry {
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(fs::Read),
            Arc::new(fs::Write),
            Arc::new(fs::Edit),
            Arc::new(search::Glob),
            Arc::new(search::Grep),
            Arc::new(shell::Bash),
            Arc::new(shell::BashOutput),
            Arc::new(shell::KillShell),
            Arc::new(notebook::NotebookEdit),
            Arc::new(misc::TodoWrite),
            Arc::new(misc::ExitPlanMode),
            Arc::new(ask::AskUserQuestion),
            Arc::new(task::Task::default()),
            Arc::new(task::SendMessage),
            Arc::new(task::TaskStop),
            Arc::new(task::TaskStatus),
        ];
        if web_fetch {
            tools.push(Arc::new(web::WebFetch));
        }
        if web_search {
            tools.push(Arc::new(web::WebSearch));
        }
        Registry { tools, refused: Vec::new() }
    }

    /// Keep offering the tools named in `names`, but refuse every call to them.
    pub fn refuse(&mut self, names: &[&str]) {
        self.refused.extend(names.iter().map(|n| (*n).to_owned()));
    }

    /// Whether the tool named `name` is on offer.
    pub fn offers(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.spec().name == name)
    }

    /// Keep only the tools whose name `keep` accepts.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.tools.retain(|t| keep(&t.spec().name));
    }

    pub fn push(&mut self, t: Arc<dyn Tool>) {
        self.tools.push(t);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let t = self.tools.iter().find(|t| t.spec().name == name).cloned()?;
        if self.refused.iter().any(|r| r == name) {
            return Some(Arc::new(Refused(t)));
        }
        Some(t)
    }

    /// The tools to offer, with minified descriptions when `p` asks for them.
    pub fn specs(&self, plan_mode: bool, p: crate::prompts::Prompts) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|t| !plan_mode || t.allowed_in_plan())
            .map(|t| {
                let mut s = t.spec();
                s.description = p.tool_description(&s.name, std::mem::take(&mut s.description));
                s
            })
            .collect()
    }
}

// --- input helpers ---

pub fn str_arg<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

pub fn u64_arg(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
}

pub fn bool_arg(input: &Value, key: &str) -> bool {
    input.get(key).is_some_and(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
}

// --- paths ---

/// Agent config and instruction names (lowercase), matched as any path component. One list: what asks for
/// approval, the native worker's prompt floor and the team refresh trust check all read it.
pub const AGENT_CONFIG: &[&str] = &[
    ".git", ".claude", ".cursor", ".grok", ".opencode", ".kilocode", ".codex", ".agents", ".agent", ".gemini", ".mcp.json",
    "opencode.json", "opencode.jsonc", ".kilocoderules", ".cursorrules", "claude.local.md", "agents.override.md",
];

/// `text` after case folding. Through upper case: `to_lowercase` alone keeps letters whose capital is
/// an ASCII one, and ligatures. Lower case first, for the capital sharp s.
fn fold_case(text: &str) -> String {
    text.to_lowercase().to_uppercase().to_lowercase()
}

/// `name` as it is compared with an ASCII name: after case folding, without what is still not ASCII
/// (some file systems ignore characters of no width).
pub fn fold_name(name: &str) -> String {
    let mut folded = fold_case(name);
    folded.retain(|c| c.is_ascii());
    folded
}

/// Whether a path component equals the lowercase ASCII `name`. Names are compared after case folding.
pub fn same_name(component: &str, name: &str) -> bool {
    fold_name(component) == name
}

/// Whether `p` lies inside `root`.
///
/// On Unix a link is followed before applying `..`. Windows folds plain paths first.
///
/// What a path's PREFIX names (a drive, a share, a device) is compared first and on its own
/// ([`prefix_key`]): a path on another drive or another machine's share is outside whatever its
/// tail says, the way `\\?\C:\x` and `\\server\share\x` once read as the current drive's `\x`. And
/// judging `p` never touches another machine or a device namespace: [`resolve`] gives up (so the
/// answer is no) the moment the walk, including the target of a link, names a share that is not the
/// root's own or a device, before any filesystem call on it, so the check itself cannot make
/// Windows connect to an attacker's share and send it the user's credentials.
pub fn inside(root: &Path, p: &Path) -> bool {
    #[cfg(windows)]
    if ambiguous_windows_path(p) || verbatim_has_dot_components(p) {
        return false;
    }
    // The root is the session's own directory: trusted, it may be anywhere.
    let Some(root_r) = resolve(root, None) else { return false };
    let own = prefix_key(&root_r);
    let Some(p_r) = resolve(p, Some(&own)) else { return false };
    prefix_key(&p_r) == own && without_prefix(&p_r).starts_with(without_prefix(&root_r))
}

/// `p` with every `/` read as `\` when it is a verbatim drive or share path (`\\?\C:\...`,
/// `\\?\UNC\server\share\...`); any other path unchanged.
pub fn verbatim_separators(p: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::path::Prefix::{VerbatimDisk, VerbatimUNC};
        let slash = u16::from(b'/');
        let backslash = u16::from(b'\\');
        let separators = |c| if c == slash { backslash } else { c };
        if p.as_os_str().encode_wide().take(4).map(separators).eq([backslash, backslash, u16::from(b'?'), backslash])
            && p.as_os_str().encode_wide().any(|c| c == slash)
        {
            let wide: Vec<u16> = p.as_os_str().encode_wide().map(separators).collect();
            let path = PathBuf::from(OsString::from_wide(&wide));
            if matches!(path.components().next(), Some(Component::Prefix(pc)) if matches!(pc.kind(), VerbatimDisk(_) | VerbatimUNC(..))) {
                return std::borrow::Cow::Owned(path);
            }
        }
    }
    std::borrow::Cow::Borrowed(p)
}

/// Windows can drop a trailing dot or space from a name. A colon in a name
/// selects a stream. A device name stands for the device in any folder. These names
/// cannot be judged by literal comparison.
#[cfg(any(windows, test))]
pub fn ambiguous_windows_name(name: &str) -> bool {
    !matches!(name, "." | "..") && (name.ends_with(['.', ' ']) || name.contains(':') || is_windows_device_name(name))
}

/// Whether `name` is a Windows device name, in any case, with or without an extension or spaces before it.
#[cfg(any(windows, test))]
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let Some(port) = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")) else { return false };
    let mut port = port.chars();
    matches!((port.next(), port.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
}

/// Whether a Windows path has a name that cannot be judged literally, or names a drive without its root
/// (`C:x` starts at that drive's current directory).
#[cfg(windows)]
pub fn ambiguous_windows_path(path: &Path) -> bool {
    use std::path::Prefix::{DeviceNS, Disk, UNC, Verbatim, VerbatimUNC};
    let path = verbatim_separators(path);
    path.components().any(|c| match c {
        Component::Normal(name) => ambiguous_windows_name(&name.to_string_lossy()),
        Component::Prefix(p) => match p.kind() {
            Disk(_) => !path.has_root(),
            UNC(server, share) | VerbatimUNC(server, share) => [server, share].iter().any(|name| ambiguous_windows_name(&name.to_string_lossy())),
            Verbatim(name) | DeviceNS(name) => ambiguous_windows_name(&name.to_string_lossy()),
            _ => false,
        },
        _ => false,
    })
}

#[cfg(any(windows, test))]
fn fold_parent_components(path: &Path) -> PathBuf {
    let rooted = path.has_root();
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(components.last(), Some(Component::Normal(_))) => {
                components.pop();
            }
            Component::ParentDir if rooted => {}
            other => components.push(other),
        }
    }
    let mut folded = PathBuf::new();
    let mut separate = false;
    for component in components {
        match component {
            Component::Prefix(_) | Component::RootDir => folded.push(component),
            _ => {
                // Append a name as text so it cannot be read as a new path prefix.
                if folded.as_os_str().is_empty() && matches!(Path::new(component.as_os_str()).components().next(), Some(Component::Prefix(_))) {
                    folded.push(".");
                    separate = true;
                }
                if separate {
                    folded.as_mut_os_string().push(std::path::MAIN_SEPARATOR_STR);
                }
                folded.as_mut_os_string().push(component.as_os_str());
                separate = true;
            }
        }
    }
    if folded.as_os_str().is_empty() {
        folded.push(".");
    }
    folded
}

/// Apply Windows separators and fold plain paths before following any links.
pub fn normalize_windows_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    let path = verbatim_separators(path);
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if p.kind().is_verbatim())
        && path.components().any(|c| c == Component::ParentDir)
    {
        let folded = fold_parent_components(&path);
        // A drive-relative parent starts at that drive's current directory.
        if matches!(folded.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
            && folded.components().any(|c| c == Component::ParentDir)
            && let Ok(absolute) = std::path::absolute(&folded)
        {
            return std::borrow::Cow::Owned(absolute);
        }
        return std::borrow::Cow::Owned(folded);
    }
    path
}

#[cfg(windows)]
fn verbatim_has_dot_components(path: &Path) -> bool {
    let path = verbatim_separators(path);
    matches!(path.components().next(), Some(Component::Prefix(p)) if p.kind().is_verbatim())
        && path.as_os_str().as_encoded_bytes().split(|&b| b == b'\\').any(|part| matches!(part, b"." | b".."))
}

/// Whether `p` names another machine's share, a device or a volume namespace: a path that opens
/// with a pair of separators (a UNC share, `\\?\UNC\...`, `\\.\...`, `\\?\Volume{...}`, even `\\host`
/// alone) or with the NT prefix `\??\`, unless it is a verbatim drive (`\\?\C:\...`) or the share the
/// root `cwd` itself lives on. Windows takes either slash and any mix of them as a separator, so the
/// text is normalized first: `//host/share`, `\/host/share` and `/\host/share` are UNC too. `localhost`,
/// `127.0.0.1` and the machine's own name are foreign like any other host (a loopback connection can be
/// relayed). LEXICAL: it reads the text and calls nothing on the filesystem, so asking never connects
/// to anything. Off Windows a leading `//` or a backslash means nothing special: always false there.
pub fn foreign_location(cwd: &Path, p: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if is_network_url(&p.to_string_lossy()) {
        return true; // below the guard: Windows only, where a network URL can reach a share
    }
    let n = p.to_string_lossy().replace('/', "\\");
    if n.starts_with(r"\??\") {
        return true; // the NT object namespace, which CreateFile passes straight through
    }
    if !n.starts_with(r"\\") {
        return false;
    }
    let key = prefix_key(Path::new(&n));
    if key.starts_with("disk:") {
        return false; // `\\?\C:\...`: a verbatim drive is local
    }
    let cwd_n = cwd.to_string_lossy().replace('/', "\\");
    !(key.starts_with("unc:") && key == prefix_key(Path::new(&cwd_n)))
}

/// A path written as a network URL: `smb:` anything, or `file:` with a host that is not empty and not
/// `localhost` (`file://host/share`, `file://host:445/share`), or with an empty host and a path that
/// itself opens with a pair of separators (`file:////host/share`). `file:///x`, `file://localhost/x` and
/// `file:///C:/x` are this machine. Case does not matter and a backslash counts as a slash. LEXICAL.
fn is_network_url(s: &str) -> bool {
    let t = s.replace('\\', "/").to_ascii_lowercase();
    if t.starts_with("smb:") {
        return true;
    }
    let Some(rest) = t.strip_prefix("file://") else { return false };
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    if host.is_empty() { path.starts_with('/') } else { host != "localhost" }
}

/// The refusal for a raw path argument that names a network location or a device path
/// ([`foreign_location`]), judged on the TEXT before the path is resolved, joined, stat'ed or opened.
/// Every path-taking tool calls it first in `run`, so it holds however the tool was reached; the
/// dispatcher refuses the same paths before any hook or approval (`turn.rs`).
pub fn foreign_refusal(session: &Session, raw: &str) -> Option<String> {
    foreign_target(&session.cwd, Path::new(raw)).then(|| session.prompts().msg("foreign_location", &[("path", raw)]))
}

/// Sensitive files, as paths relative to the data dir. Matched by prefix on the last component so
/// `db.sqlite-wal`, `shares.json.tmp`, `teams.db-wal` are covered. `patchbay.sqlite` is the database's
/// real name; `db.sqlite` is kept as named in the brief. `teams.db` holds role capabilities;
/// `mesh` (the whole dir: identity.json and secrets.json hold the mesh keys); `browser-devices*` holds
/// paired-browser credential hashes; `agent/sessions` and `agent/subagents` hold saved transcripts.
const PROTECTED_DATA_PATHS: &[&str] =
    &["db.sqlite", "patchbay.sqlite", "teams.db", "ipc-token", "web-token", "patchbayd.sock", "shares.json", "mesh", "browser-devices", "agent/sessions", "agent/subagents"];

/// Existing protected entries in `data` (the directory itself and `data/mesh`), as listed on disk.
fn protected_entries(data: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [data.to_path_buf(), data.join("mesh")] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let rel = dir.strip_prefix(data).unwrap_or(&dir).join(e.file_name());
            if rel_is_protected(&rel.to_string_lossy()) {
                out.push(e.path());
            }
        }
    }
    out
}

/// `rel` (after case folding, `/` separated) names a protected file, or lies under a name that would be
/// one (so a protected file cannot be pre-empted by a directory of that name).
fn rel_is_protected(rel: &str) -> bool {
    let rel = fold_name(rel).replace('\\', "/");
    PROTECTED_DATA_PATHS.iter().any(|f| rel.starts_with(f))
}

/// Follow links, including dangling links, and append missing components as written.
/// Return `None` when a link chain outruns `hops`.
fn resolve_real(p: &Path, hops: usize) -> Option<PathBuf> {
    #[cfg(windows)]
    if ambiguous_windows_path(p) || verbatim_has_dot_components(p) {
        return None;
    }
    let p = &normalize_windows_path(p);
    let mut cur = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => cur = std::fs::canonicalize(&cur).unwrap_or(cur).parent().map(Path::to_path_buf).unwrap_or_default(),
            Component::CurDir => {}
            other => {
                cur.push(other.as_os_str());
                if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.is_symlink()) {
                    if hops == 0 {
                        return None;
                    }
                    if let Ok(t) = std::fs::read_link(&cur) {
                        let base = cur.parent().map(Path::to_path_buf).unwrap_or_default();
                        cur = resolve_real(&base.join(normalize_windows_path(&t)), hops - 1)?;
                    }
                } else if let Ok(r) = std::fs::canonicalize(&cur) {
                    cur = r;
                }
            }
        }
    }
    Some(cur)
}

/// True when `path` is one of Patchbay's own sensitive files under `data_dir` ([`PROTECTED_DATA_PATHS`]):
/// by name after symlinks and `..` are resolved (compared after case folding, since the data dir
/// may sit on a case-insensitive filesystem), or as the resolved target of a protected entry that
/// is itself a link, or (unix) by being the same file (dev/ino, so hard links) as an existing
/// protected entry. Only those files: `data_dir/agent/worktrees` and the rest stay writable. A link
/// chain longer than [`LINK_HOPS`] counts as protected (fail closed). Used by Write, Edit,
/// NotebookEdit and rewind. Not applied to Bash: a shell can reach these files in ways a path check
/// cannot see.
/// shortcut: check and write are separate opens (TOCTOU), so another local process that can already
/// write the data dir could swap a path between them; upgrade to opening once and checking the handle.
/// shortcut: a protected entry that is itself a link chain over [`LINK_HOPS`] is not followed in reverse (its
/// final target can be written directly); planting such a link in the data dir needs a shell, which is out of scope.
/// shortcut: no hard-link check on Windows (needs file ids); add one when Windows is a target.
pub fn protected_path(data_dir: &Path, path: &Path) -> bool {
    let path = verbatim_separators(path);
    #[cfg(windows)]
    {
        if ambiguous_windows_path(&path) || verbatim_has_dot_components(&path) {
            return true;
        }
        // Keep literal reserved ancestors without querying components removed by the fold.
        if path.components().any(|c| c == Component::ParentDir) && prefix_key(&path) == prefix_key(data_dir) {
            let data = fold_case(&without_prefix(data_dir).to_string_lossy());
            let raw = fold_case(&without_prefix(&path).to_string_lossy());
            if Path::new(&raw).strip_prefix(&data).is_ok_and(|rel| rel_is_protected(&rel.to_string_lossy())) {
                return true;
            }
        }
    }
    // Check each remaining ancestor as well as the final name.
    normalize_windows_path(&path).ancestors().any(|p| protected_one(data_dir, p))
}

fn protected_one(data_dir: &Path, path: &Path) -> bool {
    let (Some(target), Some(data)) = (resolve_real(path, LINK_HOPS), resolve_real(data_dir, LINK_HOPS)) else {
        return true;
    };
    let (t, d) = (fold_case(&target.to_string_lossy()), fold_case(&data.to_string_lossy()));
    if let Some(rel) = Path::new(&t).strip_prefix(&d).ok().map(|r| r.to_string_lossy().into_owned())
        && rel_is_protected(&rel)
    {
        return true;
    }
    // mesh/ may itself be a link elsewhere: compare against where it really is, so protected files
    // (and a regular file or dir pre-empting a missing one) are refused there too.
    if let Some(real) = resolve_real(&data.join("mesh"), LINK_HOPS)
        && Path::new(&t).starts_with(fold_case(&real.to_string_lossy()))
    {
        return true;
    }
    #[cfg(unix)]
    let meta = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&target).ok().map(|m| (m.dev(), m.ino()))
    };
    protected_entries(&data).iter().any(|e| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Some(m), Ok(em)) = (meta, std::fs::metadata(e)) && m == (em.dev(), em.ino()) {
                return true;
            }
        }
        resolve_real(e, LINK_HOPS).is_some_and(|r| fold_case(&r.to_string_lossy()) == t)
    })
}

/// Refusal text for a protected file or an unjudged Windows write path.
pub fn protected_refusal(session: &Session, raw: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let path = Path::new(raw);
        if verbatim_has_dot_components(path) {
            return Some(format!("Refused: {raw} contains a dot component in a verbatim Windows path."));
        }
        if ambiguous_windows_path(path) {
            return Some(format!("Refused: {raw} contains a Windows path name with a trailing dot, trailing space, or stream separator, a device name, or a drive without its root."));
        }
    }
    let (data, path) = (session.host.data_dir(), session.joined_path(raw));
    // A database that is itself a link has its `-wal` and `-shm` beside the real file, outside the data folder.
    (protected_path(&data, &path) || LiveDatabases::new(&data).holds(&path))
        .then(|| format!("Refused: {raw} is one of Patchbay's own data files and cannot be changed with the file tools."))
}

/// The databases the app keeps open, by name in the data folder. Matched by prefix, so `-wal`, `-shm`
/// and `-journal` are covered.
const LIVE_DATABASES: &[&str] = &["db.sqlite", "patchbay.sqlite", "teams.db"];

/// A database and the files SQLite keeps beside it.
const DATABASE_SUFFIXES: &[&str] = &["", "-wal", "-shm", "-journal"];

fn is_live_name(name: &std::ffi::OsStr) -> bool {
    let name = fold_name(&name.to_string_lossy());
    LIVE_DATABASES.iter().any(|f| name.starts_with(f))
}

/// The live database files of one data folder, listed once so a Grep can ask about every file it meets.
///
/// Code that runs in the app process must never open these files, not even to read: closing any
/// descriptor of a file drops all POSIX locks the process holds on it, SQLite's included. Another process
/// that opens the database next then takes it for unused and truncates `-shm` under the app's mapping,
/// which kills the app with SIGBUS. So this only lists the folder, stats and canonicalizes; it opens no
/// file. Narrower than [`protected_path`] on purpose: transcripts and the rest stay readable.
/// shortcut: on Windows a hard link under another name is not recognized (the file id needs an open handle or
/// an unstable API). Windows locks belong to the handle, so the crash above does not happen there.
#[derive(Default)]
pub struct LiveDatabases {
    /// The data folder, canonical.
    dir: PathBuf,
    /// Where the files really are, canonical: a database in the folder may be a link to elsewhere.
    files: BTreeSet<PathBuf>,
    /// Device and inode of each, for hard links.
    #[cfg(unix)]
    ids: Vec<(u64, u64)>,
}

impl LiveDatabases {
    pub fn new(data_dir: &Path) -> LiveDatabases {
        #[cfg(windows)]
        let data_dir = &*normalize_windows_path(data_dir);
        let dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        // The fixed names are asked for one by one as well: the folder may be reachable but not listable.
        let mut names: BTreeSet<OsString> =
            LIVE_DATABASES.iter().flat_map(|f| DATABASE_SUFFIXES.iter().map(move |s| format!("{f}{s}").into())).collect();
        names.extend(std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name()).filter(|n| is_live_name(n)));
        let mut files = BTreeSet::new();
        for real in names.iter().filter_map(|n| std::fs::canonicalize(dir.join(n)).ok()) {
            // SQLite keeps these beside the real file, not beside a link to it.
            for suffix in DATABASE_SUFFIXES {
                let mut f = real.clone().into_os_string();
                f.push(suffix);
                files.insert(PathBuf::from(f));
            }
        }
        LiveDatabases {
            #[cfg(unix)]
            ids: files.iter().filter_map(|f| file_id(f)).collect(),
            dir,
            files,
        }
    }

    /// Whether opening `path` would open one of these files. Cheap for any other file: the path is
    /// resolved only when its name fits (or, on Windows, when it is a link).
    pub fn holds(&self, path: &Path) -> bool {
        #[cfg(windows)]
        let path = &*normalize_windows_path(path);
        #[cfg(unix)]
        if file_id(path).is_some_and(|id| self.ids.contains(&id)) {
            return true;
        }
        let named = path.file_name().is_some_and(|n| {
            is_live_name(n)
                || self.files.iter().any(|f| f.file_name() == Some(n))
                || (cfg!(windows) && n.to_string_lossy().contains('~')) // may be a short (8.3) name
        });
        // Off Windows the inode has already followed a link.
        if !named && !(cfg!(windows) && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())) {
            return false;
        }
        // A path that does not resolve cannot be opened either.
        let Ok(real) = std::fs::canonicalize(path) else { return false };
        self.files.contains(&real) || (real.parent() == Some(self.dir.as_path()) && real.file_name().is_some_and(is_live_name))
    }

    /// The first of these files that the `ignore` crate would open when a walk enters `dir`: it reads the
    /// folder's ignore files itself, through links. When `.git` is a file (a worktree), it also follows that
    /// file to `commondir` and from there to `info/exclude`, so this takes the same steps, each file asked
    /// about before it is read.
    pub fn held_ignore_file(&self, dir: &Path) -> Option<PathBuf> {
        let held = |p: PathBuf| self.holds(&p).then_some(p);
        let git = dir.join(".git");
        let found = [dir.join(".ignore"), dir.join(".gitignore"), git.clone(), git.join("info/exclude")].into_iter().find_map(held);
        if found.is_some() || !git.is_file() {
            return found;
        }
        let first_line = |p: &Path| std::io::BufReader::new(std::fs::File::open(p).ok()?).lines().next()?.ok();
        let git_dir = PathBuf::from(first_line(&git)?.strip_prefix("gitdir: ")?);
        let pointer = git_dir.join("commondir");
        if self.holds(&pointer) {
            return Some(pointer);
        }
        let common = first_line(&pointer)?;
        let common = if common.starts_with('.') { git_dir.join(common) } else { PathBuf::from(common) };
        held(common.join("info/exclude"))
    }

    /// Refusal text when a walk that starts at `root` would open one of these files before its entry filter
    /// is asked: the crate reads the ignore files of the root and of every folder above it first. Folders
    /// below the root are for the filter ([`Self::held_ignore_file`]).
    pub fn walk_refusal(&self, root: &Path) -> Option<String> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        root.ancestors().find_map(|d| self.held_ignore_file(d)).map(|p| live_refusal_text(&p))
    }
}

/// Device and inode of what `path` leads to.
#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn live_refusal_text(path: &Path) -> String {
    format!("{} is a database Patchbay has open, and reading it from inside the app can crash Patchbay.", path.display())
}

/// Refusal text when `path` is a live database file of the app ([`LiveDatabases`]). Ask before any open.
/// shortcut: the check and the caller's open are two steps, so a path swapped between them is not caught.
/// Opening first and checking the handle is no fix: closing that handle is what must not happen.
pub fn live_database_refusal(data_dir: &Path, path: &Path) -> Option<String> {
    LiveDatabases::new(data_dir).holds(path).then(|| live_refusal_text(path))
}

/// Most links followed in [`foreign_target`]; a chain longer than that is refused, not followed.
const LINK_HOPS: usize = 16;

/// [`foreign_location`] for the path AND for where any link on the way to it points: a link in the
/// project whose target is another machine's share (or a device path) is refused exactly like the
/// share written out, because the first thing Windows does with such a path (a canonicalize, a stat,
/// the search that walks it) is connect to the share and send the user's credentials.
///
/// LOCAL and lexical: each component is read with `symlink_metadata` (the link itself, never what it
/// points at) and `read_link`, and the TEXT of a target is judged; nothing is opened through a link,
/// and the walk stops at the first link that leads off the machine, so no component behind it is
/// touched. Links to links are followed up to [`LINK_HOPS`]. This is the one check every caller uses:
/// the dispatcher (`turn.rs`), each tool's own `foreign_refusal`, and the permission classifier
/// (`src-tauri/src/code/permissions.rs`).
pub fn foreign_target(cwd: &Path, p: &Path) -> bool {
    foreign_target_with(cwd, p, &OsLinks)
}

/// What a link on the way to a path points at. The one question the walk asks the filesystem, so a
/// test can hand in a reader that records every question and see that a path on another machine's
/// share (or a device path) is refused from its text without any.
pub trait LinkReader {
    /// Where `p` points when it is a symlink; `None` when it is not one or cannot be read.
    fn link_target(&self, p: &Path) -> Option<PathBuf>;
}

/// The operating system's answer: `symlink_metadata` (the link itself, never what it points at) and
/// `read_link`.
pub struct OsLinks;

impl LinkReader for OsLinks {
    fn link_target(&self, p: &Path) -> Option<PathBuf> {
        if !std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        std::fs::read_link(p).ok()
    }
}

/// [`foreign_target`] with the reader given. The LEXICAL [`foreign_location`] comes first and
/// answers for a path written as another machine's share without asking the reader anything:
/// `symlink_metadata` on a component of such a path would itself connect to the share.
pub fn foreign_target_with(cwd: &Path, p: &Path, links: &dyn LinkReader) -> bool {
    foreign_location(cwd, p) || (cfg!(windows) && link_leads_off_machine(cwd, p, LINK_HOPS, links))
}

fn link_leads_off_machine(cwd: &Path, p: &Path, hops: usize, links: &dyn LinkReader) -> bool {
    let p = verbatim_separators(p);
    let p = if p.is_absolute() { p.into_owned() } else { cwd.join(p) };
    let p = normalize_windows_path(&p);
    let mut real = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                real.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                real.push(name);
                let Some(target) = links.link_target(&real) else { continue };
                let target = if target.is_absolute() { target } else { real.parent().map(|d| d.join(&target)).unwrap_or(target) };
                if foreign_location(cwd, &target) || hops == 0 || link_leads_off_machine(cwd, &target, hops - 1, links) {
                    return true;
                }
            }
            other => real.push(other.as_os_str()),
        }
    }
    false
}

/// What a path's prefix names, for comparing two of them: `C:` and `\\?\C:` are one drive,
/// `\\server\share` and `\\?\UNC\server\share` one share, case does not matter. Anything else (a
/// device `\\.\X`, `\\?\GLOBALROOT`, a `\\?\Volume{GUID}`) is a namespace of its own. A path with no
/// prefix (everywhere but Windows) names "".
fn prefix_key(p: &Path) -> String {
    use std::path::Prefix::*;
    match p.components().next() {
        Some(Component::Prefix(pc)) => match pc.kind() {
            Disk(d) | VerbatimDisk(d) => format!("disk:{}", (d as char).to_ascii_uppercase()),
            UNC(server, share) | VerbatimUNC(server, share) => {
                format!("unc:{}\\{}", server.to_string_lossy().to_lowercase(), share.to_string_lossy().to_lowercase())
            }
            Verbatim(name) | DeviceNS(name) => format!("other:{}", name.to_string_lossy().to_lowercase()),
        },
        _ => String::new(),
    }
}

/// Whether a walk may go on through `prefix` (the first component of a path, or of a link's
/// target): a local drive, or the share the root itself is on (`own`). Another machine's share and
/// every device or volume namespace stop it before anything is opened.
fn prefix_allowed(prefix: &std::ffi::OsStr, own: &str) -> bool {
    let key = prefix_key(Path::new(prefix));
    key.starts_with("disk:") || (key.starts_with("unc:") && key == own)
}

/// `p` without its prefix: what is left to compare once the prefixes are known to be the same.
fn without_prefix(p: &Path) -> PathBuf {
    p.components().filter(|c| !matches!(c, Component::Prefix(_))).collect()
}

/// One step of [`resolve`], owned so a symlink's target can be spliced in front of the
/// steps still to come.
enum Step {
    Prefix(OsString),
    Root(OsString),
    /// `.`: the directory already resolved.
    Here,
    /// `..`: the directory above.
    Parent,
    Name(OsString),
}

impl Step {
    fn of(c: Component<'_>) -> Step {
        match &c {
            Component::Prefix(p) => Step::Prefix(p.as_os_str().to_os_string()),
            Component::RootDir => Step::Root(c.as_os_str().to_os_string()),
            Component::CurDir => Step::Here,
            Component::ParentDir => Step::Parent,
            Component::Normal(n) => Step::Name(n.to_os_string()),
        }
    }
}

/// Follow links after applying the platform's path rules.
/// Steps that do not exist yet stay as they are, so a file about to be written is judged
/// by the path it will have; the part that exists ends up canonicalized ([`canonical_prefix`]),
/// which settles case on a case-insensitive filesystem and, on Windows, the `\\?\` form and
/// the 8.3 short names, so a path and the root it sits in are spelled alike.
///
/// `own` is the prefix key of the root ([`prefix_key`]) for a path that is not trusted, `None` for
/// the root itself. `None` comes back when the walk meets a prefix it may not go through
/// ([`prefix_allowed`]) or a chain of links it cannot follow to the end: the caller reads either as
/// "not inside" without having opened anything it should not.
fn resolve(p: &Path, own: Option<&str>) -> Option<PathBuf> {
    let p = &normalize_windows_path(p);
    // A relative path means "from here", and `..` may climb out of here.
    let mut real = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().map(|d| d.canonicalize().unwrap_or(d)).unwrap_or_default()
    };
    // Splice a link's target in front of the steps still to come, so the rest of the path
    // lands where the link points. The budget bounds links that point at each other; past
    // it the path is not judged at all (`None`), because leaving the link by name would let the
    // canonicalization at the end follow it, wherever it goes.
    let mut hops = 64;
    let mut queue: VecDeque<Step> = p.components().map(Step::of).collect();
    while let Some(step) = queue.pop_front() {
        match step {
            Step::Prefix(d) => {
                if own.is_some_and(|own| !prefix_allowed(&d, own)) {
                    return None;
                }
                real = PathBuf::from(d)
            }
            Step::Root(r) => {
                // On Windows the root completes the prefix named just above it: a drive (`C:`),
                // a verbatim drive (`\\?\C:`), a UNC share (`\\server\share`). The prefix stays:
                // dropping it left `\\?\C:\x` and `\\server\share\x` as a bare `\x`, which the
                // end of this function resolved against the CURRENT drive. Anywhere else the root
                // is the path's own and replaces what came before it.
                if matches!(real.components().next(), Some(Component::Prefix(_))) {
                    real.push(r);
                } else {
                    real = PathBuf::from(r);
                }
            }
            Step::Here => {}
            Step::Parent => {
                real.pop();
            }
            Step::Name(n) => {
                real.push(n);
                if std::fs::symlink_metadata(&real).is_ok_and(|m| m.file_type().is_symlink())
                    && let Ok(target) = std::fs::read_link(&real)
                {
                    if hops == 0 {
                        return None;
                    }
                    // A target that cannot be judged literally is not followed.
                    #[cfg(windows)]
                    if ambiguous_windows_path(&target) || verbatim_has_dot_components(&target) {
                        return None;
                    }
                    hops -= 1;
                    real.pop();
                    let mut target: VecDeque<Step> = normalize_windows_path(&target).components().map(Step::of).collect();
                    target.append(&mut queue);
                    queue = target;
                }
            }
        }
    }
    Some(canonical_prefix(real))
}

/// `p` with every link on the way followed ONCE, by the link's text, and the result canonicalized: the
/// path to hand an opener instead of the one that was judged. Another machine's share or a device
/// path (as the path, or as the target of any link on the way) gives `None` before anything on it is
/// touched, so resolving cannot connect to it. What comes back has no link left in it, so an opener
/// that follows links has nothing to follow. Residual: a component swapped for a link or junction
/// after this returns (needs write access to a folder on the path) is still followed by the opener.
pub fn resolve_for_open(p: &Path) -> Option<PathBuf> {
    resolve(p, Some(""))
}

/// `real` with its longest EXISTING ancestor canonicalized and the rest (not there yet, so no
/// link in it to follow) appended as written. A path that exists is canonicalized whole, as
/// before. The old code gave up on a path that did not exist and returned it uncanonicalized:
/// on Windows that left a short-name, non-verbatim spelling to be compared with the root's
/// canonical verbatim long-name one, so a file about to be written inside the root read as
/// outside it.
fn canonical_prefix(real: PathBuf) -> PathBuf {
    let mut tail = Vec::new();
    let mut head = real.as_path();
    loop {
        if let Ok(mut done) = head.canonicalize() {
            done.extend(tail.iter().rev());
            return done;
        }
        match (head.parent(), head.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                head = parent;
            }
            // Nothing of it exists (or it ends in `..`, which `resolve` has already applied).
            _ => return real,
        }
    }
}

/// `p` relative to `root` when inside it, for short display.
pub fn display_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string_lossy().into_owned())
}

/// Keep the head and tail of long output, with a note of how much was cut.
pub fn clip_middle(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let half = max / 2;
    let mut head = half;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - half;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\n…[{} characters cut]…\n{}", &s[..head], s.len() - head - (s.len() - tail), &s[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names_must_be_unambiguous() {
        for name in ["folder.", "folder ", "notes.txt:summary", "drive:more"] {
            assert!(ambiguous_windows_name(name), "{name}");
        }
        for name in [".", "..", ".config", "some notes.txt", "notes.txt"] {
            assert!(!ambiguous_windows_name(name), "{name}");
        }
    }

    #[test]
    fn windows_device_names_are_ambiguous() {
        for name in [
            "CON", "prn", "Aux", "NUL", "conin$", "CONOUT$", "COM0", "com1", "COM9", "LPT0", "lpt9", "COM¹", "com²", "LPT³",
            "nul.txt", "Con.tar.gz", "aux .txt", "com1  .log",
        ] {
            assert!(ambiguous_windows_name(name), "{name}");
        }
        for name in ["console", "con-1.txt", "null", "auxiliary.rs", "COM", "com10", "COMA", "lpt", "LPT¹1", "my.con", "conin", "COM⁴"] {
            assert!(!ambiguous_windows_name(name), "{name}");
        }
    }

    #[test]
    fn names_are_compared_after_case_folding() {
        for (component, name) in [
            (".MCP.json", ".mcp.json"),
            (".cur\u{17f}or", ".cursor"),
            (".\u{212a}ilocode", ".kilocode"),
            ("con\u{fb01}g.toml", "config.toml"),
            (".g\u{200b}it", ".git"),
        ] {
            assert!(same_name(component, name), "{component:?}");
        }
        for component in ["git", ".gitignore", "caf\u{e9}.md", "stra\u{df}e.rs", "\u{8a2d}\u{5b9a}.md", ""] {
            assert!(!AGENT_CONFIG.iter().any(|name| same_name(component, name)), "{component:?}");
        }
        // The list is what a folded name is compared with.
        assert!(AGENT_CONFIG.iter().all(|name| fold_name(name) == *name));
    }

    /// Patchbay's own data files, by a name that does not exist yet.
    #[test]
    fn data_file_names_are_compared_after_case_folding() {
        let base = scratch("datafold");
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["\u{17f}hares.json", "web-to\u{212a}en", "me\u{17f}h/new.json", "team\u{17f}.db-wal", "ipc-\u{200b}token"] {
            assert!(protected_path(&data, &data.join(name)), "{name:?}");
        }
        for name in ["notes.txt", "caf\u{e9}.md", "\u{8a2d}\u{5b9a}.json"] {
            assert!(!protected_path(&data, &data.join(name)), "{name:?}");
        }
        assert!(is_live_name("team\u{17f}.db-shm".as_ref()));
        assert!(is_live_name("patchbay.\u{17f}qlite".as_ref()));
        assert!(!is_live_name("notes.txt".as_ref()));
        assert_eq!(fold_case("\u{1e9e}"), "ss");
    }

    #[test]
    fn windows_parent_components_fold_lexically() {
        assert_eq!(fold_parent_components(Path::new("work/folder/../notes.txt")), Path::new("work/notes.txt"));
        assert_eq!(fold_parent_components(Path::new("work/../../notes.txt")), Path::new("../notes.txt"));
        assert_eq!(fold_parent_components(Path::new("/../../notes.txt")), Path::new("/notes.txt"));
        assert_eq!(fold_parent_components(Path::new("work/..")), Path::new("."));
    }

    #[test]
    fn refused_tools_stay_offered() {
        let all = Registry::builtin(false, false);
        let mut fork = Registry::builtin(false, false);
        fork.refuse(&["Task", "AskUserQuestion"]);
        let names = |r: &Registry| r.specs(false, crate::prompts::Prompts::new(false)).into_iter().map(|s| s.name).collect::<Vec<_>>();
        // Same list, same order: the fork's request keeps the main agent's cached prefix.
        assert_eq!(names(&all), names(&fork));
        // A refused tool comes back wrapped; the rest are the registry's own.
        let task = fork.get("Task").unwrap();
        assert!(!Arc::ptr_eq(&task, &fork.get("Task").unwrap()));
        assert_eq!(task.spec().name, "Task");
        assert!(Arc::ptr_eq(&fork.get("Read").unwrap(), &fork.get("Read").unwrap()));
    }

    #[test]
    fn insideness_folds_dotdot() {
        let root = std::env::temp_dir();
        assert!(inside(&root, &root.join("a/b.txt")));
        assert!(inside(&root, &root.join("a/../b.txt")));
        assert!(!inside(&root, &root.join("../outside.txt")));
        assert!(!inside(&root, Path::new("/etc/passwd")));
    }

    /// A symlink inside the root plus `..` must not walk out of it. The filesystem
    /// resolves `root/link/..` as "wherever the link points, then up one", so judging
    /// `link/..` as if it sat in `root` hands out paths that live outside the root —
    /// this is the gap `Session::may_read` inherits, since it gates on `inside`.
    #[test]
    #[cfg(unix)]
    fn a_symlink_cannot_smuggle_dotdot_out_of_root() {
        let base = crate::test_dir::TestDir::new("inside");
        let root = base.join("root");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("stolen.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(base.join("outside"), root.join("link")).unwrap();

        // `root/link/../stolen.txt` is `outside/../stolen.txt` = `base/stolen.txt`: outside
        // the root, and the file is really there, so a read through it would succeed.
        assert!(!inside(&root, &root.join("link/../stolen.txt")), "symlink + .. escaped the root");
        // The link alone names a path outside the root too.
        assert!(!inside(&root, &root.join("link/anything.txt")));

        // A dangling link is still a link: its target is where an access would land.
        std::os::unix::fs::symlink(base.join("nowhere"), root.join("dangling")).unwrap();
        assert!(!inside(&root, &root.join("dangling")), "a dangling link points outside");
        assert!(!inside(&root, &root.join("dangling/../stolen.txt")));

        // What is genuinely inside still passes, `..` and all.
        assert!(inside(&root, &root.join("nested/file.txt")));
        assert!(inside(&root, &root.join("nested/../nested/file.txt")));
        assert!(inside(&root, &root));
        // A link that points back inside stays inside.
        std::os::unix::fs::symlink(root.join("nested"), root.join("inlink")).unwrap();
        assert!(inside(&root, &root.join("inlink/file.txt")));
        assert!(inside(&root, &root.join("inlink/../nested/file.txt")));
    }

    #[test]
    fn clips_the_middle() {
        let s = "a".repeat(100);
        let c = clip_middle(&s, 20);
        assert!(c.starts_with("aaaaaaaaaa\n…[80 characters cut]…\naaaaaaaaaa"), "{c}");
        assert_eq!(clip_middle("short", 20), "short");
    }

    // --- pb-20261111-71: the sandbox boundary on Windows -----------------------------------
    // Until now no test exercised an ESCAPE on Windows: the symlink test is `cfg(unix)`, and on
    // the Windows runner the two tests that fail (`insideness_folds_dotdot`, the `may_read` one)
    // stop at their first, in-root assert, so the escape asserts after it never ran. These run
    // the escape directions on their own, on every platform, and add the Windows-only ones
    // (a junction, a directory symlink, an 8.3 short-name alias, mixed separators).

    fn scratch(tag: &str) -> crate::test_dir::TestDir {
        let base = crate::test_dir::TestDir::new(&format!("{tag}"));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    /// `..` out of the root is outside, however it is written.
    #[test]
    fn dotdot_out_of_the_root_is_not_inside() {
        let base = scratch("dotdot");
        let root = base.join("work");
        std::fs::create_dir_all(root.join("a")).unwrap();
        assert!(!inside(&root, &root.join("../outside.txt")));
        assert!(!inside(&root, &root.join("a/../../outside.txt")));
        assert!(!inside(&root, &root.join("a/../..")));
        // A sibling whose name starts with the root's name is not under it.
        assert!(!inside(&root, &base.join("work-evil/x.txt")));
        // The control: staying under the root with `..` that does not climb out. The path
        // exists, so both sides resolve alike (a path that does not exist yet is the over-deny).
        std::fs::write(root.join("a/in.txt"), "x").unwrap();
        assert!(inside(&root, &root.join("a/../a/in.txt")));
    }

    /// An absolute path somewhere else is outside.
    #[test]
    fn an_absolute_path_elsewhere_is_not_inside() {
        let base = scratch("elsewhere");
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        let elsewhere = PathBuf::from("/etc/passwd");
        #[cfg(windows)]
        let elsewhere = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32");
        assert!(!inside(&root, &elsewhere));
    }

    /// Windows accepts `\` and `/` in one path: `..` written either way must climb out all the same.
    #[test]
    #[cfg(windows)]
    fn dotdot_with_mixed_separators_is_not_inside() {
        let base = scratch("mixed");
        let root = base.join("work");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();
        let r = root.display();
        for escape in [
            format!("{r}\\a/../..\\stolen.txt"),
            format!("{r}/a\\..\\../stolen.txt"),
            format!("{r}\\..\\stolen.txt"),
            format!("{r}/../stolen.txt"),
            format!("{r}\\a\\..\\..\\stolen.txt"),
        ] {
            assert!(!inside(&root, Path::new(&escape)), "mixed separators escaped the root: {escape}");
        }
        // The control: the same mixture that stays under the root, on a file that exists.
        std::fs::write(root.join("a/in.txt"), "x").unwrap();
        assert!(inside(&root, Path::new(&format!("{r}\\a/../a\\in.txt"))));
    }

    /// A skip is not a pass. On a developer's machine it says so and returns; in CI
    /// (`GITHUB_ACTIONS`) it fails, so a step the runner could not run shows up as unverified
    /// instead of as an `ok`, which a passing test's captured output would hide.
    #[cfg(windows)]
    fn skip(reason: &str) {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "SKIPPED, this step is unverified here: {reason}");
        eprintln!("skipped: {reason}");
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        // `mklink /J` makes a directory junction and needs no privilege. Audited for
        // pb-20261111-10 (cmd /C quote escaping): paths cannot contain `"`, and the /C tail
        // starts with `mklink`, never a quote — std's quoting reaches cmd intact here.
        let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(out.status.success(), "mklink /J failed: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }

    /// A junction inside the root that points outside it: what lies behind it is outside, whether
    /// the file exists or is about to be written.
    #[test]
    #[cfg(windows)]
    fn a_junction_is_followed_after_parent_components_fold() {
        let base = scratch("junction");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        std::fs::write(root.join("real/in.txt"), "x").unwrap();
        junction(&root.join("link"), &outside);

        assert!(!inside(&root, &root.join("link/secret.txt")), "an existing file behind a junction");
        assert!(!inside(&root, &root.join("link/newfile.txt")), "a new file behind a junction");
        assert!(!inside(&root, &root.join("link")), "the junction itself names a place outside");
        let path = root.join("link/../notes.txt");
        assert!(inside(&root, &path));
        assert_eq!(resolve_for_open(&path).unwrap(), root.join("notes.txt").canonicalize().unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
        // The controls: a real directory under the root stays inside, so the asserts above are not vacuous.
        assert!(inside(&root, &root.join("real/in.txt")));
        // A junction that points back inside stays inside.
        junction(&root.join("inlink"), &root.join("real"));
        assert!(inside(&root, &root.join("inlink/in.txt")));
    }

    /// A directory symlink needs a privilege (or developer mode) to create: where it cannot be made
    /// the test says so and returns; the GitHub runner can.
    #[test]
    #[cfg(windows)]
    fn a_directory_symlink_out_of_the_root_is_not_inside() {
        let base = scratch("dirsym");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        if let Err(e) = std::os::windows::fs::symlink_dir(&outside, root.join("link")) {
            skip(&format!("cannot create a directory symlink here ({e})"));
            return;
        }
        assert!(!inside(&root, &root.join("link/secret.txt")));
        assert!(!inside(&root, &root.join("link/newfile.txt")));
        assert!(!inside(&root, &root.join("link")));
    }

    #[cfg(windows)]
    fn short_path(p: &Path) -> PathBuf {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        unsafe extern "system" {
            fn GetShortPathNameW(long: *const u16, short: *mut u16, len: u32) -> u32;
        }
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buf = vec![0u16; 1024];
        // SAFETY: `wide` is NUL-terminated and `buf` is as long as the length passed.
        let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        assert!(n > 0 && n < buf.len(), "GetShortPathNameW failed for {}", p.display());
        PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
    }

    /// A place outside the root reached by its 8.3 short name is still outside, and a place inside
    /// the root reached by its short name is still inside (both sides must agree on the spelling).
    #[test]
    #[cfg(windows)]
    fn an_8_3_short_name_alias_cannot_hide_a_place_outside_the_root() {
        let base = scratch("short");
        let root = base.join("work_directory_with_a_long_name");
        let outside = base.join("outside_directory_with_a_long_name");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(root.join("in.txt"), "x").unwrap();
        let (short_outside, short_root) = (short_path(&outside), short_path(&root));
        if short_outside == outside || short_root == root {
            skip("this volume does not make 8.3 short names");
            return;
        }
        // Outside, by its short name: an existing file and one about to be written.
        assert!(!inside(&root, &short_outside.join("secret.txt")), "existing file via an 8.3 alias");
        assert!(!inside(&root, &short_outside.join("newfile.txt")), "new file via an 8.3 alias");
        assert!(!inside(&short_root, &outside.join("secret.txt")), "root by short name, file by long name");
        // Inside, by either spelling of either side, for a file that exists.
        assert!(inside(&root, &short_root.join("in.txt")));
        assert!(inside(&short_root, &root.join("in.txt")));
        assert!(inside(&short_root, &short_root.join("in.txt")));
    }


    // --- pb-20261111-71: a path that does not exist yet --------------------------------------

    /// A file about to be written inside the root is inside it. Before, a path that did not exist
    /// was compared as written with a root that was canonicalized: on Windows the two spellings
    /// (`\\?\` and short names) never matched.
    #[test]
    fn a_new_file_in_the_root_is_inside() {
        let base = scratch("newfile");
        let root = base.join("work");
        std::fs::create_dir_all(root.join("a")).unwrap();
        assert!(inside(&root, &root.join("new.txt")));
        assert!(inside(&root, &root.join("a/new.txt")));
        assert!(inside(&root, &root.join("a/b/c/new.txt")), "several missing levels");
        assert!(inside(&root, &root.join("a/../a/new.txt")));
        // The same file with the escape asserts beside it, so "inside" is not just "everything".
        assert!(!inside(&root, &root.join("../new.txt")));
        assert!(!inside(&root, &root.join("a/../../new.txt")));
        assert!(!inside(&root, &base.join("work-evil/new.txt")));
        assert!(!inside(&root, &base.join("elsewhere/new.txt")));
    }

    /// The existing part of a path is spelled the way the filesystem spells it, so a root written
    /// in another case still holds a new file (a case-insensitive filesystem: Windows, macOS).
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_new_file_in_the_root_is_inside_whatever_the_case() {
        let base = scratch("newcase");
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let upper = base.join("WORK");
        if !upper.exists() {
            eprintln!("skipped: this volume is case-sensitive");
            return;
        }
        assert!(inside(&root, &upper.join("new.txt")));
        assert!(inside(&upper, &root.join("new.txt")));
        assert!(!inside(&upper, &base.join("WORK-evil/new.txt")));
    }

    /// New files behind a junction are outside FOR THE RIGHT REASON: the same junction path with a
    /// real directory in its place is inside, so a refusal below is the link being followed, not the
    /// blanket "a path that does not exist is outside" that used to hide it.
    #[test]
    #[cfg(windows)]
    fn a_new_file_behind_a_junction_is_outside_and_one_in_a_real_directory_is_inside() {
        let base = scratch("newjunction");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        junction(&root.join("link"), &outside);
        assert!(inside(&root, &root.join("real/nope/new.txt")), "control: a new file in a real directory");
        assert!(!inside(&root, &root.join("link/nope/new.txt")), "a new file behind a junction");
        assert!(!inside(&root, &root.join("link/new.txt")));
    }

    /// The same on Windows with the 8.3 spellings: a new file in the root reached by the root's short
    /// name is inside; a new file outside it by its short name is not.
    #[test]
    #[cfg(windows)]
    fn a_new_file_is_judged_the_same_in_short_and_long_spellings() {
        let base = scratch("newshort");
        let root = base.join("work_directory_with_a_long_name");
        let outside = base.join("outside_directory_with_a_long_name");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (short_root, short_outside) = (short_path(&root), short_path(&outside));
        if short_root == root || short_outside == outside {
            skip("this volume does not make 8.3 short names");
            return;
        }
        assert!(inside(&root, &short_root.join("new.txt")));
        assert!(inside(&short_root, &root.join("new.txt")));
        assert!(inside(&short_root, &short_root.join("new.txt")));
        assert!(!inside(&root, &short_outside.join("new.txt")));
        assert!(!inside(&short_root, &outside.join("new.txt")));
    }


    // --- pb-20261111-71, the security bar on the new-file change ---------------------------------
    // Judging a path that does not exist yet by its canonical existing ancestor turns the new-file
    // paths from "always outside" into "decided by where they really are". These pin the escapes
    // that must stay outside (each one is a NEW file, so a lexical shortcut for new files would let
    // it through) and the verbatim spellings both sides must agree on.

    /// A root, an outside directory with a secret, and the long-named dirs the link kinds below use.
    /// The scratch folder comes back first: dropping it removes the folder, so the caller holds it.
    #[cfg(windows)]
    fn link_fixture(tag: &str) -> (crate::test_dir::TestDir, PathBuf, PathBuf) {
        let base = scratch(tag);
        let root = base.join("work_directory_with_a_long_name");
        let outside = base.join("outside_directory_with_a_long_name");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        (base, root, outside)
    }

    /// The four tests below take one kind of link each (so one regression names the kind that
    /// broke): every NEW file behind it is outside, with an in-root control. A lexical shortcut for
    /// a path that does not exist yet would let each of them through.
    #[test]
    #[cfg(windows)]
    fn a_new_file_behind_a_junction_by_its_long_name_is_outside() {
        let (_base, root, outside) = link_fixture("nl-junction");
        let link = root.join("a_junction_with_a_long_name");
        junction(&link, &outside);
        assert!(!inside(&root, &link.join("new.txt")), "new file behind a junction");
        assert!(!inside(&root, &link.join("x/y/new.txt")), "new file, several missing levels, behind a junction");
        assert!(inside(&root, &root.join("a").join("new.txt")), "control: a new file in a real directory");
    }

    /// The junction reached by its 8.3 short name lies lexically inside the root; only resolving it
    /// shows it is not.
    #[test]
    #[cfg(windows)]
    fn a_new_file_behind_a_junction_named_by_its_8_3_alias_is_outside() {
        let (_base, root, outside) = link_fixture("nl-alias");
        let link = root.join("a_junction_with_a_long_name");
        junction(&link, &outside);
        let short = short_path(&link);
        if short == link {
            skip("this volume does not make 8.3 short names");
            return;
        }
        // `short` shortens every component (the root's too), so it differs from the root as text. The
        // alias that matters keeps the root's long name and shortens only the junction's: lexically it
        // lies INSIDE the root, which is what a lexical shortcut would believe.
        let alias = root.join(short.file_name().unwrap());
        assert!(!inside(&root, &alias.join("new.txt")), "new file behind a junction named by its 8.3 alias (long root)");
        assert!(!inside(&root, &alias.join("secret.txt")), "existing file behind a junction named by its 8.3 alias (long root)");
        assert!(!inside(&root, &short.join("new.txt")), "new file behind a junction named by its 8.3 alias (all short)");
        assert!(!inside(&root, &short.join("secret.txt")), "existing file behind a junction named by its 8.3 alias (all short)");
        assert!(inside(&root, &short_path(&root).join("a").join("new.txt")), "control: a new file in the root by its short name");
    }

    #[test]
    #[cfg(windows)]
    fn a_new_file_behind_a_directory_symlink_is_outside() {
        let (_base, root, outside) = link_fixture("nl-symlink");
        if let Err(e) = std::os::windows::fs::symlink_dir(&outside, root.join("symlink_dir")) {
            skip(&format!("cannot create a directory symlink here ({e})"));
            return;
        }
        assert!(!inside(&root, &root.join("symlink_dir/new.txt")), "new file behind a directory symlink");
        assert!(!inside(&root, &root.join("symlink_dir/x/new.txt")));
        assert!(inside(&root, &root.join("a").join("new.txt")), "control");
    }

    /// `..` written with mixed separators to a file that is not there yet climbs out all the same.
    #[test]
    #[cfg(windows)]
    fn a_new_file_through_mixed_separator_dotdot_is_outside() {
        let (_base, root, _outside) = link_fixture("nl-mixed");
        let r = root.display();
        for escape in [format!("{r}\\a/..\\..\\new.txt"), format!("{r}/a\\../..\\new.txt"), format!("{r}\\..\\new.txt")] {
            assert!(!inside(&root, Path::new(&escape)), "mixed separators, new file: {escape}");
        }
        assert!(inside(&root, Path::new(&format!("{r}\\a/..\\a\\new.txt"))), "control: the same mixture that stays inside");
    }

    /// `std::fs::canonicalize` returns `\\?\C:\...`; a path written that way must be judged like the
    /// plain spelling, on both sides: an escaping one is outside, an in-root one is inside.
    #[test]
    #[cfg(windows)]
    fn verbatim_paths_are_judged_like_plain_ones() {
        let base = scratch("verbatim");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("in.txt"), "x").unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        let verbatim = |p: &Path| PathBuf::from(format!(r"\\?\{}", p.display()));
        let (v_root, v_outside) = (verbatim(&root), verbatim(&outside));
        // outside, as an existing file and as a new one
        assert!(!inside(&root, &v_outside.join("secret.txt")), "verbatim, outside, existing");
        assert!(!inside(&root, &v_outside.join("new.txt")), "verbatim, outside, new");
        assert!(!inside(&root, &v_root.join("..").join("outside").join("new.txt")), "verbatim, `..` out of the root");
        assert!(!inside(&v_root, &outside.join("secret.txt")), "verbatim ROOT, plain outside path");
        // inside, existing and new, on either side
        assert!(inside(&root, &v_root.join("in.txt")), "verbatim, inside, existing");
        assert!(inside(&root, &v_root.join("new.txt")), "verbatim, inside, new");
        assert!(inside(&v_root, &root.join("in.txt")), "verbatim ROOT, plain inside path");
        assert!(inside(&v_root, &root.join("new.txt")), "verbatim ROOT, plain new inside path");
        assert!(inside(&v_root, &v_root.join("new.txt")));
    }

    /// A verbatim ROOT (a session's cwd can be one: a folder made by `canonicalize`) and paths under it
    /// written with `/`. Two shapes, judged by where they really open:
    /// - written whole (`\\?\C:\...\work\link/../x`, as the model may): std reads `link/../x` as ONE
    ///   name, so it was judged inside whatever `link` is. Windows cannot open that spelling at all, so
    ///   nothing leaked, but the answer was wrong; read as `\`, the junction and the `..` are seen.
    /// - joined (`cwd.join("link/../x")`, what `Session::resolve` does with a relative path): std folds
    ///   `..` lexically when it pushes onto a verbatim path, so it IS `work\x`, and `work\x` is what
    ///   opens. Inside, and the file opened is the root's own.
    #[test]
    #[cfg(windows)]
    fn a_verbatim_root_reads_slashes_as_separators() {
        let base = scratch("vroot");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();
        std::fs::write(root.join("real/in.txt"), "x").unwrap();
        junction(&root.join("link"), &outside);
        let v_root = PathBuf::from(format!(r"\\?\{}", root.display()));
        let whole = |tail: &str| PathBuf::from(format!(r"{}\{tail}", v_root.display()));
        for r in [&v_root, &root] {
            assert!(!inside(r, &whole("link/../stolen.txt")), "junction + .. under a verbatim root, root {}", r.display());
            assert!(!inside(r, &whole("link/secret.txt")), "behind a junction, root {}", r.display());
            assert!(!inside(r, &whole("link/new.txt")), "new file behind a junction, root {}", r.display());
            assert!(!inside(r, &whole("real/../../stolen.txt")), "dotdot out, root {}", r.display());
            // The controls, so the refusals above are the link and the `..`, not every `/`.
            assert!(inside(r, &whole("real/in.txt")), "inside, existing, root {}", r.display());
            assert!(inside(r, &whole("real/x/new.txt")), "inside, new, root {}", r.display());
            // Joined, `..` is folded before anything is judged or opened: the root's own `stolen.txt`.
            assert_eq!(v_root.join("link/../stolen.txt"), v_root.join("stolen.txt"), "std no longer folds a verbatim join: rethink");
            assert!(inside(r, &v_root.join("link/../stolen.txt")));
            assert!(!inside(r, &v_root.join("link/secret.txt")), "joined, behind a junction, root {}", r.display());
            assert!(!inside(r, &v_root.join("../stolen.txt")), "joined, dotdot out, root {}", r.display());
        }
        // What is judged is what opens: the `\` reading, which Windows can open where the `/` one fails.
        let opened = resolve_for_open(&whole("real/in.txt")).unwrap();
        assert_eq!(std::fs::read_to_string(&opened).unwrap(), "x", "{}", opened.display());
        assert!(std::fs::read(whole("real/in.txt")).is_err(), "Windows opened a verbatim path with `/`: the premise changed");
        // Only verbatim drive and share paths are rewritten.
        for unchanged in [r"C:/a/b", r"\\?\GLOBALROOT/x", r"\\.\pipe/x", r"a/b"] {
            assert_eq!(verbatim_separators(Path::new(unchanged)), Path::new(unchanged));
        }
        assert_eq!(verbatim_separators(Path::new(r"\\?\C:\a/b")), Path::new(r"\\?\C:\a\b"));
        assert_eq!(verbatim_separators(Path::new(r"\\?\UNC\srv\share\a/b")), Path::new(r"\\?\UNC\srv\share\a\b"));
    }

    /// A verbatim data dir: `ipc-token/../x` climbs through a protected name, which a `/` hid inside one
    /// component; `notes.txt` beside it stays writable.
    #[test]
    #[cfg(windows)]
    fn a_verbatim_data_dir_keeps_its_protected_names() {
        let base = scratch("vdata");
        let data = base.join("data");
        std::fs::create_dir_all(data.join("mesh")).unwrap();
        std::fs::write(data.join("ipc-token"), "t").unwrap();
        let v_data = PathBuf::from(format!(r"\\?\{}", data.display()));
        // Written whole, so the `/` reaches the check (a join would fold `..` first, see above).
        let whole = |tail: &str| PathBuf::from(format!(r"{}\{tail}", v_data.display()));
        for d in [&v_data, &data] {
            assert!(protected_path(d, &whole("ipc-token/../notes.txt")), "dotdot after a protected name, data {}", d.display());
            assert!(protected_path(d, &whole("ipc-token")), "data {}", d.display());
            assert!(protected_path(d, &whole("mesh/secrets.json")), "data {}", d.display());
            assert!(protected_path(d, &whole("agent/../web-token")), "data {}", d.display());
            assert!(!protected_path(d, &whole("notes.txt")), "control, data {}", d.display());
            assert!(!protected_path(d, &whole("agent/worktrees/a-1/db.sqlite")), "control, data {}", d.display());
        }
    }

    /// A UNC path names another machine's share: outside, whatever it is called, and judging it must
    /// not hang. `localhost` and a share that does not exist answer at once.
    #[test]
    #[cfg(windows)]
    fn a_unc_path_is_outside() {
        let base = scratch("unc");
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        let started = std::time::Instant::now();
        assert!(!inside(&root, Path::new(r"\\localhost\pb71_no_such_share\x.txt")));
        assert!(!inside(&root, Path::new(r"\\?\UNC\localhost\pb71_no_such_share\x.txt")));
        // The drive's own administrative share is the root's own place, spelled as UNC: it is not
        // judged inside (a different spelling is not trusted), so it asks first.
        let drive = base.display().to_string();
        let admin = format!(r"\\localhost\{}$\{}", &drive[..1], drive[3..].replace('/', "\\"));
        assert!(!inside(&root, &Path::new(&admin).join("work").join("x.txt")), "UNC to the root's own place: {admin}");
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "judging a UNC path took {:?}", started.elapsed());
    }


    // --- pb-20261111-71, found by the runner: a prefix must keep its drive and its share ----------

    /// A directory under the current directory, so it is on the current drive (what a root that is
    /// the session's working directory looks like), removed by the caller.
    #[cfg(windows)]
    fn root_on_the_current_drive(tag: &str) -> PathBuf {
        let root = std::env::current_dir().unwrap().join(format!("pb71-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("in.txt"), "x").unwrap();
        root
    }

    /// The bypass: a path on ANOTHER drive written `\\?\Y:\<the root's own tail>` was judged as
    /// `<current drive>:\<tail>`, i.e. inside the root. Both spellings of the other drive are outside.
    #[test]
    #[cfg(windows)]
    fn a_path_on_another_drive_is_outside_even_with_the_roots_own_tail() {
        let root = root_on_the_current_drive("drive");
        let root_text = root.display().to_string();
        let (own, tail) = root_text.split_at(2); // `D:` and `\a\b\...`
        let other = ('A'..='Z')
            .map(|l| l.to_string())
            .find(|l| !l.eq_ignore_ascii_case(&own[..1]) && Path::new(&format!("{l}:\\")).exists());
        let Some(other) = other else {
            let _ = std::fs::remove_dir_all(&root);
            skip("only one drive here, so there is no other drive to name");
            return;
        };
        for spelling in [format!(r"\\?\{other}:{tail}\in.txt"), format!(r"\\?\{other}:{tail}\new.txt"), format!("{other}:{tail}\\in.txt"), format!("{other}:{tail}\\new.txt")] {
            assert!(!inside(&root, Path::new(&spelling)), "another drive was judged inside the root: {spelling}");
        }
        // The controls: the same tail on the root's own drive, plain and verbatim, is inside.
        assert!(inside(&root, Path::new(&format!(r"\\?\{own}{tail}\in.txt"))), "verbatim, own drive, existing");
        assert!(inside(&root, Path::new(&format!(r"\\?\{own}{tail}\new.txt"))), "verbatim, own drive, new");
        assert!(inside(&root, &root.join("in.txt")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same for a UNC share: `\\server\share\<the root's own tail>` is another machine's file,
    /// not the root's, however the tail reads. `localhost` and a share that is not there answer at
    /// once; a guard keeps a slow lookup from hanging CI.
    #[test]
    #[cfg(windows)]
    fn a_unc_path_with_the_roots_own_tail_is_outside() {
        let root = root_on_the_current_drive("unc");
        let root_text = root.display().to_string();
        let tail = &root_text[2..];
        let admin = format!("{}$", &root_text[..1]);
        let started = std::time::Instant::now();
        for spelling in [
            // The bypass shape: the share is the root's own drive (`C$`), so dropping the UNC prefix
            // leaves exactly the root's tail on the current drive. Old `Step::Root` read these INSIDE.
            format!(r"\\localhost\{admin}{tail}\in.txt"),
            format!(r"\\localhost\{admin}{tail}\new.txt"),
            format!(r"\\?\UNC\localhost\{admin}{tail}\in.txt"),
            format!(r"\\localhost\pb71_no_such_share{tail}\in.txt"),
            format!(r"\\localhost\pb71_no_such_share{tail}\new.txt"),
            format!(r"\\?\UNC\localhost\pb71_no_such_share{tail}\in.txt"),
        ] {
            assert!(!inside(&root, Path::new(&spelling)), "a UNC path was judged inside the root: {spelling}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "judging UNC paths took {:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Verbatim paths turn Win32 normalization off: `..` is a literal name, so the OS cannot open
    /// anything through it. Judging a path that climbs out of the root with `..` outside is the
    /// safe answer, and the two must agree: classification OUTSIDE and the real open fails.
    #[test]
    #[cfg(windows)]
    fn a_verbatim_path_with_dotdot_is_outside_and_cannot_be_opened() {
        let base = scratch("vdotdot");
        let root = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();
        let v = |tail: &str| PathBuf::from(format!(r"\\?\{}\{tail}", root.display()));
        for escape in [v(r"..\outside\secret.txt"), v(r"a\..\..\stolen.txt"), v(r"..\stolen.txt")] {
            assert!(!inside(&root, &escape), "a verbatim `..` path was judged inside: {}", escape.display());
            assert!(std::fs::read(&escape).is_err(), "the OS reached outside through a verbatim `..`: {}", escape.display());
        }
        // One that stays under the root cannot be opened as written either, so it is not judged inside.
        for dots in [v(r"a\..\a\new.txt"), v(r"a\.\new.txt")] {
            assert!(!inside(&root, &dots), "{}", dots.display());
        }
        assert!(inside(&root, &v(r"a\new.txt")), "the control");
    }

    /// A link whose target cannot be judged literally is not followed, so what lies behind it is not inside.
    #[test]
    #[cfg(windows)]
    fn a_link_target_with_a_trailing_dot_is_not_inside() {
        let base = scratch("linkdot");
        let root = base.join("work");
        std::fs::create_dir_all(root.join("real")).unwrap();
        // Relative, so the link keeps the target as written.
        if let Err(e) = std::os::windows::fs::symlink_dir("real.", root.join("dotted")) {
            skip(&format!("cannot create a directory symlink here ({e})"));
            return;
        }
        std::os::windows::fs::symlink_dir("real", root.join("plain")).unwrap();
        assert!(!inside(&root, &root.join("dotted").join("new.txt")));
        assert!(inside(&root, &root.join("plain").join("new.txt")), "the control");
    }

    /// A drive without its root starts at that drive's current directory: not judged literally.
    #[test]
    #[cfg(windows)]
    fn a_drive_without_its_root_is_ambiguous() {
        for path in ["C:x", r"C:a\b.txt", "C:", "C:..", r"C:..\x"] {
            assert!(ambiguous_windows_path(Path::new(path)), "{path}");
        }
        for path in [r"C:\x", "C:/x", r"\\?\C:\x", r"\x", r"a\b.txt", r"\\srv\share\x", r"\\srv\share"] {
            assert!(!ambiguous_windows_path(Path::new(path)), "{path}");
        }
        let base = scratch("driverel");
        assert!(!inside(&std::env::current_dir().unwrap(), Path::new("C:new.txt")));
        assert!(protected_path(&base.join("data"), Path::new("C:new.txt")));
    }

    #[test]
    #[cfg(windows)]
    fn a_drive_relative_parent_and_a_share_fold() {
        let folded = normalize_windows_path(Path::new(r"C:..\x.txt")).into_owned();
        assert!(folded.is_absolute() && !folded.components().any(|c| c == Component::ParentDir), "{}", folded.display());
        assert_eq!(normalize_windows_path(Path::new(r"\\srv\share\a\..\b")), Path::new(r"\\srv\share\b"));
        assert_eq!(normalize_windows_path(Path::new(r"\\srv\share\..\..\b")), Path::new(r"\\srv\share\b"));
    }

    #[test]
    #[cfg(windows)]
    fn a_trailing_dot_on_a_parent_of_the_data_folder_is_protected() {
        let base = scratch("datadot");
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        assert!(protected_path(&data, Path::new(&format!(r"{}.\data\notes.txt", base.display()))));
        assert!(!protected_path(&data, &data.join("notes.txt")), "the control");
    }

    /// A junction outside the root that points into it: what lies behind it is in the root.
    #[test]
    #[cfg(windows)]
    fn a_junction_outside_the_root_that_points_in_is_inside() {
        let base = scratch("junctionin");
        let root = base.join("work");
        std::fs::create_dir_all(root.join("real")).unwrap();
        junction(&base.join("door"), &root.join("real"));
        assert!(inside(&root, &base.join("door").join("new.txt")));
        assert!(!inside(&root, &base.join("door2").join("new.txt")), "the control");
    }

    /// Names ending in a dot or space are outside the set of paths judged literally.
    #[test]
    #[cfg(windows)]
    fn trailing_dots_and_spaces_are_outside() {
        let base = scratch("trailing");
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();
        let r = root.display();
        for escape in [
            format!(r"{r}\evil. \..\..\stolen.txt"),
            format!(r"{r}\evil.\..\..\stolen.txt"),
            format!(r"{r}\evil.\..\..\newfile.txt"),
            format!(r"\\?\{r}\evil. \..\..\stolen.txt"),
            format!(r"\\?\{r}\evil.\..\..\newfile.txt"),
        ] {
            assert!(!inside(&root, Path::new(&escape)), "{escape}");
        }
        for new_file in [format!(r"{r}\new.txt."), format!(r"{r}\new.txt "), format!(r"\\?\{r}\new.txt."), format!(r"\\?\{r}\new.txt ")] {
            assert!(!inside(&root, Path::new(&new_file)), "{new_file}");
        }
    }

    /// The root is spelled by the filesystem in the canonical case; a path in another case (the
    /// volume is case-insensitive) is the same place, plain or verbatim, existing or new.
    #[test]
    #[cfg(windows)]
    fn another_case_than_the_roots_is_still_inside() {
        let base = scratch("mixedcase");
        let root = base.join("Work");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("In.txt"), "x").unwrap();
        let upper = root.display().to_string().to_uppercase();
        let lower = root.display().to_string().to_lowercase();
        for spelling in [
            format!(r"{upper}\IN.TXT"),
            format!(r"{lower}\in.txt"),
            format!(r"{upper}\NEW.TXT"),
            format!(r"\\?\{upper}\IN.TXT"),
            format!(r"\\?\{lower}\new.txt"),
        ] {
            assert!(inside(&root, Path::new(&spelling)), "another case was judged outside: {spelling}");
        }
        // and it still is not a license to leave: a sibling in any case is outside
        assert!(!inside(&root, Path::new(&format!(r"{upper}-EVIL\NEW.TXT"))));
        assert!(!inside(&root, Path::new(&format!(r"{upper}\..\OUTSIDE.TXT"))));
    }


    // --- pb-20261111-76: the security bar on prefixes, devices and other machines' shares ---------

    /// Prefixes compare by what they name. Pure (no filesystem), Windows only because only Windows
    /// parses a prefix.
    #[test]
    #[cfg(windows)]
    fn prefixes_compare_by_what_they_name() {
        let k = |s: &str| prefix_key(Path::new(s));
        assert_eq!(k(r"C:\x"), k(r"\\?\c:\y"), "a drive, plain or verbatim, any case");
        assert_ne!(k(r"C:\x"), k(r"D:\x"));
        assert_eq!(k(r"\\Server\Share\x"), k(r"\\?\UNC\server\SHARE\y"), "a share, plain or verbatim, any case");
        assert_ne!(k(r"\\server\share\x"), k(r"\\server\other\x"));
        assert_ne!(k(r"\\server\share\x"), k(r"\\other\share\x"));
        assert_ne!(k(r"\\server\share\x"), k(r"C:\x"));
        for namespace in [
            r"\\.\C:\x",
            r"\\.\pipe\x",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\y",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\x",
        ] {
            assert!(k(namespace).starts_with("other:"), "{namespace} -> {}", k(namespace));
            assert_ne!(k(namespace), k(r"C:\x"));
        }
        // May a walk go through it? A local drive, or the root's own share: nothing else.
        let allowed = |prefix: &str, own: &str| prefix_allowed(std::ffi::OsStr::new(prefix), own);
        assert!(allowed(r"C:", "disk:D"), "any local drive");
        assert!(allowed(r"\\?\D:", ""));
        assert!(allowed(r"\\SRV\SHARE", r"unc:srv\share"), "the root's own share");
        assert!(allowed(r"\\?\UNC\srv\share", r"unc:srv\share"), "the root's own share, verbatim");
        assert!(!allowed(r"\\srv\other", r"unc:srv\share"), "another share of the same server");
        assert!(!allowed(r"\\attacker\share", r"unc:srv\share"));
        assert!(!allowed(r"\\attacker\share", "disk:C"), "a UNC path when the root is on a drive");
        for namespace in [r"\\.\C:", r"\\.\pipe", r"\\?\GLOBALROOT", r"\\?\Volume{00000000-0000-0000-0000-000000000000}"] {
            assert!(!allowed(namespace, "disk:C"), "{namespace}");
            assert!(!allowed(namespace, "other:x"), "{namespace}");
        }
    }

    /// Device and volume namespaces are outside, and judging them opens none of them.
    #[test]
    #[cfg(windows)]
    fn device_and_volume_namespaces_are_outside() {
        let root = root_on_the_current_drive("devices");
        let root_text = root.display().to_string();
        let started = std::time::Instant::now();
        for spelling in [
            r"\\.\C:\Windows\System32\drivers\etc\hosts".to_owned(),
            r"\\.\pipe\pb71_no_such_pipe".to_owned(),
            r"\\.\PhysicalDrive0".to_owned(),
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\Windows".to_owned(),
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a\b".to_owned(),
            // the root's own file through the device namespace is not trusted either (it asks first)
            format!(r"\\.\{root_text}\in.txt"),
        ] {
            assert!(!inside(&root, Path::new(&spelling)), "a device or volume path was judged inside: {spelling}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "judging devices took {:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Another machine's share is denied BEFORE any filesystem call, so judging it never makes
    /// Windows connect to it (and send it the user's credentials): a non-routable server would take
    /// seconds to time out, so the answer must come back in under one.
    #[test]
    #[cfg(windows)]
    fn another_machines_share_is_denied_without_a_network_attempt() {
        let root = root_on_the_current_drive("network");
        let root_text = root.display().to_string();
        let tail = &root_text[2..];
        let started = std::time::Instant::now();
        for spelling in [
            r"\\192.0.2.1\share\x.txt".to_owned(),
            r"\\?\UNC\192.0.2.1\share\x.txt".to_owned(),
            format!(r"\\192.0.2.1\share{tail}\in.txt"),
            format!(r"\\192.0.2.1\c$\{}", &root_text[3..]),
        ] {
            assert!(!inside(&root, Path::new(&spelling)), "another machine's share was judged inside: {spelling}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "judging a UNC path took {:?}: a network attempt", started.elapsed());

        // The same through a link: a directory symlink in the root whose target is that share.
        match std::os::windows::fs::symlink_dir(r"\\192.0.2.1\share", root.join("to_share")) {
            Ok(()) => {
                let started = std::time::Instant::now();
                assert!(!inside(&root, &root.join("to_share").join("x.txt")), "a link to another machine's share was judged inside");
                assert!(!inside(&root, &root.join("to_share")));
                assert!(started.elapsed() < std::time::Duration::from_secs(1), "following a link to a UNC share took {:?}", started.elapsed());
            }
            Err(e) => skip(&format!("cannot create a directory symlink here ({e})")),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A link whose target is another machine's share is refused like the share written out, from the
    /// link's own text, before anything is opened through it; a link that stays on the machine is not.
    #[test]
    #[cfg(windows)]
    fn a_link_to_another_machines_share_is_a_foreign_target() {
        let root = root_on_the_current_drive("link-target");
        std::fs::create_dir_all(root.join("src")).unwrap();
        if let Err(e) = std::os::windows::fs::symlink_dir(r"\\192.0.2.1\share", root.join("to_share")) {
            skip(&format!("cannot create a directory symlink here ({e})"));
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::os::windows::fs::symlink_dir(root.join("to_share"), root.join("hop")).unwrap();
        std::os::windows::fs::symlink_dir(root.join("src"), root.join("local")).unwrap();
        let started = std::time::Instant::now();
        for p in [root.join("to_share"), root.join("to_share").join("x.txt"), root.join("hop"), root.join("hop").join("a").join("b.txt")] {
            assert!(foreign_target(&root, &p), "a link to another machine's share was not refused: {}", p.display());
        }
        assert!(foreign_target(&root, Path::new("to_share")), "the relative spelling");
        for p in [root.join("local"), root.join("local").join("a.txt"), root.join("src").join("a.txt"), root.join("new.txt")] {
            assert!(!foreign_target(&root, &p), "a path that stays on this machine was refused: {}", p.display());
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "judging links took {:?}: a network attempt", started.elapsed());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A path written as another machine's share is refused from its text alone: the walk asks the
    /// filesystem NOTHING about it (asking is the connection). A link is judged from the target the
    /// reader reports, and nothing behind the first foreign link is asked about.
    #[test]
    #[cfg(windows)]
    fn the_link_walk_asks_the_filesystem_nothing_about_a_foreign_path() {
        use std::cell::RefCell;
        struct Spy {
            asked: RefCell<Vec<PathBuf>>,
            links: Vec<(PathBuf, PathBuf)>,
        }
        impl LinkReader for Spy {
            fn link_target(&self, p: &Path) -> Option<PathBuf> {
                self.asked.borrow_mut().push(p.to_path_buf());
                self.links.iter().find(|(l, _)| l == p).map(|(_, t)| t.clone())
            }
        }
        let cwd = Path::new(r"C:\Users\x\proj");
        let none = Spy { asked: RefCell::new(Vec::new()), links: Vec::new() };
        for foreign in [r"\\192.0.2.1\s\a.png", r"\\?\UNC\192.0.2.1\s\a.png", r"\\.\pipe\x", "//192.0.2.1/s/a.png", r"\??\UNC\192.0.2.1\s\a.png"] {
            assert!(foreign_target_with(cwd, Path::new(foreign), &none), "{foreign}");
        }
        assert!(none.asked.borrow().is_empty(), "the filesystem was asked about a foreign path: {:?}", none.asked.borrow());
        // Through a link: judged from where the reader says it points; nothing behind it is asked about.
        let link = PathBuf::from(r"C:\Users\x\proj\to_share");
        let spy = Spy { asked: RefCell::new(Vec::new()), links: vec![(link.clone(), PathBuf::from(r"\\192.0.2.1\s"))] };
        assert!(foreign_target_with(cwd, &link.join("deep").join("a.png"), &spy));
        let asked = spy.asked.borrow();
        assert_eq!(asked.last().unwrap(), &link, "{asked:?}");
        assert!(!asked.iter().any(|p| p.ends_with("deep")), "{asked:?}");
        // A link that stays on this machine is not refused.
        let here = PathBuf::from(r"C:\Users\x\proj\here");
        let local = Spy { asked: RefCell::new(Vec::new()), links: vec![(here.clone(), PathBuf::from(r"C:\Users\x\other"))] };
        assert!(!foreign_target_with(cwd, &here.join("a.png"), &local));
    }

    /// The safety of the `\\?\UNC\h\s` and `%5C%5C` spellings of a picture source must not rest on what
    /// `local_path` happens to do to them (it ends the path at `?` and decodes percent escapes): fed
    /// STRAIGHT to the walk, in the forms they have after decoding and in the verbatim and NT forms, every
    /// one is refused and the filesystem is asked nothing, so a later change to `local_path` cannot
    /// silently reopen them.
    #[test]
    #[cfg(windows)]
    fn the_verbatim_and_decoded_share_spellings_are_refused_at_the_walk_without_a_single_ask() {
        use std::cell::Cell;
        struct Spy(Cell<usize>);
        impl LinkReader for Spy {
            fn link_target(&self, _: &Path) -> Option<PathBuf> {
                self.0.set(self.0.get() + 1);
                None
            }
        }
        let cwd = Path::new(r"C:\Users\x\proj");
        let spy = Spy(Cell::new(0));
        for spelling in [
            r"\\?\UNC\192.0.2.1\s\a.png",
            r"\??\UNC\192.0.2.1\s\a.png",
            r"\\192.0.2.1\s\a.png",
            r"/\\192.0.2.1\s\a.png",
            r"\\\192.0.2.1\s\a.png",
            "//192.0.2.1/s/a.png",
        ] {
            assert!(foreign_target_with(cwd, Path::new(spelling), &spy), "{spelling}");
        }
        assert_eq!(spy.0.get(), 0, "the filesystem was asked about a share-spelled path");
    }

    /// A chain of links longer than the hop limit is REFUSED, never let through to be followed by the
    /// filesystem, and so is a pair of links that point at each other. The chains end on this machine,
    /// so it is the limit, not a share, that refuses them.
    #[test]
    #[cfg(windows)]
    fn a_chain_of_links_past_the_hop_limit_and_a_cycle_are_refused() {
        let root = root_on_the_current_drive("link-hops");
        std::fs::create_dir_all(root.join("end")).unwrap();
        let chain = |n: usize| {
            // l1 -> l2 -> ... -> l<n> -> end
            for i in 1..=n {
                let target = if i == n { root.join("end") } else { root.join(format!("c{n}_l{}", i + 1)) };
                std::os::windows::fs::symlink_dir(target, root.join(format!("c{n}_l{i}"))).unwrap();
            }
            root.join(format!("c{n}_l1")).join("x.txt")
        };
        if let Err(e) = std::os::windows::fs::symlink_dir(root.join("end"), root.join("probe")) {
            skip(&format!("cannot create a directory symlink here ({e})"));
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let at_the_limit = chain(LINK_HOPS);
        assert!(!foreign_target(&root, &at_the_limit), "{LINK_HOPS} links on this machine are within the limit");
        let past_the_limit = chain(LINK_HOPS + 1);
        assert!(foreign_target(&root, &past_the_limit), "{} links were not refused", LINK_HOPS + 1);
        // Two links that point at each other.
        std::os::windows::fs::symlink_dir(root.join("cycle_b"), root.join("cycle_a")).unwrap();
        std::os::windows::fs::symlink_dir(root.join("cycle_a"), root.join("cycle_b")).unwrap();
        assert!(foreign_target(&root, &root.join("cycle_a").join("x.txt")), "a cycle of links was not refused");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Links that point at each other are not followed forever and not left for the canonicalization
    /// to follow: the path is not judged inside.
    #[test]
    #[cfg(unix)]
    fn links_that_point_at_each_other_are_not_inside() {
        let base = scratch("loop");
        let root = base.join("work");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("a")).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("b")).unwrap();
        assert!(!inside(&root, &root.join("a/x.txt")));
        assert!(inside(&root, &root.join("ok.txt")), "the control");
    }


    /// The URL reader: `smb:` anything, `file:` with a host other than empty or `localhost`, `file:////host`;
    /// case and backslashes do not matter. Runs everywhere (it only reads text); `foreign_location` uses it
    /// on Windows only.
    #[test]
    fn network_urls_are_told_from_local_ones() {
        for url in [
            "smb://203.0.113.1/share",
            "SMB://203.0.113.1/share",
            "Smb://example.test/share/a.png",
            "smb:",
            "file://203.0.113.1/share/a.png",
            "FILE://Example.Test/share",
            "file://example.test:445/share",
            "file:////203.0.113.1/share/a.png",
            r"file://\\203.0.113.1\share",
        ] {
            assert!(is_network_url(url), "not caught: {url}");
        }
        for local in [
            "file:///x",
            "file:///C:/x",
            "file://localhost/x",
            "FILE://LOCALHOST/C:/x",
            "file:/x",
            "a/b.txt",
            "smbfile.txt",
            "dir/smb://x",
        ] {
            assert!(!is_network_url(local), "wrongly caught: {local}");
        }
    }

    /// On Windows a network URL is foreign like a UNC path; off Windows `foreign_location` is unchanged.
    #[test]
    fn foreign_location_knows_network_urls_on_windows_only() {
        let cwd = Path::new("/w/proj");
        for url in ["smb://203.0.113.1/share", "file://example.test/share/a.png", "file:////203.0.113.1/share/a.png"] {
            assert_eq!(foreign_location(cwd, Path::new(url)), cfg!(windows), "{url}");
        }
        for local in ["file:///x", "file://localhost/x", "file:///C:/x"] {
            assert!(!foreign_location(cwd, Path::new(local)), "wrongly caught: {local}");
        }
    }

    /// `foreign_location` reads only the text of a path, whatever the separators.
    #[test]
    #[cfg(windows)]
    fn foreign_location_is_lexical_and_catches_every_spelling() {
        let cwd = Path::new(r"C:\Users\x\proj");
        let foreign = |s: &str| foreign_location(cwd, Path::new(s));
        for spelling in [
            r"\\203.0.113.1\s\x",
            "//203.0.113.1/s/x",
            r"\\?\UNC\203.0.113.1\s\x",
            r"\\localhost\C$\Users\x\proj\a.txt",
            r"\\.\C:\x",
            r"\\.\pipe\x",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\x",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\x",
        ] {
            assert!(foreign(spelling), "not caught: {spelling}");
        }
        for local in [r"C:\Users\x\proj\a.txt", r"D:\other", r"\\?\C:\Users\x\proj\a.txt", r"a\b.txt", "a/b.txt", r"..\x"] {
            assert!(!foreign(local), "wrongly caught: {local}");
        }
        // A root that is itself on a share: that share is its own, any other is foreign.
        let unc_cwd = Path::new(r"\\srv\share\proj");
        assert!(!foreign_location(unc_cwd, Path::new(r"\\SRV\share\proj\x")));
        assert!(!foreign_location(unc_cwd, Path::new(r"\\?\UNC\srv\SHARE\proj\x")));
        assert!(foreign_location(unc_cwd, Path::new(r"\\srv\other\x")));
        assert!(foreign_location(unc_cwd, Path::new(r"\\attacker\share\proj\x")));
    }


    /// Windows reads a leading pair of ANY slash mix as UNC, and a leading `\??\` as the NT object
    /// namespace: each spelling is caught, and `localhost`, `127.0.0.1` and the machine's own name
    /// are foreign like any other host.
    #[test]
    #[cfg(windows)]
    fn every_windows_unc_spelling_is_caught() {
        let cwd = Path::new(r"C:\Users\x\proj");
        let own_name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "THIS-MACHINE".into());
        let mut spellings: Vec<String> = [
            r"\\203.0.113.1\s\x",
            "//203.0.113.1/s/x",
            r"\/203.0.113.1/s/x",
            r"/\203.0.113.1\s\x",
            r"\\203.0.113.1/s\x",
            r"\\?\UNC\203.0.113.1\s\x",
            r"\\.\UNC\203.0.113.1\s\x",
            r"\??\UNC\203.0.113.1\s\x",
            r"\??\C:\Users\x\proj\a.txt",
            r"\\203.0.113.1",
            r"\\203.0.113.1\s",
            r"\\localhost\C$\Users\x\proj\a.txt",
            "//localhost/C$/Users/x/proj/a.txt",
            r"\\127.0.0.1\C$\Users\x\proj\a.txt",
            r"\\[::1]\C$\x",
            r"\\.\C:\Users\x\proj\a.txt",
            r"\\.\pipe\x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        spellings.push(format!(r"\\{own_name}\C$\Users\x\proj\a.txt"));
        spellings.push(format!("//{own_name}/C$/Users/x/proj/a.txt"));
        for s in &spellings {
            assert!(foreign_location(cwd, Path::new(s)), "not caught: {s}");
        }
        // What stays local: plain and verbatim drives in either slash, relative paths.
        for local in [r"C:\x", "C:/x/y", r"\\?\C:\x", r"\\?\c:\x\y", r"d:\a\b", "a/b", r"a\b", r"\x"] {
            assert!(!foreign_location(cwd, Path::new(local)), "wrongly caught: {local}");
        }
    }

    /// A data folder with databases and a transcript, and a project beside it.
    fn data_fixture(name: &str) -> (crate::test_dir::TestDir, PathBuf, PathBuf) {
        let base = crate::test_dir::TestDir::new(name);
        let (data, proj) = (base.join("data"), base.join("proj"));
        std::fs::create_dir_all(data.join("agent/sessions")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        for f in ["patchbay.sqlite", "patchbay.sqlite-wal", "patchbay.sqlite-shm", "db.sqlite", "teams.db", "teams.db-journal", "agent/sessions/s.jsonl", "shares.json"] {
            std::fs::write(data.join(f), "x").unwrap();
        }
        std::fs::write(proj.join("patchbay.sqlite"), "x").unwrap();
        (base, data, proj)
    }

    #[test]
    fn live_databases_are_known_by_name_and_nothing_else_is() {
        let (_base, data, proj) = data_fixture("live-name");
        let live = LiveDatabases::new(&data);
        for f in ["patchbay.sqlite", "patchbay.sqlite-wal", "patchbay.sqlite-shm", "db.sqlite", "teams.db", "teams.db-journal", "agent/../patchbay.sqlite-shm"] {
            assert!(live.holds(&data.join(f)), "{f}");
        }
        // One that SQLite made after the folder was listed.
        std::fs::write(data.join("teams.db-shm"), "x").unwrap();
        assert!(live.holds(&data.join("teams.db-shm")));
        for f in ["agent/sessions/s.jsonl", "shares.json", "missing.txt"] {
            assert!(!live.holds(&data.join(f)), "{f}");
        }
        assert!(!live.holds(&proj.join("patchbay.sqlite")), "a project's own file of that name");
    }

    #[test]
    #[cfg(unix)]
    fn live_databases_are_known_through_links() {
        let (base, data, proj) = data_fixture("live-link");
        std::os::unix::fs::symlink(data.join("patchbay.sqlite-shm"), proj.join("soft.txt")).unwrap();
        std::os::unix::fs::symlink(&data, proj.join("folder")).unwrap();
        std::fs::hard_link(data.join("patchbay.sqlite-shm"), proj.join("hard.txt")).unwrap();
        std::os::unix::fs::symlink(data.join("agent/sessions/s.jsonl"), proj.join("transcript")).unwrap();
        let live = LiveDatabases::new(&data);
        for f in ["soft.txt", "hard.txt", "folder/teams.db", "folder/patchbay.sqlite-wal"] {
            assert!(live.holds(&proj.join(f)), "{f}");
        }
        assert!(!live.holds(&proj.join("transcript")));
        // A data folder reached through a link, and a database that is itself a link: SQLite keeps `-shm`
        // beside the real file.
        assert!(LiveDatabases::new(&proj.join("folder")).holds(&data.join("db.sqlite")));
        let real = base.join("real.db");
        std::fs::write(&real, "x").unwrap();
        std::fs::write(base.join("real.db-shm"), "x").unwrap();
        std::fs::remove_file(data.join("db.sqlite")).unwrap();
        std::os::unix::fs::symlink(&real, data.join("db.sqlite")).unwrap();
        let live = LiveDatabases::new(&data);
        assert!(live.holds(&real) && live.holds(&base.join("real.db-shm")));
    }

    #[test]
    #[cfg(unix)]
    fn live_databases_are_known_in_a_folder_that_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;
        let (_base, data, proj) = data_fixture("live-unlistable");
        std::os::unix::fs::symlink(data.join("patchbay.sqlite-shm"), proj.join("soft.txt")).unwrap();
        std::fs::hard_link(data.join("patchbay.sqlite-shm"), proj.join("hard.txt")).unwrap();
        let before = std::fs::metadata(&data).unwrap().permissions();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o311)).unwrap();
        let listable = std::fs::read_dir(&data).is_ok();
        let held = ["soft.txt", "hard.txt"].map(|f| live_database_refusal(&data, &proj.join(f)).is_some());
        // Before any assertion, so the folder can be removed when one fails.
        std::fs::set_permissions(&data, before).unwrap();
        if listable {
            eprintln!("skipped: this user can list a folder of mode 0311 (root)");
            return;
        }
        assert_eq!(held, [true, true], "symlink, hard link");
    }
}
