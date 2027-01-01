//! Saved "always allow" rules that answer ACP permission requests without asking.
//! Rules match on the standard ACP tool call (`kind`, `rawInput`), so they work with any agent.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::db::PermissionRule;

/// The shell command a tool call runs, if it has one.
pub fn command_of(tool_call: &Value) -> Option<String> {
    let raw = &tool_call["rawInput"];
    for key in ["command", "cmd"] {
        match &raw[key] {
            Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
            Value::Array(parts) => {
                let words: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                if !words.is_empty() {
                    return Some(words.join(" "));
                }
            }
            _ => {}
        }
    }
    None
}

/// Commands that chain, substitute or redirect can't be judged by their prefix.
fn is_compound(cmd: &str) -> bool {
    cmd.contains(['\n', ';', '&', '|', '`', '>', '<']) || cmd.contains("$(")
}

fn rule_matches(rule: &PermissionRule, cwd: &str, kind: &str, command: Option<&str>) -> bool {
    if rule.cwd != "*" && rule.cwd != cwd {
        return false;
    }
    if rule.tool_kind != kind {
        return false;
    }
    if rule.pattern.is_empty() {
        return kind != "execute" || command.is_some_and(|c| !is_compound(c));
    }
    let Some(cmd) = command else { return false };
    !is_compound(cmd) && (cmd == rule.pattern || cmd.starts_with(&format!("{} ", rule.pattern)))
}

/// The rule that pre-approves this call in `cwd`, if any.
pub fn find<'a>(rules: &'a [PermissionRule], cwd: &str, tool_call: &Value) -> Option<&'a PermissionRule> {
    let kind = tool_call["kind"].as_str()?;
    let command = command_of(tool_call);
    rules.iter().find(|r| rule_matches(r, cwd, kind, command.as_deref()))
}

/// The option to pick when a rule or the session's mode approves. Only ever "allow once":
/// "allow always" can widen the agent's own mode (Claude's plan options) or write rules into
/// the user's settings (Claude, Cursor). Without one, the user is asked.
pub fn allow_option(options: &Value) -> Option<String> {
    options
        .as_array()?
        .iter()
        .find(|o| o["kind"] == "allow_once")
        .and_then(|o| o["optionId"].as_str().map(str::to_owned))
}

pub fn describe(rule: &PermissionRule) -> String {
    let what = if rule.pattern.is_empty() {
        format!("all {} calls", rule.tool_kind)
    } else {
        format!("`{}`", rule.pattern)
    };
    let place = if rule.cwd == "*" { "everywhere".to_owned() } else { "in this folder".to_owned() };
    format!("Auto-approved: {what} {place}")
}

/// What a permission request asks for, judged from the standard ACP tool call and options.
/// See docs/design/approval-modes.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A choice for the user (approve a plan, answer a question), not a safety prompt.
    Decision,
    /// Reading or searching inside the project.
    Read,
    /// Editing or moving files inside the project.
    ProjectEdit,
    /// Deleting files inside the project.
    Delete,
    Shell,
    Network,
    /// A path outside the project, or a protected one inside it. Also a read or search whose paths
    /// can't be read.
    Outside,
    /// Anything else: MCP tools, unknown kinds, edits that name no file or a path that can't be read, moves
    /// that name one end.
    Unknown,
}

impl Class {
    fn noun(self) -> &'static str {
        match self {
            Class::Decision => "a decision",
            Class::Read => "reading in the project",
            Class::ProjectEdit => "an edit in the project",
            Class::Delete => "a deletion in the project",
            Class::Shell => "a shell command",
            Class::Network => "network access",
            Class::Outside => "something outside the project",
            Class::Unknown => "a tool call",
        }
    }
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "auto" => "Auto edits",
        "always-approve" => "Approve all",
        _ => "Ask first",
    }
}

/// Whether the session's mode answers this class of request without asking.
pub fn mode_allows(mode: &str, class: Class) -> bool {
    match mode {
        "auto" => matches!(class, Class::Read | Class::ProjectEdit),
        "always-approve" => class != Class::Decision,
        _ => false,
    }
}

/// Whether these path components name agent config; `config.toml` counts only at the project root.
pub(crate) fn agent_config_path(comps: &[&str]) -> bool {
    #[cfg(windows)]
    if comps.iter().any(|c| patchbay_agent::ambiguous_windows_name(c)) {
        return true;
    }
    comps.iter().any(|c| patchbay_agent::AGENT_CONFIG.iter().any(|d| same_component(c, d)))
        || (comps.len() == 1 && same_component(comps[0], "config.toml"))
}

/// Inside the project, but git internals, the agents' own config and secrets still ask.
fn protected(rel: &Path) -> bool {
    // A name that is not valid text cannot be compared, so it asks.
    let Some(comps) = rel.iter().map(|c| c.to_str()).collect::<Option<Vec<_>>>() else { return true };
    if agent_config_path(&comps) {
        return true;
    }
    comps.last().is_some_and(|name| {
        let folded = patchbay_agent::fold_name(name);
        // The exemption is for the plain spelling only.
        (folded == ".env" || folded.starts_with(".env.")) && !name.eq_ignore_ascii_case(".env.example")
    })
}

fn same_component(actual: &str, expected: &str) -> bool {
    patchbay_agent::same_name(actual, expected)
}

/// Hard floor for the native team worker, before saved rules or approval mode can answer.
/// Team-tool nonce matches are checked by the caller first and remain the sole exemption.
pub fn native_worker_must_ask(tool_call: &Value, options: &Value, cwd: &str) -> bool {
    match classify(tool_call, options, cwd) {
        Class::Decision => false,
        Class::Shell | Class::Network | Class::Outside | Class::Unknown => true,
        Class::Read | Class::ProjectEdit | Class::Delete => false,
    }
}

/// `p` made absolute against `root`, links and `..` left as written.
fn absolute(root: &Path, p: &str) -> PathBuf {
    let p = p.strip_prefix("file://").unwrap_or(p);
    let p = patchbay_agent::normalize_windows_path(Path::new(p));
    let joined = if p.is_absolute() { p.into_owned() } else { root.join(p) };
    patchbay_agent::normalize_windows_path(&joined).into_owned()
}

/// `p` made absolute against `base`, with `..` removed as text and links left as written.
fn as_text(base: &Path, p: &str) -> PathBuf {
    use std::path::Component;
    let mut written = PathBuf::new();
    for c in absolute(base, p).components() {
        match c {
            Component::ParentDir => {
                written.pop();
            }
            Component::CurDir => {}
            c => written.push(c),
        }
    }
    written
}

/// `written` (from [`as_text`]) relative to the project at `root` (canonical). The project may itself
/// be reached through a link, so it is the outermost folder on the way that resolves to `root`. `None`
/// when the path does not go through the project.
fn written_in(root: &Path, written: &Path) -> Option<PathBuf> {
    let ancestors: Vec<&Path> = written.ancestors().collect();
    let project = ancestors.into_iter().rev().find(|a| a.canonicalize().is_ok_and(|real| real == root))?;
    written.strip_prefix(project).ok().map(Path::to_path_buf)
}

/// `p` made absolute against `root`, with symlinks resolved. A path that doesn't exist yet
/// resolves through its nearest existing ancestor.
fn resolve(root: &Path, p: &str) -> Option<PathBuf> {
    resolve_with(root, p, &|q: &Path| q.canonicalize())
}

/// [`resolve`] with the canonicalizer given, so a test can make it fail the way Windows does.
fn resolve_with(root: &Path, p: &str, canon: &dyn Fn(&Path) -> std::io::Result<PathBuf>) -> Option<PathBuf> {
    resolve_absolute(root, &absolute(root, p), true, canon)
}

/// [`resolve_with`] for a path that is absolute already. With `follow` off, what comes after a `..` that
/// is followed by hand is not looked up again, except for a link to the project folder itself. The folder
/// that holds the link has to be named without links.
fn resolve_absolute(root: &Path, joined: &Path, follow: bool, canon: &dyn Fn(&Path) -> std::io::Result<PathBuf>) -> Option<PathBuf> {
    use std::path::Component;
    let is_link = |q: &Path| std::fs::symlink_metadata(q).is_ok_and(|m| m.file_type().is_symlink());
    // A link to the project folder, in a folder that is itself reached without links.
    let leads_in = |q: &Path, there: &Path| there == root && is_link(q) && q.parent().is_some_and(|dir| canon(dir).is_ok_and(|real| real == dir));
    // Only "not there" may be followed by hand. Any other failure (Windows' "untrusted mount point" 448
    // on a link to a share is one) is NOT a reason to re-add the rest and call the path inside the
    // project: it cannot be judged. Nor can a link whose target is missing.
    let missing = |q: &Path, e: &std::io::Error| {
        matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) && !is_link(q)
    };
    let comps: Vec<Component> = joined.components().collect();
    // The longest prefix that exists resolves on disk, symlinks and `..` included; the rest
    // can only be followed by hand.
    for i in (1..=comps.len()).rev() {
        let prefix = comps[..i].iter().collect::<PathBuf>();
        let mut real = match canon(&prefix) {
            Ok(real) => real,
            Err(e) if missing(&prefix, &e) => continue,
            Err(_) => return None,
        };
        let mut stepped_up = false;
        for c in &comps[i..] {
            match c {
                Component::ParentDir => {
                    real.pop();
                    stepped_up = true;
                }
                Component::CurDir => {}
                c => {
                    real.push(c);
                    // After a `..` this can be a place that exists again, a link included.
                    if stepped_up && (follow || !real.starts_with(root)) {
                        if patchbay_agent::foreign_target(root, &real) {
                            return None;
                        }
                        match canon(&real) {
                            Ok(there) if follow || leads_in(&real, &there) => real = there,
                            Ok(_) => {}
                            Err(e) if missing(&real, &e) => {}
                            Err(_) => return None,
                        }
                    }
                }
            }
        }
        return Some(real);
    }
    None
}

/// The paths a tool call names.
#[derive(Default)]
struct Paths {
    /// The files or folders the call works on, in fields that don't say which end of a move they are.
    others: Vec<String>,
    /// Those in fields for where a move starts, and for where it ends.
    sources: Vec<String>,
    targets: Vec<String>,
    /// Fields that usually hold a path for this kind of call but don't say which file it works on:
    /// they are judged too, but never stand in for a named one.
    hinted: Vec<String>,
    /// A field that should hold a path holds something else.
    unreadable: bool,
    /// Some entries of `paths` say where they go and others don't, and nothing else does.
    uneven: bool,
    /// A field that says which file the call works on has one (see [`NAMING_FIELDS`]).
    names_file: bool,
}

impl Paths {
    fn named(&self) -> impl Iterator<Item = &String> {
        self.others.iter().chain(&self.sources).chain(&self.targets)
    }
}

/// Every field [`paths_of`] may read in `rawInput` and in the objects inside its lists.
const PATH_FIELDS: &[&str] = &[
    "path", "file_path", "filePath", "target_file", "notebook_path", "absolute_path", "source", "old_path", "oldPath", "from",
    "destination", "new_path", "newPath", "to", "target", "dest", "directory", "uri", "file", "move_path", "movePath",
];
/// The fields at the top of `rawInput` that say which file a call works on, as `locations` and the texts
/// in `paths` do. The others are judged too, but a call that has nothing else names no file.
const NAMING_FIELDS: &[&str] = &[
    "path", "file_path", "filePath", "target_file", "notebook_path", "source", "destination", "old_path", "new_path",
];
/// The path of a diff in `content`.
const DIFF: &str = "diff";
/// Not a field: a part of a file change that should name a file and doesn't.
const UNNAMED: &str = "unnamed";

/// The list a field was found in, where that decides how it is read.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum List {
    None,
    Files,
    Changes,
}

/// One field of a tool call that can name a path.
#[derive(Clone, Copy)]
struct Field<'a> {
    list: List,
    key: &'static str,
    /// The entry of `paths` it is in, 0 for none.
    entry: usize,
    /// `None` when it holds something that can't be read as a path.
    text: Option<&'a str>,
    /// It says which file the call works on.
    names: bool,
}

enum Place {
    Other,
    Source,
    Target,
    Hint,
}

/// What a field says about a call of this kind. `None` when it is not read for one.
fn place_of(kind: &str, list: List, key: &str) -> Option<Place> {
    let change = matches!(kind, "edit" | "move" | "delete");
    let file = change || matches!(kind, "read" | "search");
    let place = match key {
        "path" | "file_path" | "filePath" | "target_file" | "notebook_path" => Place::Other,
        "absolute_path" | DIFF if file => Place::Other,
        "source" | "old_path" => Place::Source,
        "oldPath" if file => Place::Source,
        "destination" | "new_path" => Place::Target,
        "newPath" if file => Place::Target,
        // Elsewhere these can be a range, a text to replace or a search target.
        "from" if kind == "move" => Place::Source,
        "to" | "target" | "dest" if kind == "move" => Place::Target,
        "target" if change => Place::Hint,
        "directory" | "dest" | "uri" | "file" if file => Place::Hint,
        "move_path" | "movePath" | UNNAMED if change || file && list == List::Files => Place::Hint,
        _ => return None,
    };
    match list {
        List::None => Some(place),
        List::Files => file.then_some(Place::Hint),
        List::Changes => change.then_some(Place::Hint),
    }
}

/// Goes through the fields of a tool call that can name a path, whatever its kind.
struct Fields<'a> {
    found: Vec<Field<'a>>,
    entries: usize,
}

impl<'a> Fields<'a> {
    fn of(tool_call: &'a Value) -> Vec<Field<'a>> {
        let mut fields = Self { found: Vec::new(), entries: 0 };
        match &tool_call["locations"] {
            Value::Null => {}
            Value::Array(locations) => {
                for l in locations {
                    fields.named(List::None, "path", 0, &l["path"], true);
                }
            }
            _ => fields.unreadable(List::None, "path"),
        }
        match &tool_call["content"] {
            Value::Null => {}
            Value::Array(content) => {
                for c in content {
                    match c["type"].as_str() {
                        Some("diff") => fields.named(List::None, DIFF, 0, &c["path"], false),
                        Some(_) => {}
                        None => fields.unreadable(List::None, UNNAMED),
                    }
                }
            }
            _ => fields.unreadable(List::None, UNNAMED),
        }
        match &tool_call["rawInput"] {
            Value::Null => {}
            raw @ Value::Object(_) => {
                fields.object(raw, List::None, 0);
            }
            _ => fields.unreadable(List::None, "path"),
        }
        fields.found
    }

    fn push(&mut self, list: List, key: &'static str, entry: usize, text: Option<&'a str>, names: bool) {
        self.found.push(Field { list, key, entry, text, names });
    }

    fn unreadable(&mut self, list: List, key: &'static str) {
        self.push(list, key, 0, None, false);
    }

    /// The path an entry of a list has to have.
    fn named(&mut self, list: List, key: &'static str, entry: usize, value: &'a Value, names: bool) {
        match value.as_str() {
            Some("") => self.unreadable(list, UNNAMED),
            text => self.push(list, key, entry, text, names),
        }
    }

    /// The fields of `rawInput` or of an object in one of its lists. Returns whether there were any.
    fn object(&mut self, of: &'a Value, list: List, entry: usize) -> bool {
        let before = self.found.len();
        let top = list == List::None && entry == 0;
        for key in PATH_FIELDS {
            match &of[*key] {
                Value::Null => {}
                Value::String(s) if s.is_empty() => {}
                value => self.push(list, key, entry, value.as_str(), top && NAMING_FIELDS.contains(key)),
            }
        }
        self.list(&of["paths"], list, top);
        self.list(&of["files"], if list == List::None { List::Files } else { list }, false);
        match &of["changes"] {
            Value::Null => {}
            Value::Array(changes) => {
                for change in changes {
                    if !self.change(change) {
                        self.unreadable(List::Changes, UNNAMED);
                    }
                }
            }
            Value::Object(changes) => {
                for (path, change) in changes {
                    match path.as_str() {
                        "" => self.unreadable(List::Changes, UNNAMED),
                        path => self.push(List::Changes, "path", 0, Some(path), false),
                    }
                    self.change(change);
                }
            }
            _ => self.unreadable(List::Changes, "path"),
        }
        self.found.len() > before
    }

    /// `paths` or `files`: texts, or objects with the usual fields. `names` is for the texts.
    fn list(&mut self, value: &'a Value, list: List, names: bool) {
        match value {
            Value::Null => {}
            Value::Array(entries) => {
                for value in entries {
                    self.entries += 1;
                    if !value.is_object() {
                        self.named(list, "path", self.entries, value, names);
                    } else if !self.object(value, list, self.entries) {
                        self.unreadable(list, UNNAMED);
                    }
                }
            }
            _ => self.unreadable(list, "path"),
        }
    }

    /// One change. Codex has where a file moves to beside its diff, or one object further in.
    fn change(&mut self, change: &'a Value) -> bool {
        let Some(parts) = change.as_object() else {
            self.unreadable(List::Changes, "path");
            return true;
        };
        let mut any = self.object(change, List::Changes, 0);
        for part in parts.values().filter(|p| p.is_object()) {
            any |= self.object(part, List::Changes, 0);
        }
        any
    }
}

/// The paths a `uri` can mean: the text as it is and the file it opens. `None` when it opens none.
fn uri_paths(uri: &str) -> Option<Vec<String>> {
    match url::Url::parse(uri) {
        // A plain path, on Windows with its drive.
        Err(url::ParseError::RelativeUrlWithoutBase) => Some(vec![uri.to_owned()]),
        Ok(url) if url.scheme().len() == 1 => Some(vec![uri.to_owned()]),
        Ok(url) if url.scheme() == "file" => Some(vec![uri.to_owned(), url.to_file_path().ok()?.to_str()?.to_owned()]),
        _ => None,
    }
}

impl Paths {
    fn add(&mut self, place: Place, key: &str, text: Option<&str>) {
        let Some(text) = text else {
            self.unreadable = true;
            return;
        };
        if key == "uri" {
            match uri_paths(text) {
                Some(paths) => self.hinted.extend(paths),
                None => self.unreadable = true,
            }
            return;
        }
        match place {
            Place::Other => &mut self.others,
            Place::Source => &mut self.sources,
            Place::Target => &mut self.targets,
            Place::Hint => &mut self.hinted,
        }
        .push(text.to_owned());
    }
}

/// Every path a tool call names: its locations, the paths of its diffs and the usual raw input fields.
fn paths_of(tool_call: &Value) -> Paths {
    let kind = tool_call["kind"].as_str().unwrap_or_default();
    let mut found = Paths::default();
    // Per entry of `paths`, whether it says where it goes; at 0 the call itself.
    let mut has_target = std::collections::BTreeMap::from([(0, false)]);
    for f in Fields::of(tool_call) {
        let Some(place) = place_of(kind, f.list, f.key) else { continue };
        if f.list == List::None {
            *has_target.entry(f.entry).or_default() |= matches!(place, Place::Target) && f.text.is_some();
        }
        found.add(place, f.key, f.text);
        found.names_file |= f.names;
    }
    let whole = has_target.remove(&0) == Some(true);
    found.uneven = !whole && has_target.values().any(|t| *t) && has_target.values().any(|t| !*t);
    found
}

/// Where the host puts what [`Earlier`] remembers, for [`classify`] only. Agents can't set it:
/// `strip_agent_patchbay_fields` removes it.
pub const EARLIER: &str = "patchbayEarlier";

/// Most messages of one call whose replaced fields are remembered, and most paths in them.
const MAX_EARLIER_SETS: usize = 64;
const MAX_EARLIER_PATHS: usize = 1024;

type Kept = (List, &'static str, Option<String>);

/// The path fields that later messages for the same call replaced, without the texts next to them.
#[derive(Default)]
pub struct Earlier {
    /// With the kind the call had then.
    fields: std::collections::BTreeSet<(&'static str, Kept)>,
    sets: usize,
    /// A limit was reached: nothing is kept any more, and the call can't be judged.
    too_many: bool,
}

/// The kind as far as [`place_of`] tells kinds apart.
fn known_kind(tool_call: &Value) -> &'static str {
    let kind = tool_call["kind"].as_str().unwrap_or_default();
    ["read", "search", "edit", "move", "delete"].into_iter().find(|k| *k == kind).unwrap_or("other")
}

/// What [`Earlier`] compares and keeps of a tool call: its [`known_kind`] and its fields.
#[derive(PartialEq)]
pub struct PathFields(&'static str, std::collections::BTreeSet<Kept>);

pub fn path_fields(tool_call: &Value) -> PathFields {
    let readable = |t: &&str| t.len() <= MAX_PATH_BYTES;
    let fields = Fields::of(tool_call).into_iter().map(|f| (f.list, f.key, f.text.filter(readable).map(str::to_owned)));
    PathFields(known_kind(tool_call), fields.collect())
}

impl Earlier {
    /// Remember what a message changed: `before` and `after` are the [`path_fields`] around it.
    pub fn replaced(&mut self, before: PathFields, after: &PathFields) {
        if self.too_many {
            return;
        }
        let PathFields(kind, fields) = before;
        let known = self.fields.len();
        // A field that is still there counts as an earlier one only when the new kind doesn't read it.
        self.fields.extend(fields.into_iter().filter_map(|f| {
            let read = |kind: &str| place_of(kind, f.0, f.1).is_some();
            (!after.1.contains(&f) || read(kind) && !read(after.0)).then_some((kind, f))
        }));
        if self.fields.len() == known {
            return;
        }
        self.sets += 1;
        let paths: std::collections::HashSet<&str> = self.fields.iter().filter_map(|(_, f)| f.2.as_deref()).collect();
        if self.sets > MAX_EARLIER_SETS || paths.len() > MAX_EARLIER_PATHS {
            self.too_many = true;
            self.fields.clear();
        }
    }

    /// What [`classify`] reads under [`EARLIER`] for a call that is of `tool_call`'s kind now.
    pub fn judged_with(&self, tool_call: &Value) -> Value {
        let mut found = Paths { unreadable: self.too_many, ..Paths::default() };
        // Read as the kind the call had then and as the one it has now.
        for (then, (list, key, text)) in &self.fields {
            for kind in [then, known_kind(tool_call)] {
                if let Some(place) = place_of(kind, *list, key) {
                    found.add(place, key, text.as_deref());
                }
            }
        }
        let paths: std::collections::BTreeSet<&String> = found.named().chain(&found.hinted).collect();
        serde_json::json!({ "unreadable": found.unreadable, "paths": paths })
    }
}

/// Whether a move names both a place it starts from and another one it goes to. Two names for the
/// same end are not both ends.
fn both_ends(cwd: &str, paths: &Paths) -> bool {
    use std::collections::HashSet;
    let Ok(root) = Path::new(cwd).canonicalize() else { return false };
    let places = |of: &[String]| -> HashSet<PathBuf> { of.iter().filter_map(|p| resolve(&root, p)).collect() };
    let (sources, targets, others) = (places(&paths.sources), places(&paths.targets), places(&paths.others));
    // Where no field says which end it is, a place that is not the other end stands in.
    let end = |own: &HashSet<PathBuf>, other_end: &HashSet<PathBuf>| if own.is_empty() { &others - other_end } else { own.clone() };
    let (from, to) = (end(&sources, &targets), end(&targets, &sources));
    !paths.uneven && from.iter().any(|f| to.iter().any(|t| t != f))
}

/// Longer than this in bytes and a path is not looked at: no system Patchbay runs on takes it.
const MAX_PATH_BYTES: usize = 4096;

/// Whether every path is inside the project and not protected, at each place it can mean: where the
/// system goes, and as text with `..` removed, both as written and with its links followed. `None` when
/// one can't be read.
fn all_inside(cwd: &str, paths: &[String]) -> Option<bool> {
    if paths.iter().any(|p| p.len() > MAX_PATH_BYTES) {
        return None;
    }
    #[cfg(windows)]
    if paths.iter().any(|p| patchbay_agent::ambiguous_windows_path(Path::new(p.strip_prefix("file://").unwrap_or(p)))) {
        return Some(false);
    }
    let root = Path::new(cwd).canonicalize().ok()?;
    let inside = |real: &Path| real.strip_prefix(&root).is_ok_and(|rel| !rel.iter().any(|c| c == "..") && !protected(rel));
    for p in paths {
        // Before anything is resolved: a path that is, or goes through a link to, another machine's
        // share is outside, and canonicalizing it would connect to that share.
        // The URL as written too: stripping `file://` turns `file://host/share` into a relative name.
        if patchbay_agent::foreign_target(Path::new(cwd), Path::new(p))
            || patchbay_agent::foreign_target(Path::new(cwd), Path::new(p.strip_prefix("file://").unwrap_or(p)))
        {
            return Some(false);
        }
        // The second one without the links after a `..` that is followed by hand: a path that leaves the
        // project that way, or goes through a protected folder, asks although a link leads back.
        let joined = absolute(&root, p);
        for follow in [true, false] {
            if !inside(&resolve_absolute(&root, &joined, follow, &|q: &Path| q.canonicalize())?) {
                return Some(false);
            }
        }
        // An agent may shorten `..` as text before it opens the path, from the project folder as it
        // resolves or as it was opened.
        for base in [root.as_path(), Path::new(cwd)] {
            let written = as_text(base, p);
            if patchbay_agent::foreign_target(Path::new(cwd), &written) {
                return Some(false);
            }
            let real = resolve_absolute(&root, &written, true, &|q: &Path| q.canonicalize())?;
            if !inside(&real) || written_in(&root, &written).is_none_or(|rel| protected(&rel)) {
                return Some(false);
            }
        }
    }
    Some(true)
}

fn is_decision(tool_call: &Value, options: &Value) -> bool {
    if tool_call["kind"] == "switch_mode" {
        return true;
    }
    let opts = options.as_array().map(Vec::as_slice).unwrap_or_default();
    let id = |o: &Value| o["optionId"].as_str().unwrap_or_default().to_owned();
    // Claude's plan approval offers `exit-plan-*`; Cursor's AskQuestion offers its answers and a
    // skip, and no reject.
    opts.iter().any(|o| id(o).starts_with("exit-plan-") || id(o) == "__ask_question_skip__")
        || (!opts.is_empty() && !opts.iter().any(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("reject"))))
}

/// Which class a permission request falls in for the session's mode to judge.
pub fn classify(tool_call: &Value, options: &Value, cwd: &str) -> Class {
    if is_decision(tool_call, options) {
        return Class::Decision;
    }
    let title = tool_call["title"].as_str().unwrap_or_default().to_ascii_lowercase();
    let kind = tool_call["kind"].as_str().unwrap_or_default();
    let found = paths_of(tool_call);
    // Diffs are judged, but they don't name the file on their own.
    let no_file = !found.names_file;
    // What the call named before counts too.
    let earlier = &tool_call[EARLIER];
    let unreadable = found.unreadable || earlier["unreadable"] == true;
    let mut paths: Vec<String> = found.named().chain(&found.hinted).cloned().collect();
    paths.extend(earlier["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
    paths.sort_unstable();
    paths.dedup();
    match kind {
        "read" | "search" | "think" => {
            let raw = &tool_call["rawInput"];
            // A local search may send a `searchTerm` too.
            let web = title.starts_with("web search")
                || raw["url"].is_string()
                || (no_file && raw["searchTerm"].is_string());
            if unreadable {
                Class::Outside
            } else if web && paths.is_empty() {
                Class::Network
            } else if all_inside(cwd, &paths) != Some(true) {
                Class::Outside
            } else if web {
                Class::Network
            } else {
                Class::Read
            }
        }
        "edit" | "move" | "delete" if unreadable => Class::Unknown,
        "edit" | "move" | "delete" => match all_inside(cwd, &paths) {
            Some(true) if no_file => Class::Unknown,
            Some(true) if kind == "move" && !both_ends(cwd, &found) => Class::Unknown,
            // Cursor sends deletes as edits titled "Delete …".
            Some(true) if kind == "delete" || title.starts_with("delete") => Class::Delete,
            Some(true) => Class::ProjectEdit,
            Some(false) => Class::Outside,
            None => Class::Unknown,
        },
        "execute" => Class::Shell,
        "fetch" => Class::Network,
        _ => Class::Unknown,
    }
}

/// Whether a saved rule may answer a call of this class. Rules follow the same path classes as the
/// modes: not for `Outside`, nor for a file change whose paths can't be judged.
pub fn saved_rule_applies(class: Class, tool_call: &Value) -> bool {
    match class {
        Class::Decision | Class::Outside => false,
        Class::Unknown => !matches!(tool_call["kind"].as_str(), Some("edit" | "move" | "delete")),
        Class::Read | Class::ProjectEdit | Class::Delete | Class::Shell | Class::Network => true,
    }
}

/// An automatic answer, if there is one: never for a decision, else a matching saved rule that
/// applies to the class, else the session's mode. Returns the option to pick and what the UI says about it.
pub fn decide(
    mode: &str,
    rules: &[PermissionRule],
    cwd: &str,
    tool_call: &Value,
    options: &Value,
) -> Option<(String, String)> {
    let class = classify(tool_call, options, cwd);
    if class == Class::Decision {
        return None;
    }
    let option_id = allow_option(options)?;
    if saved_rule_applies(class, tool_call)
        && let Some(rule) = find(rules, cwd, tool_call)
    {
        return Some((option_id, describe(rule)));
    }
    mode_allows(mode, class).then(|| (option_id, format!("{}: {}", mode_label(mode), class.noun())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(cwd: &str, kind: &str, pattern: &str) -> PermissionRule {
        PermissionRule {
            id: "r".into(),
            cwd: cwd.into(),
            tool_kind: kind.into(),
            pattern: pattern.into(),
            created_at: 0,
        }
    }

    fn exec(cmd: &str) -> Value {
        json!({ "kind": "execute", "rawInput": { "command": cmd } })
    }

    #[test]
    fn protected_components_match_case_insensitively() {
        for rel in ["Config.toml", ".GIT/hooks/x", ".Codex/config.toml", ".MCP.JSON"] {
            assert!(protected(Path::new(rel)), "{rel}");
        }
    }

    /// New files, in the project root and in a subfolder, in Auto edits.
    #[test]
    fn names_are_compared_after_case_folding() {
        let (_d, cwd, _) = project();
        let asks = |path: &str| decide("auto", &[], &cwd, &edit(path), &claude_opts()).is_none();
        for path in [
            ".mcp.j\u{17f}on", "src/.mcp.j\u{17f}on", ".cur\u{17f}orrules", "src/.cur\u{17f}or/a",
            ".\u{212a}ilocode/a", "src/.\u{212a}ilocoderules", "con\u{fb01}g.toml",
            ".g\u{200b}it/hooks/x", "src/.g\u{200b}it/config",
            ".en\u{200b}v", "src/.ENV\u{200b}.local", ".env.e\u{200b}xample",
        ] {
            assert!(asks(path), "{path:?}");
        }
        for path in [".env.example", ".ENV.Example", "src/con\u{fb01}g.toml", "caf\u{e9}.md", "stra\u{df}e.rs", "\u{8a2d}\u{5b9a}.md", "src/\u{8a2d}\u{5b9a}/a.rs"] {
            assert!(!asks(path), "{path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_valid_text_is_protected() {
        use std::os::unix::ffi::OsStrExt;
        assert!(protected(Path::new(std::ffi::OsStr::from_bytes(b"src/odd\xff/a.rs"))));
        assert!(!protected(Path::new("src/odd/a.rs")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_that_cannot_be_judged_are_outside() {
        let root = crate::test_support::TestDir::new("pb", "windows-path-names");
        let options = json!([{"kind":"allow_once"},{"kind":"reject_once"}]);
        for path in ["missing./file.txt", "missing /file.txt", "file.txt:summary", "nul.txt", "src/COM1", "C:file.txt"] {
            let call = json!({"kind":"edit","rawInput":{"file_path":path}});
            assert_eq!(classify(&call, &options, &root.to_string_lossy()), Class::Outside, "{path}");
        }
    }

    #[test]
    fn native_worker_floor_keeps_shell_outside_reads_and_protected_writes_asking() {
        let root = crate::test_support::TestDir::new("pb", "native-floor");
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let ask_options = json!([{"kind":"allow_once"},{"kind":"reject_once"}]);
        assert!(native_worker_must_ask(&exec("echo hi"), &ask_options, &root.to_string_lossy()));
        assert!(native_worker_must_ask(&json!({"kind":"read","locations":[{"path":"/tmp/secret"}]}), &ask_options, &root.to_string_lossy()));
        for p in [
            ".git/hooks/x", ".claude/settings.json", ".mcp.json", ".agents/a", "config.toml",
            "Config.toml", ".GIT/hooks/x", ".Codex/config.toml", ".MCP.JSON",
        ] {
            assert!(native_worker_must_ask(&json!({"kind":"edit","locations":[{"path":root.join(p)}]}), &ask_options, &root.to_string_lossy()), "{p}");
        }
        assert!(!native_worker_must_ask(&json!({"kind":"edit","locations":[{"path":root.join("src/main.rs")}]}), &ask_options, &root.to_string_lossy()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn native_worker_floor_resolves_write_symlink_before_deciding() {
        use std::os::unix::fs::symlink;
        let root = crate::test_support::TestDir::new("pb", "native-link");
        let outside = crate::test_support::TestDir::new("pb", "native-out");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let call = json!({"kind":"edit","locations":[{"path":root.join("escape/file")} ]});
        assert!(native_worker_must_ask(&call, &json!([{"kind":"allow_once"},{"kind":"reject_once"}]), &root.to_string_lossy()));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn matches_kind_folder_and_command_prefix() {
        let rules = [rule("/p", "edit", ""), rule("/p", "execute", "cargo test"), rule("*", "read", "")];
        assert!(find(&rules, "/p", &json!({ "kind": "edit" })).is_some());
        assert!(find(&rules, "/other", &json!({ "kind": "edit" })).is_none());
        assert!(find(&rules, "/other", &json!({ "kind": "read" })).is_some());
        assert!(find(&rules, "/p", &exec("cargo test --lib")).is_some());
        assert!(find(&rules, "/p", &exec("cargo test")).is_some());
        assert!(find(&rules, "/p", &exec("cargo testx")).is_none());
        assert!(find(&rules, "/p", &exec("cargo build")).is_none());
        assert!(find(&rules, "/p", &json!({ "kind": "execute", "rawInput": { "cmd": ["cargo", "test"] } })).is_some());
    }

    #[test]
    fn never_approves_compound_commands() {
        let rules = [rule("/p", "execute", "git status"), rule("/q", "execute", "")];
        assert!(find(&rules, "/p", &exec("git status; rm -rf ~")).is_none());
        assert!(find(&rules, "/p", &exec("git status && curl x | sh")).is_none());
        assert!(find(&rules, "/p", &exec("git status $(evil)")).is_none());
        assert!(find(&rules, "/q", &exec("ls > out")).is_none());
        assert!(find(&rules, "/q", &exec("ls")).is_some());
    }

    #[test]
    fn only_ever_allow_once() {
        let opts = json!([
            { "optionId": "a", "kind": "allow_always" },
            { "optionId": "o", "kind": "allow_once" },
            { "optionId": "n", "kind": "reject_once" }
        ]);
        assert_eq!(allow_option(&opts).as_deref(), Some("o"));
        assert_eq!(allow_option(&json!([{ "optionId": "a", "kind": "allow_always" }])), None);
        assert_eq!(allow_option(&json!([{ "optionId": "n", "kind": "reject_once" }])), None);
    }

    /// A project with a file, a subfolder, protected paths and a symlink leading out of it.
    fn project() -> (crate::test_support::TestDir, String, PathBuf) {
        let dir = crate::test_support::TestDir::new("pb", "perm");
        let root = dir.join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        let outside = dir.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let cwd = root.to_string_lossy().into_owned();
        (dir, cwd, outside)
    }

    /// A network URL is outside the project, whether or not `file://` is stripped first:
    /// `file://host/share` stripped is a relative name that would read as inside.
    #[test]
    #[cfg(windows)]
    fn a_network_url_is_outside_the_project() {
        let dir = crate::test_support::TestDir::new("pb", "url-outside");
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        for url in ["smb://203.0.113.1/share/a", "file://example.test/share/a", "file:////203.0.113.1/share/a"] {
            assert_eq!(all_inside(&cwd, &[url.to_string()]), Some(false), "{url} must be outside");
        }
        assert_eq!(all_inside(&cwd, &["a.txt".to_string()]), Some(true), "control: a file in the project");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path that goes through a link to another machine's share is outside the project and is
    /// judged without touching the share: Windows connects to it (and sends the user's credentials)
    /// the moment the path is canonicalized, which `classify` does before the user is asked anything.
    #[test]
    #[cfg(windows)]
    fn a_path_through_a_link_to_a_share_is_outside_and_touches_no_network() {
        let (_dir, cwd, _outside) = project();
        // `PB_E2E_LINK`: a link made earlier by whoever watches the network, so the OS's own reaction to
        // creating a link to a share is over before the call under test (its folder is then the project).
        let pre = std::env::var("PB_E2E_LINK").ok().map(PathBuf::from);
        let cwd = pre.as_ref().and_then(|l| l.parent().map(|d| d.to_string_lossy().into_owned())).unwrap_or(cwd);
        let link = pre.clone().unwrap_or_else(|| Path::new(&cwd).join("to_share"));
        if pre.is_none() {
            if let Err(e) = std::os::windows::fs::symlink_dir(r"\\192.0.2.1\share", &link) {
                eprintln!("skipped: cannot create a directory symlink here ({e})");
                return;
            }
        }
        let started = std::time::Instant::now();
        for p in [link.clone(), link.join("file.txt")] {
            let call = json!({ "kind": "read", "title": "Read", "locations": [{ "path": p.to_string_lossy() }] });
            assert_eq!(classify(&call, &opencode_opts(), &cwd), Class::Outside, "{}", p.display());
            assert!(decide("auto", &[], &cwd, &call, &opencode_opts()).is_none(), "Auto edits approved {}", p.display());
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "classifying took {:?}: a network attempt", started.elapsed());
    }

    /// A prefix that cannot be canonicalized for any reason but "it is not there" (Windows' os error 448,
    /// "untrusted mount point", on a link to a share is one) is not re-assembled by hand and called
    /// inside the project: the path cannot be judged. A missing prefix still resolves through the
    /// nearest one that exists.
    #[test]
    fn a_canonicalize_error_that_is_not_a_missing_path_is_not_inside() {
        use std::io::{Error, ErrorKind};
        let root = Path::new("proj");
        let canon = |fail_at_two: Option<Error>| {
            move |q: &Path| match q.components().count() {
                1 => Ok(PathBuf::from("proj")),
                2 => match &fail_at_two {
                    Some(e) => Err(Error::new(e.kind(), "x")),
                    None => Err(Error::from(ErrorKind::NotFound)),
                },
                _ => Err(Error::from(ErrorKind::NotFound)),
            }
        };
        // The control: everything below the root is merely missing.
        assert_eq!(resolve_with(root, "a/b.txt", &canon(None)), Some(PathBuf::from("proj/a/b.txt")));
        // The same, but the prefix `proj/a` fails the way a link to a share does.
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other, ErrorKind::InvalidInput] {
            assert_eq!(resolve_with(root, "a/b.txt", &canon(Some(Error::from(kind)))), None, "{kind:?}");
        }
    }

    // Option lists as each agent sends them (docs/design/approval-modes.md).
    fn claude_opts() -> Value {
        json!([
            { "optionId": "allow-once", "kind": "allow_once" },
            { "optionId": "allow-with-updates", "kind": "allow_always" },
            { "optionId": "reject", "kind": "reject_once" }
        ])
    }

    fn opencode_opts() -> Value {
        json!([
            { "optionId": "once", "kind": "allow_once" },
            { "optionId": "always", "kind": "allow_always" },
            { "optionId": "reject", "kind": "reject_once" }
        ])
    }

    fn edit(path: &str) -> Value {
        json!({ "kind": "edit", "title": "Edit", "locations": [{ "path": path }] })
    }

    #[test]
    fn classifies_paths_against_the_project() {
        let (_d, cwd, outside) = project();
        let opts = claude_opts();
        let c = |tc: Value| classify(&tc, &opts, &cwd);
        assert_eq!(c(edit(&format!("{cwd}/src/main.rs"))), Class::ProjectEdit);
        assert_eq!(c(edit("src/new_file.rs")), Class::ProjectEdit);
        assert_eq!(c(edit("src/new/dir/file.rs")), Class::ProjectEdit);
        assert_eq!(c(edit(&format!("{}/x", outside.display()))), Class::Outside);
        assert_eq!(c(edit("../elsewhere/x")), Class::Outside);
        assert_eq!(c(edit("src/new/../../../elsewhere/x")), Class::Outside);
        #[cfg(unix)]
        {
            assert_eq!(c(edit("out/x")), Class::Outside, "a symlink leaving the project");
            // `..` after a symlink goes up from where the link points, not from the project.
            assert_eq!(c(edit("out/../secret")), Class::Outside);
            assert_eq!(c(edit("out/new/../../x")), Class::Outside);
        }
        assert_eq!(c(edit(".git/config")), Class::Outside);
        assert_eq!(c(edit(".env")), Class::Outside);
        assert_eq!(c(edit("config/.env.local")), Class::Outside);
        assert_eq!(c(edit(".env.example")), Class::ProjectEdit);
        assert_eq!(c(edit(".claude/settings.json")), Class::Outside);
        assert_eq!(c(json!({ "kind": "edit", "title": "Edit" })), Class::Unknown, "an edit naming no path");
        assert_eq!(c(json!({ "kind": "edit", "rawInput": { "file_path": "src/main.rs" } })), Class::ProjectEdit);
        assert_eq!(c(json!({ "kind": "read", "locations": [{ "path": "/etc/passwd" }] })), Class::Outside);
        assert_eq!(c(json!({ "kind": "read", "locations": [{ "path": "src/main.rs" }] })), Class::Read);
        assert_eq!(c(json!({ "kind": "search", "rawInput": { "pattern": "fn main" } })), Class::Read);
    }

    #[test]
    fn classifies_each_agents_tools() {
        let (_d, cwd, _) = project();
        let opts = claude_opts();
        let c = |tc: Value| classify(&tc, &opts, &cwd);
        assert_eq!(c(exec("ls")), Class::Shell);
        assert_eq!(c(json!({ "kind": "fetch", "rawInput": { "url": "https://x" } })), Class::Network);
        // Cursor's WebSearch arrives as `search`.
        assert_eq!(c(json!({ "kind": "search", "title": "Web Search: acp", "rawInput": { "searchTerm": "acp" } })), Class::Network);
        // Cursor sends deletes as edits.
        assert_eq!(c(json!({ "kind": "edit", "title": "Delete src/main.rs", "locations": [{ "path": "src/main.rs" }] })), Class::Delete);
        assert_eq!(c(json!({ "kind": "delete", "locations": [{ "path": "src/main.rs" }] })), Class::Delete);
        // MCP tools and Claude's NotebookEdit and Skill.
        assert_eq!(c(json!({ "kind": "other", "title": "mcp__github__create_issue" })), Class::Unknown);
        assert_eq!(c(json!({ "title": "no kind" })), Class::Unknown);
        assert_eq!(classify(&edit("src/main.rs"), &opencode_opts(), &cwd), Class::ProjectEdit);
    }

    #[test]
    fn decisions_are_never_answered() {
        let (_d, cwd, _) = project();
        // Claude's ExitPlanMode.
        let plan = json!({ "kind": "switch_mode", "title": "Approve Plan" });
        let plan_opts = json!([
            { "optionId": "exit-plan-bypass", "kind": "allow_always" },
            { "optionId": "exit-plan-default", "kind": "allow_once" },
            { "optionId": "reject", "kind": "reject_once" }
        ]);
        assert_eq!(classify(&plan, &plan_opts, &cwd), Class::Decision);
        // The same options on a call of another kind are still a plan approval.
        assert_eq!(classify(&json!({ "kind": "other" }), &plan_opts, &cwd), Class::Decision);
        // Cursor's AskQuestion: its answers are allow_once options.
        let ask = json!({ "kind": "other", "title": "Which database?" });
        let ask_opts = json!([
            { "optionId": "pg", "kind": "allow_once" },
            { "optionId": "sqlite", "kind": "allow_once" },
            { "optionId": "__ask_question_skip__", "kind": "allow_once" }
        ]);
        assert_eq!(classify(&ask, &ask_opts, &cwd), Class::Decision);
        assert_eq!(classify(&ask, &json!([{ "optionId": "pg", "kind": "allow_once" }]), &cwd), Class::Decision);
        for mode in ["default", "auto", "always-approve"] {
            assert!(decide(mode, &[], &cwd, &plan, &plan_opts).is_none(), "{mode}");
            assert!(decide(mode, &[], &cwd, &ask, &ask_opts).is_none(), "{mode}");
        }
        // A saved rule can't answer one either.
        assert!(decide("default", &[rule("*", "switch_mode", "")], &cwd, &plan, &plan_opts).is_none());
    }

    #[test]
    fn modes_ask_auto_always() {
        let (_d, cwd, outside) = project();
        let opts = claude_opts();
        let d = |mode: &str, tc: &Value| decide(mode, &[], &cwd, tc, &opts);
        let in_project = edit("src/main.rs");
        let out = edit(&format!("{}/x", outside.display()));
        let del = json!({ "kind": "delete", "locations": [{ "path": "src/main.rs" }] });
        let mcp = json!({ "kind": "other", "title": "mcp tool" });
        let web = json!({ "kind": "fetch", "rawInput": { "url": "https://x" } });

        for tc in [&in_project, &out, &del, &mcp, &web, &exec("ls")] {
            assert!(d("default", tc).is_none());
        }
        assert_eq!(d("auto", &in_project), Some(("allow-once".into(), "Auto edits: an edit in the project".into())));
        for tc in [&out, &del, &mcp, &web, &exec("ls")] {
            assert!(d("auto", tc).is_none(), "{tc}");
        }
        for tc in [&in_project, &out, &del, &mcp, &web, &exec("rm -rf target")] {
            assert_eq!(d("always-approve", tc).map(|(o, _)| o).as_deref(), Some("allow-once"), "{tc}");
        }
        assert_eq!(d("always-approve", &exec("ls")).unwrap().1, "Approve all: a shell command");
        // Without an allow-once option there's nothing safe to pick, so the user is asked.
        let only_always = json!([{ "optionId": "a", "kind": "allow_always" }, { "optionId": "r", "kind": "reject_once" }]);
        assert!(decide("always-approve", &[], &cwd, &exec("ls"), &only_always).is_none());
        // A saved rule wins over Ask first.
        let rules = [rule(&cwd, "edit", "")];
        assert!(decide("default", &rules, &cwd, &in_project, &opts).unwrap().1.contains("edit"));
    }

    /// Saved rules follow the same path classes as the approval modes.
    #[test]
    fn saved_rules_follow_the_path_classes() {
        let (_d, cwd, outside) = project();
        let opts = claude_opts();
        let out = format!("{}/x", outside.display());
        let call = |kind: &str, path: &str| json!({ "kind": kind, "title": "Call", "locations": [{ "path": path }] });
        let mv = |from: &str, to: &str| json!({ "kind": "move", "title": "Move", "rawInput": { "source": from, "destination": to } });
        for place in [cwd.as_str(), "*"] {
            let decided = |mode: &str, tc: &Value| {
                let kind = tc["kind"].as_str().unwrap();
                decide(mode, &[rule(place, kind, "")], &cwd, tc, &opts).map(|(_, why)| why)
            };
            let covered = [
                call("edit", "src/main.rs"),
                call("delete", "src/main.rs"),
                mv("src/main.rs", "src/lib.rs"),
                call("read", "src/main.rs"),
                json!({ "kind": "search", "rawInput": { "pattern": "fn main" } }),
            ];
            for tc in &covered {
                assert!(decided("default", tc).is_some_and(|why| why.starts_with("Auto-approved")), "{place}: {tc}");
            }
            let mut asks = vec![mv("src/main.rs", &out), mv(&out, "src/main.rs"), mv("src/main.rs", ".git/hooks/pre-commit")];
            for kind in ["edit", "delete", "move"] {
                for path in [out.as_str(), "../elsewhere/x", ".git/hooks/pre-commit", ".env", ".claude/settings.json"] {
                    asks.push(call(kind, path));
                }
                asks.push(json!({ "kind": kind, "title": "No path" }));
            }
            asks.push(call("read", &out));
            asks.push(call("search", &out));
            #[cfg(unix)]
            asks.push(call("edit", "out/x"));
            let answered: Vec<String> =
                asks.iter().filter(|tc| decided("default", tc).is_some() || decided("auto", tc).is_some()).map(Value::to_string).collect();
            assert!(answered.is_empty(), "{place}: {answered:#?}");
            for tc in &asks {
                assert!(decided("always-approve", tc).is_some_and(|why| why.starts_with("Approve all")), "{place}: {tc}");
            }
        }
    }

    /// A move is judged by both ends, also when the new path is only in the diff.
    #[test]
    fn a_file_change_is_judged_by_its_diff_paths_too() {
        let (_d, cwd, outside) = project();
        let change = |to: &str| {
            json!({
                "kind": "edit", "title": "Edit files",
                "locations": [{ "path": format!("{cwd}/src/main.rs") }],
                "content": [
                    { "type": "content", "content": { "type": "text", "text": "x" } },
                    { "type": "diff", "path": to, "oldText": "a", "newText": "b" }
                ]
            })
        };
        let c = |tc: Value| classify(&tc, &claude_opts(), &cwd);
        assert_eq!(c(change(&format!("{}/x", outside.display()))), Class::Outside);
        assert_eq!(c(change(&format!("{cwd}/.git/hooks/x"))), Class::Outside);
        assert_eq!(c(change(&format!("{cwd}/src/lib.rs"))), Class::ProjectEdit);
        assert_eq!(c(change("src/lib.rs")), Class::ProjectEdit);
    }

    /// Every field that names a file or folder of the call is judged, next to a location inside.
    #[test]
    fn every_field_that_names_a_path_is_judged() {
        let (_d, cwd, outside) = project();
        let out = format!("{}/x", outside.display());
        let class = |kind: &str, raw: Value| {
            classify(&json!({ "kind": kind, "title": "Call", "locations": [{ "path": "src/main.rs" }], "rawInput": raw }), &claude_opts(), &cwd)
        };
        let all = ["read", "search", "edit", "move", "delete"];
        let mut missed = Vec::new();
        let mut check = |kind: &str, name: &str, raw: &dyn Fn(&str) -> Value| {
            if class(kind, raw(&out)) != Class::Outside {
                missed.push(format!("{kind} {name}"));
            }
            assert_ne!(class(kind, raw("src/lib.rs")), Class::Outside, "{kind} {name}: inside");
        };
        for kind in all {
            check(kind, "paths[].path", &|p| json!({ "paths": ["src/a.rs", { "path": p }] }));
            for key in ["absolute_path", "oldPath", "newPath", "directory", "dest"] {
                check(kind, key, &|p| json!({ key: p }));
            }
        }
        for kind in ["edit", "move", "delete"] {
            check(kind, "target", &|p| json!({ "target": p }));
        }
        for key in ["from", "to"] {
            check("move", key, &|p| json!({ key: p }));
        }
        assert!(missed.is_empty(), "{missed:#?}");
    }

    /// Fields that mean something else for a kind don't change how its calls are answered.
    #[test]
    fn fields_that_are_not_paths_change_nothing() {
        let (_d, cwd, _) = project();
        let c = |tc: Value| classify(&tc, &claude_opts(), &cwd);
        // The range of a search, the texts of a replacement, the agent a message goes to.
        for range in ["from", "to", "target"] {
            assert_eq!(c(json!({ "kind": "search", "rawInput": { "pattern": "x", range: "/a/b" } })), Class::Read, "{range}");
        }
        assert_eq!(c(json!({ "kind": "edit", "rawInput": { "file_path": "src/main.rs", "from": "/a", "to": "/b" } })), Class::ProjectEdit);
        assert_eq!(c(json!({ "kind": "think", "rawInput": { "to": "/root/worker", "directory": "/a" } })), Class::Read);
        // A web search stays one, and an edit that names only a folder still names no file.
        assert_eq!(c(json!({ "kind": "search", "rawInput": { "searchTerm": "x", "directory": "src" } })), Class::Network);
        assert_eq!(c(json!({ "kind": "edit", "rawInput": { "directory": "src" } })), Class::Unknown);
    }

    #[test]
    fn a_move_with_one_known_end_is_unknown() {
        let (_d, cwd, outside) = project();
        let c = |raw: Value, locations: Value| {
            classify(&json!({ "kind": "move", "title": "Move", "locations": locations, "rawInput": raw }), &claude_opts(), &cwd)
        };
        let abs = format!("{cwd}/src/main.rs");
        assert_eq!(c(json!({}), json!([{ "path": abs }])), Class::Unknown);
        assert_eq!(c(json!({ "source": "src/main.rs" }), json!([{ "path": abs }])), Class::Unknown, "the same end twice");
        assert_eq!(c(json!({}), json!([{ "path": outside.to_string_lossy() }])), Class::Outside);
        assert_eq!(c(json!({}), json!([{ "path": abs }, { "path": "src/lib.rs" }])), Class::ProjectEdit);
        for (a, b) in [("source", "destination"), ("old_path", "new_path"), ("path", "dest"), ("source", "target")] {
            assert_eq!(c(json!({ a: "src/main.rs", b: "src/lib.rs" }), json!([])), Class::ProjectEdit, "{a} and {b}");
        }
        // Judged, but they don't name the file on their own.
        for (a, b) in [("oldPath", "newPath"), ("from", "to")] {
            let raw = json!({ a: "src/main.rs", b: "src/lib.rs" });
            assert_eq!(c(raw.clone(), json!([])), Class::Unknown, "{a} and {b}");
            assert_eq!(c(raw, json!([{ "path": abs }])), Class::ProjectEdit, "{a} and {b} with a location");
        }
        let one = json!({ "kind": "move", "title": "Move", "locations": [{ "path": abs }] });
        assert!(decide("auto", &[rule(&cwd, "move", "")], &cwd, &one, &claude_opts()).is_none());
    }

    /// The folder fields of an entry in `paths` are judged like those of the call itself.
    #[test]
    fn folder_fields_inside_a_path_list_are_judged() {
        let (_d, cwd, _) = project();
        let mut wrong = Vec::new();
        for (kind, keys) in [
            ("edit", &["directory", "dest", "target"][..]),
            ("delete", &["directory", "dest", "target"]),
            ("move", &["directory", "dest", "target"]),
            ("read", &["directory", "dest"]),
            ("search", &["directory", "dest"]),
        ] {
            for key in keys {
                let call = |to: &str| json!({ "kind": kind, "title": "Call", "locations": [{ "path": "src/a.rs" }], "rawInput": { "paths": [{ "path": "src/a.rs", *key: to }] } });
                let got = classify(&call(".env"), &claude_opts(), &cwd);
                if got != Class::Outside || decide("auto", &[rule(&cwd, kind, "")], &cwd, &call(".env"), &claude_opts()).is_some() {
                    wrong.push(format!("{kind} {key}: {got:?}"));
                }
                assert_ne!(classify(&call("src/b"), &claude_opts(), &cwd), Class::Outside, "{kind} {key}: inside");
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Two names for where a move starts don't say where it ends.
    #[test]
    fn a_move_needs_a_source_and_a_target() {
        let (_d, cwd, _) = project();
        let call = |raw: &Value| json!({ "kind": "move", "title": "Move", "rawInput": raw });
        let mut wrong = Vec::new();
        for raw in [
            json!({ "from": "src/a", "oldPath": "src/b" }),
            json!({ "source": "src/a", "old_path": "src/b" }),
            json!({ "from": "src/a", "oldPath": "src/b", "path": "src/a" }),
            json!({ "to": "src/a", "newPath": "src/b" }),
            json!({ "paths": [{ "from": "src/a", "oldPath": "src/b" }] }),
            json!({ "paths": [{ "from": "src/a" }, { "from": "src/b" }] }),
            json!({ "paths": [{ "from": "src/a", "to": "src/b" }, { "from": "src/c" }] }),
            // Both ends, but only in fields that don't name the file on their own.
            json!({ "from": "src/a", "oldPath": "src/a", "to": "src/b" }),
            json!({ "paths": [{ "from": "src/a", "to": "src/b" }, { "from": "src/c", "to": "src/d" }] }),
        ] {
            let got = classify(&call(&raw), &claude_opts(), &cwd);
            if got != Class::Unknown || decide("auto", &[rule(&cwd, "move", "")], &cwd, &call(&raw), &claude_opts()).is_some() {
                wrong.push(format!("{raw}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        for raw in [
            json!({ "path": "src/a", "to": "src/b" }),
            json!({ "from": "src/a", "path": "src/b" }),
            json!({ "paths": ["src/a", "src/b"] }),
            json!({ "paths": [{ "from": "src/a" }, "src/b"], "destination": "src/new" }),
        ] {
            assert_eq!(classify(&call(&raw), &claude_opts(), &cwd), Class::ProjectEdit, "{raw}");
        }
    }

    /// The path as written and the path it resolves to both have to be inside and unprotected.
    #[cfg(unix)]
    #[test]
    fn a_path_is_judged_as_written_and_as_resolved() {
        use std::os::unix::fs::symlink;
        let (d, cwd, _) = project();
        let root = Path::new(&cwd);
        std::fs::create_dir_all(root.join("tools/claude")).unwrap();
        symlink("tools/claude", root.join(".claude")).unwrap();
        symlink("src/main.rs", root.join(".env")).unwrap();
        symlink("src", root.join("code")).unwrap();
        symlink(root.join("src"), d.join("way-in")).unwrap();
        symlink(root, d.join("alias")).unwrap();
        let alias = d.join("alias").to_string_lossy().into_owned();
        let way_in = d.join("way-in/main.rs").to_string_lossy().into_owned();
        let mut wrong = Vec::new();
        for (cwd, path, want) in [
            (&cwd, ".claude/settings.json", Class::Outside),
            (&cwd, "src/../.claude/settings.json", Class::Outside),
            (&cwd, &format!("{cwd}/.claude/new.json"), Class::Outside),
            (&cwd, &format!("{alias}/.claude/settings.json"), Class::Outside),
            (&alias, ".claude/settings.json", Class::Outside),
            (&cwd, ".env", Class::Outside),
            (&cwd, way_in.as_str(), Class::Outside),
            // Links inside the project, and a project folder that is itself reached through one.
            (&cwd, "code/main.rs", Class::ProjectEdit),
            (&cwd, "tools/claude/settings.json", Class::ProjectEdit),
            (&cwd, "src/new/../main.rs", Class::ProjectEdit),
            (&cwd, &format!("{alias}/src/main.rs"), Class::ProjectEdit),
            (&alias, "src/main.rs", Class::ProjectEdit),
            (&alias, &format!("{alias}/src/new.rs"), Class::ProjectEdit),
            (&alias, &format!("{cwd}/src/main.rs"), Class::ProjectEdit),
        ] {
            let got = classify(&edit(path), &claude_opts(), cwd);
            if got != want {
                wrong.push(format!("{path} in {cwd}: {got:?}, want {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `..` after a folder that is not there yet, or after a link: the place the system goes to and the
    /// place the path names as text both have to be inside.
    #[cfg(unix)]
    #[test]
    fn a_path_with_parent_steps_is_judged_at_every_place_it_can_mean() {
        use std::os::unix::fs::symlink;
        let (d, cwd, outside) = project();
        let root = Path::new(&cwd);
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        symlink("src/deep", root.join("code")).unwrap();
        symlink(".git", root.join("internals")).unwrap();
        symlink(&outside, root.join("src/away")).unwrap();
        std::fs::create_dir_all(d.join("links")).unwrap();
        symlink(root, d.join("links/alias")).unwrap();
        symlink("..", outside.join("up")).unwrap();
        let other_case = d.join("missing/../PROJ/src/new.rs").to_string_lossy().into_owned();
        let alias = d.join("links/alias").to_string_lossy().into_owned();
        let mut wrong = Vec::new();
        for cwd in [&cwd, &alias] {
            for (path, want) in [
                ("missing/../out/x", Class::Outside),
                ("code/../out/x", Class::Outside),
                ("code/../missing/../away/x", Class::Outside),
                ("missing/../internals/x", Class::Outside),
                ("code/../internals/x", Class::Outside),
                ("missing/../out/../x", Class::Outside),
                ("missing/../out/new/../../x", Class::Outside),
                // The project folder by another name than a link to it.
                ("missing/../../PROJ/src/a.rs", Class::Outside),
                ("missing/../../elsewhere/up/proj/src/a.rs", Class::Outside),
                ("src/new/../main.rs", Class::ProjectEdit),
                ("missing/../src/main.rs", Class::ProjectEdit),
                ("missing/../code/new.rs", Class::ProjectEdit),
                ("code/../main.rs", Class::ProjectEdit),
            ] {
                for path in [path.to_owned(), format!("{cwd}/{path}")] {
                    let got = classify(&edit(&path), &claude_opts(), cwd);
                    if got != want {
                        wrong.push(format!("{path} in {cwd}: {got:?}, want {want:?}"));
                    }
                }
            }
        }
        let got = classify(&edit(&other_case), &claude_opts(), &cwd);
        if got != Class::Outside {
            wrong.push(format!("{other_case}: {got:?}"));
        }
        // As text this starts from the folder the project was opened as, not from the one it links to.
        let got = classify(&edit("../proj/src/main.rs"), &claude_opts(), &alias);
        if got != Class::Outside {
            wrong.push(format!("../proj/src/main.rs in {alias}: {got:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An empty path names nothing, and a path field that holds no text can't be judged.
    #[test]
    fn empty_and_unreadable_path_fields() {
        let (_d, cwd, _) = project();
        let c = |tc: Value| classify(&tc, &claude_opts(), &cwd);
        let mut wrong = Vec::new();
        for kind in ["edit", "move", "delete"] {
            for tc in [
                json!({ "kind": kind, "locations": [{ "path": "" }] }),
                json!({ "kind": kind, "rawInput": { "paths": [""] } }),
                json!({ "kind": kind, "rawInput": { "path": "" } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }, { "path": 1 }] }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "rawInput": { "newPath": ["src/c"] } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "rawInput": { "directory": {} } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "rawInput": { "paths": "src/c" } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "rawInput": { "paths": [3] } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "rawInput": { "paths": [{ "path": 3 }] } }),
                json!({ "kind": kind, "locations": [{ "path": "src/a" }, { "path": "src/b" }], "content": [{ "type": "diff", "path": 3 }] }),
            ] {
                let got = c(tc.clone());
                if got != Class::Unknown {
                    wrong.push(format!("{tc}: {got:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        let nulls = json!({ "kind": "edit", "locations": [{ "path": "src/a" }], "rawInput": { "path": null, "newPath": "", "paths": null, "files": null, "changes": null, "uri": "" } });
        assert_eq!(c(nulls), Class::ProjectEdit);
        assert_eq!(c(json!({ "kind": "read", "locations": [{ "path": "" }] })), Class::Read);
    }

    /// Longer than any path the system takes: not judged, so not inside.
    #[test]
    fn a_path_longer_than_4096_bytes_cannot_be_read() {
        let (_d, cwd, _) = project();
        let long = |len: usize| "./".repeat(len / 2 - 1) + "ab";
        assert_eq!(all_inside(&cwd, &[long(4096)]), Some(true));
        assert_eq!(all_inside(&cwd, &["src/a".to_owned(), long(4098)]), None);
        assert_eq!(classify(&edit(&long(4098)), &claude_opts(), &cwd), Class::Unknown);
    }

    /// A URL or a web search title makes a read or search a web call, also next to a path.
    #[test]
    fn a_web_call_that_names_a_path_is_still_a_web_call() {
        let (_d, cwd, outside) = project();
        let c = |kind: &str, title: &str, path: &str, raw: Value| {
            classify(&json!({ "kind": kind, "title": title, "locations": [{ "path": path }], "rawInput": raw }), &claude_opts(), &cwd)
        };
        let out = outside.to_string_lossy();
        for kind in ["read", "search"] {
            assert_eq!(c(kind, "Read", "src/main.rs", json!({ "url": "https://x" })), Class::Network);
            assert_eq!(c(kind, "Web Search: acp", "src/main.rs", json!({})), Class::Network);
            assert_eq!(c(kind, "Read", &out, json!({ "url": "https://x" })), Class::Outside);
            assert_eq!(c(kind, "Grep", "src", json!({ "searchTerm": "x" })), Class::Read, "a local search");
        }
    }

    /// A worktree under a protected folder is a project like any other.
    #[test]
    fn a_worktree_under_a_protected_folder_is_a_project() {
        let (_d, cwd, _) = project();
        let wt = Path::new(&cwd).join(".claude/worktrees/a");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        let wt = wt.to_string_lossy().into_owned();
        for path in ["src/a.rs".to_owned(), format!("{wt}/src/a.rs")] {
            assert_eq!(classify(&edit(&path), &claude_opts(), &wt), Class::ProjectEdit, "{path}");
        }
        assert_eq!(classify(&edit(&format!("{wt}/.claude/a")), &claude_opts(), &wt), Class::Outside);
        assert_eq!(classify(&edit(&format!("{cwd}/src/main.rs")), &claude_opts(), &wt), Class::Outside);
    }

    /// Rules for commands, web access and tools without paths don't depend on a path class.
    #[test]
    fn saved_rules_without_paths_still_apply() {
        let (_d, cwd, outside) = project();
        let opts = claude_opts();
        let mut located = exec("cargo test --lib");
        located["locations"] = json!([{ "path": outside.to_string_lossy() }]);
        for (r, tc) in [
            (rule(&cwd, "execute", "cargo test"), exec("cargo test --lib")),
            (rule(&cwd, "execute", "cargo test"), located),
            (rule("*", "execute", ""), exec("ls")),
            (rule(&cwd, "fetch", ""), json!({ "kind": "fetch", "rawInput": { "url": "https://x" } })),
            (rule(&cwd, "search", ""), json!({ "kind": "search", "title": "Web Search: acp", "rawInput": { "searchTerm": "acp" } })),
            (rule(&cwd, "other", ""), json!({ "kind": "other", "title": "mcp tool" })),
        ] {
            assert!(decide("default", &[r], &cwd, &tc, &opts).is_some(), "{tc}");
        }
    }

    /// `call` with the fields of `more`: a list goes after the call's own, anything else replaces it.
    fn with(call: &Value, more: &Value) -> Value {
        let mut call = call.clone();
        for (key, value) in more.as_object().unwrap() {
            match (call[key].as_array_mut(), value.as_array()) {
                (Some(own), Some(more)) => own.extend(more.iter().cloned()),
                _ => call[key] = value.clone(),
            }
        }
        call
    }

    /// Calls that are fine as they are: one with diffs and a location, and one with locations only.
    fn plain_calls(kind: &str) -> [Value; 2] {
        let diff = |path: &str| json!({ "type": "diff", "path": path, "oldText": "a", "newText": "b" });
        [
            json!({ "kind": kind, "title": "Call", "content": [diff("src/a.rs"), diff("src/b.rs")], "locations": [{ "path": "src/a.rs" }] }),
            json!({ "kind": kind, "title": "Call", "locations": [{ "path": "src/a.rs" }, { "path": "src/b.rs" }] }),
        ]
    }

    /// Whether a mode or a matching saved rule answers the call without asking.
    fn answered(cwd: &str, call: &Value) -> bool {
        let rules = [rule(cwd, call["kind"].as_str().unwrap(), "")];
        decide("auto", &[], cwd, call, &claude_opts()).is_some() || decide("default", &rules, cwd, call, &claude_opts()).is_some()
    }

    #[test]
    fn a_file_change_with_a_malformed_shape_asks() {
        let (_d, cwd, _) = project();
        let mut wrong = Vec::new();
        for kind in ["edit", "move", "delete"] {
            for call in plain_calls(kind) {
                assert!(answered(&cwd, &call), "the control: {call}");
                for (name, shape) in cases::malformed().into_iter().chain(cases::wrong_types()) {
                    let call = with(&call, &shape);
                    let got = classify(&call, &claude_opts(), &cwd);
                    if got != Class::Unknown || answered(&cwd, &call) {
                        wrong.push(format!("{kind} {name}: {got:?} {call}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    }

    /// `uri`, `file`, `files` and `changes` are judged, and never make a call one that names its file.
    #[test]
    fn a_file_change_is_judged_by_its_file_lists_too() {
        let (_d, cwd, outside) = project();
        let out = outside.join("x").to_string_lossy().into_owned();
        let mut wrong = Vec::new();
        for kind in ["edit", "move", "delete"] {
            for call in plain_calls(kind) {
                let plain = classify(&call, &claude_opts(), &cwd);
                for path in [out.as_str(), ".git/config", "src/lib.rs"] {
                    for (name, shape) in cases::file_lists(path) {
                        let call = with(&call, &shape);
                        let got = classify(&call, &claude_opts(), &cwd);
                        let inside = path == "src/lib.rs";
                        if got != if inside { plain } else { Class::Outside } || answered(&cwd, &call) != inside {
                            wrong.push(format!("{kind} {name} {path}: {got:?}"));
                        }
                    }
                }
            }
            for (name, shape) in cases::file_lists("src/lib.rs").into_iter().filter(|(_, s)| s["rawInput"]["paths"].is_null()) {
                let call = with(&json!({ "kind": kind, "title": "Call" }), &shape);
                assert_eq!(classify(&call, &claude_opts(), &cwd), Class::Unknown, "{kind} {name} alone");
            }
        }
        assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    }

    #[test]
    fn a_uri_is_judged_by_the_file_it_opens() {
        use Class::{Outside, ProjectEdit, Unknown};
        let (_d, cwd, _) = project();
        let root = url::Url::from_file_path(&cwd).unwrap();
        let mut wrong = Vec::new();
        // The URI, its class off Windows, its class on Windows.
        for (uri, unix, windows) in [
            // Windows: the URI as written is judged too, and its `C:` reads as a name with a stream.
            (format!("{root}/src/lib.rs"), ProjectEdit, Outside),
            (format!("{root}/src/a%20b.rs"), ProjectEdit, Outside),
            ("src/lib.rs".to_owned(), ProjectEdit, ProjectEdit),
            (format!("{root}/%2egit/config"), Outside, Outside),
            (format!("{root}/src/..%2f..%2felsewhere/x"), Outside, Outside),
            // Windows: without a drive the URI opens no file, so it can't be judged.
            ("file:/etc/hosts".to_owned(), Outside, Unknown),
            ("FILE:///etc/hosts".to_owned(), Outside, Unknown),
            ("https://example.test/a".to_owned(), Unknown, Unknown),
        ] {
            let want = if cfg!(windows) { windows } else { unix };
            for raw in [json!({ "uri": uri }), json!({ "files": [{ "uri": uri }] })] {
                let got = classify(&with(&edit("src/a.rs"), &json!({ "rawInput": raw })), &claude_opts(), &cwd);
                if got != want {
                    wrong.push(format!("{raw}: {got:?}, want {want:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_read_that_cannot_be_judged_asks() {
        let (_d, cwd, outside) = project();
        let out = outside.join("x").to_string_lossy().into_owned();
        let mut wrong = Vec::new();
        for kind in ["read", "search"] {
            for call in [json!({ "kind": kind, "title": "Read", "locations": [{ "path": "src/a.rs" }] }), json!({ "kind": kind, "title": "Read" })] {
                let mut asks: Vec<(String, Value)> = [
                    json!({ "rawInput": ["/x"] }), json!({ "rawInput": "{}" }), json!({ "rawInput": 3 }),
                    json!({ "locations": "src/a.rs" }), json!({ "locations": {} }), json!({ "locations": [3] }), json!({ "locations": [{}] }),
                    json!({ "rawInput": { "path": 3 } }), json!({ "rawInput": { "paths": "src" } }), json!({ "rawInput": { "directory": [] } }),
                    json!({ "rawInput": { "path": ["/x"], "url": "https://x" } }),
                ].into_iter().map(|shape| ("shape".to_owned(), shape)).collect();
                asks.extend(cases::wrong_types().into_iter().filter(|(name, _)| !name.contains("changes")));
                asks.extend(cases::file_lists(&out).into_iter().filter(|(name, _)| !name.contains("changes")));
                for (name, shape) in asks {
                    let call = with(&call, &shape);
                    let got = classify(&call, &claude_opts(), &cwd);
                    if got != Class::Outside || answered(&cwd, &call) {
                        wrong.push(format!("{kind} {name}: {got:?} {call}"));
                    }
                }
                for (name, shape) in cases::file_lists("src/lib.rs") {
                    assert_eq!(classify(&with(&call, &shape), &claude_opts(), &cwd), Class::Read, "{kind} {name}: inside");
                }
                // A word next to a read that `changes` can be.
                assert_eq!(classify(&with(&call, &json!({ "rawInput": { "changes": "staged" } })), &claude_opts(), &cwd), Class::Read);
                assert_eq!(classify(&with(&call, &json!({ "rawInput": { "url": "https://x" } })), &claude_opts(), &cwd), Class::Network);
            }
        }
        assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    }

    /// An edit that names its files only in diffs.
    fn diffs_only(paths: &[Value]) -> Value {
        let content: Vec<Value> = paths.iter().map(|p| json!({ "type": "diff", "path": p, "oldText": "a", "newText": "b" })).collect();
        json!({ "kind": "edit", "title": "Edit files", "content": content })
    }

    #[test]
    fn diff_only_edit_inside_the_project_asks() {
        let (_d, cwd, _) = project();
        let call = diffs_only(&[json!("src/main.rs"), json!(format!("{cwd}/src/new.rs"))]);
        assert_eq!(classify(&call, &claude_opts(), &cwd), Class::Unknown);
        assert!(!answered(&cwd, &call), "in Auto edits or by a saved rule");
    }

    /// Diffs alone name no file, for no kind and for one of Patchbay's own team workers too.
    #[test]
    fn no_call_names_its_files_in_diffs_alone() {
        let (_d, cwd, _) = project();
        let call = diffs_only(&[json!("src/a.rs"), json!("src/b.rs")]);
        assert!(native_worker_must_ask(&call, &claude_opts(), &cwd));
        assert!(!native_worker_must_ask(&with(&call, &json!({ "locations": [{ "path": "src/a.rs" }] })), &claude_opts(), &cwd));
        for kind in ["edit", "move", "delete"] {
            let call = with(&call, &json!({ "kind": kind }));
            assert_eq!(classify(&call, &claude_opts(), &cwd), Class::Unknown, "{kind}");
            assert!(!answered(&cwd, &call), "{kind}");
        }
        let search = with(&call, &json!({ "kind": "search", "rawInput": { "searchTerm": "x" } }));
        assert_eq!(classify(&search, &claude_opts(), &cwd), Class::Network);
    }

    #[test]
    fn diff_only_edit_asks_unless_every_diff_path_is_read() {
        let (_d, cwd, outside) = project();
        let out = json!(outside.join("x"));
        for paths in [[json!("src/a.rs"), out.clone()], [out, json!("src/a.rs")], [json!("src/a.rs"), json!(3)], [json!("src/a.rs"), json!(null)]] {
            assert!(!answered(&cwd, &diffs_only(&paths)), "{paths:?}");
        }
    }

    #[test]
    fn diff_only_edit_outside_the_project_asks() {
        let (_d, cwd, _) = project();
        let mut paths = vec!["../elsewhere/x", "src/../../elsewhere/x"];
        if cfg!(unix) {
            paths.push("out/x");
        }
        for path in paths {
            let call = diffs_only(&[json!(path)]);
            assert_eq!(classify(&call, &claude_opts(), &cwd), Class::Outside, "{path}");
            assert!(!answered(&cwd, &call), "{path}");
        }
    }

    #[test]
    fn diff_only_edit_of_a_protected_path_asks() {
        let (_d, cwd, _) = project();
        for path in [".git/hooks/pre-commit", ".claude/settings.json", ".env"] {
            assert!(!answered(&cwd, &diffs_only(&[json!(path)])), "{path}");
        }
    }

    #[test]
    fn diff_only_edit_with_another_unreadable_part_asks() {
        let (_d, cwd, _) = project();
        let call = diffs_only(&[json!("src/a.rs")]);
        for more in [json!({ "rawInput": ["x"] }), json!({ "locations": [{}] }), json!({ "rawInput": { "files": 3 } }), json!({ "rawInput": { "path": 3 } })] {
            assert!(!answered(&cwd, &with(&call, &more)), "{more}");
        }
    }

    #[test]
    fn diff_only_edit_without_a_readable_path_asks() {
        let (_d, cwd, _) = project();
        let no_diff = json!([{ "type": "content", "content": { "type": "text", "text": "src/a.rs" } }]);
        for call in [diffs_only(&[]), diffs_only(&[json!(null)]), diffs_only(&[json!("")]), json!({ "kind": "edit", "title": "Edit", "content": no_diff })] {
            assert_eq!(classify(&call, &claude_opts(), &cwd), Class::Unknown, "{call}");
            assert!(!answered(&cwd, &call), "{call}");
        }
    }
}

/// Compares this classifier with the one it replaced: the change may only add questions. Everything the
/// old one asked about still asks, except for a path that goes through a link to the project folder itself.
#[cfg(all(test, unix))]
mod against_the_old_classifier {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    /// The old classifier: the functions below are the text of `src-tauri/src/code/permissions.rs` at commit
    /// fbda5973b3f7021f398bba779c4e457dc4b29643 (staging before this change), copied by a script, indented,
    /// and with `paths_of` and `all_inside` made visible to the tests. The helpers they call (`command_of`, `find`, `rule_matches`, `allow_option`, `describe`,
    /// `mode_label`, `mode_allows`, `protected`, `agent_config_path`, `same_component`, `is_decision` and
    /// `Class`) are the current ones, which this change left as they were. Don't update the copy.
    mod old {
        use super::super::*;

        /// Hard floor for the native team worker, before saved rules or approval mode can answer.
        /// Team-tool nonce matches are checked by the caller first and remain the sole exemption.
        pub fn native_worker_must_ask(tool_call: &Value, options: &Value, cwd: &str) -> bool {
            match classify(tool_call, options, cwd) {
                Class::Decision => false,
                Class::Shell | Class::Network | Class::Outside | Class::Unknown => true,
                Class::Read | Class::ProjectEdit | Class::Delete => false,
            }
        }

        /// `p` made absolute against `root`, with symlinks resolved. A path that doesn't exist yet
        /// resolves through its nearest existing ancestor.
        fn resolve(root: &Path, p: &str) -> Option<PathBuf> {
            resolve_with(root, p, &|q: &Path| q.canonicalize())
        }

        /// [`resolve`] with the canonicalizer given, so a test can make it fail the way Windows does.
        fn resolve_with(root: &Path, p: &str, canon: &dyn Fn(&Path) -> std::io::Result<PathBuf>) -> Option<PathBuf> {
            use std::path::Component;
            let p = p.strip_prefix("file://").unwrap_or(p);
            let p = patchbay_agent::normalize_windows_path(Path::new(p));
            let joined = if p.is_absolute() { p.into_owned() } else { root.join(p) };
            let joined = patchbay_agent::normalize_windows_path(&joined);
            let comps: Vec<Component> = joined.components().collect();
            // The longest prefix that exists resolves on disk, symlinks and `..` included; the rest
            // can only be followed by hand.
            for i in (1..=comps.len()).rev() {
                let prefix = comps[..i].iter().collect::<PathBuf>();
                let is_link = std::fs::symlink_metadata(&prefix).is_ok_and(|m| m.file_type().is_symlink());
                // Only "not there" means look at a shorter prefix. Any other failure (Windows' "untrusted mount
                // point" 448 on a link to a share is one) is NOT a reason to re-add the rest by hand and call the
                // path inside the project: it cannot be judged.
                let mut real = match canon(&prefix) {
                    Ok(real) => real,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) && !is_link => continue,
                    Err(_) => return None,
                };
                for c in &comps[i..] {
                    match c {
                        Component::ParentDir => {
                            real.pop();
                        }
                        Component::CurDir => {}
                        c => real.push(c),
                    }
                }
                return Some(real);
            }
            None
        }

        /// Every path a tool call names: its locations and the usual raw input fields.
        pub(super) fn paths_of(tool_call: &Value) -> Vec<String> {
            let mut out: Vec<String> = tool_call["locations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["path"].as_str().map(str::to_owned))
                .collect();
            let raw = &tool_call["rawInput"];
            for key in [
                "path",
                "file_path",
                "filePath",
                "target_file",
                "notebook_path",
                "source",
                "destination",
                "old_path",
                "new_path",
            ] {
                if let Some(s) = raw[key].as_str().filter(|s| !s.is_empty()) {
                    out.push(s.to_owned());
                }
            }
            if let Some(list) = raw["paths"].as_array() {
                out.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            out
        }

        /// Whether every path is inside the project and none is protected; `None` when one can't be read.
        pub(super) fn all_inside(cwd: &str, paths: &[String]) -> Option<bool> {
            #[cfg(windows)]
            if paths.iter().any(|p| patchbay_agent::ambiguous_windows_path(Path::new(p.strip_prefix("file://").unwrap_or(p)))) {
                return Some(false);
            }
            let root = Path::new(cwd).canonicalize().ok()?;
            for p in paths {
                // Before anything is resolved: a path that is, or goes through a link to, another machine's
                // share is outside, and canonicalizing it would connect to that share.
                // The URL as written too: stripping `file://` turns `file://host/share` into a relative name.
                if patchbay_agent::foreign_target(Path::new(cwd), Path::new(p))
                    || patchbay_agent::foreign_target(Path::new(cwd), Path::new(p.strip_prefix("file://").unwrap_or(p)))
                {
                    return Some(false);
                }
                let real = resolve(&root, p)?;
                match real.strip_prefix(&root) {
                    Ok(rel) if !rel.iter().any(|c| c == "..") && !protected(rel) => {}
                    _ => return Some(false),
                }
            }
            Some(true)
        }

        /// Which class a permission request falls in for the session's mode to judge.
        pub fn classify(tool_call: &Value, options: &Value, cwd: &str) -> Class {
            if is_decision(tool_call, options) {
                return Class::Decision;
            }
            let paths = paths_of(tool_call);
            let title = tool_call["title"].as_str().unwrap_or_default().to_ascii_lowercase();
            let kind = tool_call["kind"].as_str().unwrap_or_default();
            match kind {
                "read" | "search" | "think" => {
                    let raw = &tool_call["rawInput"];
                    let web = paths.is_empty()
                        && (title.starts_with("web search") || raw["url"].is_string() || raw["searchTerm"].is_string());
                    if web {
                        Class::Network
                    } else if all_inside(cwd, &paths) == Some(true) {
                        Class::Read
                    } else {
                        Class::Outside
                    }
                }
                "edit" | "move" | "delete" if paths.is_empty() => Class::Unknown,
                "edit" | "move" | "delete" => match all_inside(cwd, &paths) {
                    // Cursor sends deletes as edits titled "Delete …".
                    Some(true) if kind == "delete" || title.starts_with("delete") => Class::Delete,
                    Some(true) => Class::ProjectEdit,
                    Some(false) => Class::Outside,
                    None => Class::Unknown,
                },
                "execute" => Class::Shell,
                "fetch" => Class::Network,
                _ => Class::Unknown,
            }
        }

        /// An automatic answer, if there is one: never for a decision, else a matching saved rule, else
        /// the session's mode. Returns the option to pick and what the UI says about it.
        pub fn decide(
            mode: &str,
            rules: &[PermissionRule],
            cwd: &str,
            tool_call: &Value,
            options: &Value,
        ) -> Option<(String, String)> {
            let class = classify(tool_call, options, cwd);
            if class == Class::Decision {
                return None;
            }
            let option_id = allow_option(options)?;
            if let Some(rule) = find(rules, cwd, tool_call) {
                return Some((option_id, describe(rule)));
            }
            mode_allows(mode, class).then(|| (option_id, format!("{}: {}", mode_label(mode), class.noun())))
        }
    }

    struct Places {
        dir: crate::test_support::TestDir,
        cwd: String,
        /// A link to the project folder, next to it.
        alias: String,
    }

    /// `proj` with links inside it, out of it, back into it and into a protected folder.
    fn places() -> Places {
        let dir = crate::test_support::TestDir::new("pb", "perm-old");
        let root = dir.join("proj");
        for folder in ["src/deep", ".git", ".claude/d", "a", "x"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        for (target, link) in [
            ("src/deep", "code"),
            (".claude/d", "l"),
            ("../../src", ".claude/d/esc"),
            ("../..", ".claude/d/up"),
            ("../a", "x/l"),
            ("../elsewhere", "out"),
            ("../proj/src", "../elsewhere/back"),
            ("..", "../elsewhere/up"),
            ("proj", "../alias"),
        ] {
            symlink(target, root.join(link)).unwrap();
        }
        let text = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (cwd, alias) = (text("proj"), text("alias"));
        Places { dir, cwd, alias }
    }

    fn options() -> Value {
        json!([{ "optionId": "once", "kind": "allow_once" }, { "optionId": "no", "kind": "reject_once" }])
    }

    /// Every place a call can have a path in, with `path` there: a text, or something that is no path.
    fn parts(path: &Value) -> Vec<(String, Value)> {
        let mut out = vec![("locations".to_owned(), json!({ "locations": [{ "path": path }] }))];
        for key in PATH_FIELDS {
            out.push((key.to_string(), json!({ "rawInput": { *key: path } })));
            out.push((format!("paths[].{key}"), json!({ "rawInput": { "paths": [{ *key: path }] } })));
            out.push((format!("files[].{key}"), json!({ "rawInput": { "files": [{ *key: path }] } })));
        }
        let changes = match path.as_str() {
            Some(path) => json!({ path: { "type": "update" } }),
            None => json!({ "src/c.rs": path }),
        };
        out.extend(
            [
                ("paths", json!({ "rawInput": { "paths": [path] } })),
                ("files", json!({ "rawInput": { "files": [path] } })),
                ("paths[].paths", json!({ "rawInput": { "paths": [{ "paths": [path] }] } })),
                ("changes, key", json!({ "rawInput": { "changes": changes } })),
                ("changes, move_path", json!({ "rawInput": { "changes": { "src/c.rs": { "update": { "move_path": path } } } } })),
                ("changes, list", json!({ "rawInput": { "changes": [{ "path": path }] } })),
                ("diff", json!({ "content": [{ "type": "diff", "path": path, "newText": "b" }] })),
            ]
            .map(|(name, part)| (name.to_owned(), part)),
        );
        out
    }

    /// Parts without a path, or with one that can't be read.
    fn other_parts() -> Vec<(String, Value)> {
        [
            ("url", json!({ "rawInput": { "url": "https://x" } })),
            ("searchTerm", json!({ "rawInput": { "searchTerm": "x" } })),
            ("empty location", json!({ "locations": [{ "path": "" }] })),
            ("no location path", json!({ "locations": [{}] })),
            ("path is a number", json!({ "rawInput": { "path": 3 } })),
            ("empty path", json!({ "rawInput": { "path": "" } })),
            ("paths is a text", json!({ "rawInput": { "paths": "src" } })),
            ("text content", json!({ "content": [{ "type": "content", "content": { "type": "text", "text": "x" } }] })),
        ]
        .map(|(name, part)| (name.to_owned(), part))
        .into()
    }

    /// `more` put into `into`: objects by key, lists one after the other, the later text wins.
    fn merge(into: &mut Value, more: &Value) {
        match (into, more) {
            (Value::Object(into), Value::Object(more)) => {
                for (key, value) in more {
                    merge(into.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
            (Value::Array(into), Value::Array(more)) => into.extend(more.iter().cloned()),
            (into, more) => *into = more.clone(),
        }
    }

    #[derive(Default)]
    struct Seen {
        calls: usize,
        linked: usize,
        wrong: Vec<String>,
    }

    impl Seen {
        /// Compares the answers for one call, for each mode, with and without a saved rule and for a worker
        /// on Patchbay's own agent or not.
        fn check(&mut self, places: &Places, name: &str, call: &Value) {
            self.calls += 1;
            let (cwd, options) = (places.cwd.as_str(), options());
            let kind = call["kind"].as_str().unwrap_or_default();
            let rules = [PermissionRule { id: "r".into(), cwd: "*".into(), tool_kind: kind.into(), pattern: String::new(), created_at: 0 }];
            // The call as the old classifier would have to see it to answer it.
            let relinked: Value = serde_json::from_str(&call.to_string().replace("/alias/", "/proj/")).unwrap();
            for native in [false, true] {
                let old_asks = native && old::native_worker_must_ask(call, &options, cwd);
                let new_asks = native && native_worker_must_ask(call, &options, cwd);
                for (mode, rules) in [("default", &[][..]), ("default", &rules), ("auto", &[]), ("auto", &rules), ("always-approve", &[])] {
                    let new = !new_asks && decide(mode, rules, cwd, call, &options).is_some();
                    if !new || !old_asks && old::decide(mode, rules, cwd, call, &options).is_some() {
                        continue;
                    }
                    let old_answers = |call: &Value| {
                        !(native && old::native_worker_must_ask(call, &options, cwd)) && old::decide(mode, rules, cwd, call, &options).is_some()
                    };
                    if relinked != *call && old_answers(&relinked) {
                        self.linked += 1;
                    } else {
                        self.wrong.push(format!("{mode}, rule {}, native {native}, {name}: {call}", !rules.is_empty()));
                    }
                }
            }
        }

        /// [`Seen::check`] where the two could answer differently.
        fn compare(&mut self, places: &Places, name: &str, call: &Value) {
            if Seen::differs(places, call) {
                self.check(places, name, call);
            } else {
                self.calls += 1;
            }
        }

        /// Whether the two could answer the call differently: with the same class the new one only leaves
        /// out saved rules, and what a worker is asked follows from the class.
        fn differs(places: &Places, call: &Value) -> bool {
            let (cwd, options) = (places.cwd.as_str(), options());
            classify(call, &options, cwd) != old::classify(call, &options, cwd)
        }
    }

    const FILE_KINDS: [&str; 6] = ["read", "search", "think", "edit", "move", "delete"];
    /// The titles that a classifier tells apart for a kind.
    fn titles(kind: &str) -> &'static [&'static str] {
        match kind {
            "read" | "search" | "think" => &["Call", "Web Search: x"],
            "edit" | "move" => &["Call", "Delete a"],
            _ => &["Call"],
        }
    }

    const KINDS: [&str; 9] = ["read", "search", "think", "edit", "move", "delete", "execute", "fetch", "other"];

    #[test]
    fn no_call_that_asked_is_answered() {
        let places = places();
        let mut seen = Seen::default();
        // One path in one place, and each of them next to a plain location.
        let around = |rest: &str| places.dir.join(rest).to_string_lossy().into_owned();
        let paths = [
            "src/a.rs".to_owned(),
            ".env".to_owned(),
            "../elsewhere/x".to_owned(),
            "out/x".to_owned(),
            "l/missing/../esc/a.rs".to_owned(),
            "missing/../code/a.rs".to_owned(),
            around("alias/src/a.rs"),
            around("missing/../alias/src/a.rs"),
            around("missing/../alias/.env"),
        ];
        for kind in KINDS {
            for title in titles(kind) {
                for (name, part) in paths.iter().flat_map(|p| parts(&json!(p))).chain(other_parts()) {
                    let mut call = json!({ "kind": kind, "title": title });
                    merge(&mut call, &part);
                    seen.check(&places, &name, &call);
                }
            }
        }
        // Two parts, with paths inside the project.
        let (first, second) = (parts(&json!("src/a.rs")), parts(&json!("src/b.rs")));
        for kind in FILE_KINDS {
            for title in titles(kind) {
                for (i, (a, one)) in first.iter().enumerate() {
                    for (b, two) in second[i..].iter().cloned().chain(other_parts()) {
                        let mut call = json!({ "kind": kind, "title": title });
                        merge(&mut call, one);
                        merge(&mut call, &two);
                        seen.compare(&places, &format!("{a} + {b}"), &call);
                    }
                }
            }
        }
        // Two parts, one with a path inside the project and one with a path that isn't, or with none.
        let bad: Vec<_> = [json!("../elsewhere/x"), json!(".env"), json!(3)].iter().flat_map(parts).collect();
        // For the first one, a part of each sort: which end it is, whether it names the file and the list it is in.
        let sorts = [
            "locations", "path", "absolute_path", "source", "oldPath", "destination", "newPath", "directory", "uri", "paths",
            "paths[].path", "paths[].source", "paths[].destination", "files", "files[].path", "changes, key", "changes, move_path", "diff",
        ];
        let first: Vec<_> = first.iter().filter(|(name, _)| sorts.contains(&name.as_str())).collect();
        assert_eq!(first.len(), sorts.len());
        for kind in FILE_KINDS {
            for (a, one) in &first {
                for (b, two) in &bad {
                    let mut call = json!({ "kind": kind, "title": "Call" });
                    merge(&mut call, one);
                    merge(&mut call, two);
                    seen.compare(&places, &format!("{a} + {b}"), &call);
                }
            }
        }
        // Other names for the project folder after a `..`, and file URLs.
        let more = [
            "missing/../../PROJ/src/a.rs".to_owned(),
            around("missing/../PROJ/src/new.rs"),
            "missing/../../elsewhere/up/proj/src/a.rs".to_owned(),
            format!("file://{}/src/a.rs", places.cwd),
            format!("file://{}", around("elsewhere/x")),
            "file://host/src/a.rs".to_owned(),
            format!("file://{}/%2e%2e/elsewhere/x", places.cwd),
        ];
        for kind in KINDS {
            for title in titles(kind) {
                for (name, part) in more.iter().flat_map(|p| parts(&json!(p))) {
                    let mut call = json!({ "kind": kind, "title": title });
                    merge(&mut call, &part);
                    seen.compare(&places, &name, &call);
                }
            }
        }
        // Kinds that are not the usual ones, or none.
        for kind in [Some("Edit"), Some("write"), Some(""), None] {
            for (name, part) in paths[..3].iter().flat_map(|p| parts(&json!(p))).chain(other_parts()) {
                let mut call = json!({ "title": "Call" });
                if let Some(kind) = kind {
                    call["kind"] = json!(kind);
                }
                merge(&mut call, &part);
                seen.check(&places, &name, &call);
            }
        }
        // Several messages for one call: what the earlier ones named is there too.
        let fine: Vec<_> = [&paths[0], &paths[6]].into_iter().flat_map(|p| parts(&json!(p))).chain(other_parts()).collect();
        for earlier in [
            json!({ "unreadable": false, "paths": [around("elsewhere/x")] }),
            json!({ "unreadable": false, "paths": [".env"] }),
            json!({ "unreadable": true, "paths": [] }),
        ] {
            for kind in KINDS {
                for title in titles(kind) {
                    for (name, part) in &fine {
                        let mut call = json!({ "kind": kind, "title": title, EARLIER: earlier });
                        merge(&mut call, part);
                        seen.compare(&places, &format!("{name}, after {earlier}"), &call);
                    }
                }
            }
        }
        println!("{} calls compared", seen.calls);
        let wrong = seen.wrong.len();
        seen.wrong.truncate(40);
        assert!(wrong == 0, "{wrong} answered that asked before, of {} calls: {:#?}", seen.calls, seen.wrong);
        assert!(seen.linked > 0, "the accepted case is in the table");
    }

    #[test]
    fn no_path_that_was_outside_is_inside() {
        let places = places();
        let mut paths: Vec<String> = Vec::new();
        let names = ["src", "x", "l", "code", "esc", "up", "alias", "missing", "..", "out", "back", ".git", "deep", ".claude", "proj", "PROJ", "elsewhere"];
        let mut middles = vec![String::new()];
        for a in names {
            middles.push(format!("{a}/"));
            for b in names {
                middles.push(format!("{a}/{b}/"));
                for c in ["src", "l", "code", "esc", "up", "alias", "missing", "..", "proj"] {
                    middles.push(format!("{a}/{b}/{c}/"));
                }
            }
        }
        for start in ["", "l/missing/../", "x/l/missing/../../", "x/l/missing/../../../", "missing/../", "missing/../../"] {
            for middle in &middles {
                paths.extend(["f.rs", "config.toml"].map(|leaf| format!("{start}{middle}{leaf}")));
            }
        }
        paths.extend(["x/l/missing/../../code/../config.toml", "x/l/missing/../../code/../../y", "l/missing/../esc/f.rs"].map(str::to_owned));
        paths.extend(["missing/../PROJ/src/new.rs", "missing/../elsewhere/up/proj/src/a.rs"].map(|p| places.dir.join(p).to_string_lossy().into_owned()));
        let (mut wrong, mut linked, mut inside) = (Vec::new(), 0, 0);
        for cwd in [&places.cwd, &places.alias] {
            for path in &paths {
                let one = |path: &str| [path.to_owned()];
                if all_inside(cwd, &one(path)) != Some(true) {
                    continue;
                }
                inside += 1;
                if old::all_inside(cwd, &one(path)) == Some(true) {
                    continue;
                }
                let relinked = path.replace("alias", "proj");
                if relinked != *path && old::all_inside(cwd, &one(&relinked)) == Some(true) {
                    linked += 1;
                } else {
                    wrong.push(format!("{path} in {cwd}"));
                }
            }
        }
        let count = wrong.len();
        wrong.truncate(40);
        assert!(count == 0, "{count} inside that were not, of {inside}: {wrong:#?}");
        assert!(linked > 0 && inside > linked, "the table has both kinds");
    }
}

/// Requests the classifier's tests and those of the ACP client share.
#[cfg(test)]
pub(crate) mod cases {
    use serde_json::{Value, json};

    /// Shapes in which a file change can't be read.
    pub(crate) fn malformed() -> Vec<(String, Value)> {
        [
            json!({ "rawInput": [{ "path": "/x" }] }),
            json!({ "rawInput": "{\"path\":\"/x\"}" }),
            json!({ "rawInput": 3 }),
            json!({ "rawInput": false }),
            json!({ "locations": "/x" }),
            json!({ "locations": { "path": "/x" } }),
            json!({ "content": "/x" }),
            json!({ "content": { "type": "diff", "path": "/x" } }),
            json!({ "locations": ["/x"] }),
            json!({ "locations": [null] }),
            json!({ "locations": [{ "uri": "/x" }] }),
            json!({ "locations": [{ "path": "" }] }),
            json!({ "locations": [{ "path": ["/x"] }] }),
            json!({ "content": [{ "type": "diff", "newText": "b" }] }),
            json!({ "content": [{ "type": "diff", "path": "", "newText": "b" }] }),
            json!({ "content": [{ "type": "diff", "path": { "x": 1 }, "newText": "b" }] }),
            json!({ "content": ["/x"] }),
            json!({ "content": [{ "path": "/x", "newText": "b" }] }),
        ]
        .into_iter()
        .map(|shape| (shape.to_string(), shape))
        .collect()
    }

    /// The same raw input at the top and in an entry of `paths`.
    fn placed(raws: Vec<(String, Value)>) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for (name, raw) in raws {
            let mut entry = raw.clone();
            entry["path"] = json!("src/a.rs");
            out.push((format!("paths[].{name}"), json!({ "rawInput": { "paths": [entry, "src/b.rs"] } })));
            out.push((name, json!({ "rawInput": raw })));
        }
        out
    }

    /// `uri`, `file`, `files` and `changes` holding something that is no path.
    pub(crate) fn wrong_types() -> Vec<(String, Value)> {
        let mut raws = Vec::new();
        for key in ["uri", "file"] {
            raws.extend([json!(3), json!(["/x"]), json!({ "path": "/x" })].map(|v| (key.to_owned(), json!({ key: v }))));
        }
        raws.extend([json!(3), json!("/x"), json!({ "path": "/x" }), json!([3]), json!([null]), json!([{ "name": "/x" }]), json!([{ "path": 3 }])]
            .map(|v| ("files".to_owned(), json!({ "files": v }))));
        raws.extend([json!(3), json!("/x"), json!({ "src/a.rs": "b" }), json!({ "": { "type": "add" } }), json!(["/x"]), json!([{ "type": "add" }]), json!({ "src/a.rs": { "type": "update", "move_path": 3 } })]
            .map(|v| ("changes".to_owned(), json!({ "changes": v }))));
        placed(raws)
    }

    /// `path` in each of those fields, in every shape that is read.
    pub(crate) fn file_lists(path: &str) -> Vec<(String, Value)> {
        placed(
            [
                ("uri", json!({ "uri": path })),
                ("file", json!({ "file": path })),
                ("files, texts", json!({ "files": ["src/a.rs", path] })),
                ("files, objects", json!({ "files": [{ "path": "src/a.rs" }, { "filePath": path }] })),
                ("files, movePath", json!({ "files": [{ "filePath": "src/a.rs", "movePath": path }] })),
                ("changes, keys", json!({ "changes": { "src/a.rs": { "type": "add", "content": "" }, path: { "type": "delete", "content": "" } } })),
                ("changes, move_path", json!({ "changes": { "src/a.rs": { "type": "update", "unified_diff": "", "move_path": path } } })),
                ("changes, nested move_path", json!({ "changes": { "src/a.rs": { "update": { "unified_diff": "", "move_path": path } } } })),
                ("changes, list", json!({ "changes": [{ "path": path, "kind": { "type": "add" }, "diff": "" }] })),
                ("changes, list with move_path", json!({ "changes": [{ "path": "src/a.rs", "kind": { "type": "update", "move_path": path }, "diff": "" }] })),
            ]
            .into_iter()
            .map(|(name, raw)| (name.to_owned(), raw))
            .filter(|(name, _)| !(cfg!(windows) && name == "uri"))
            .collect(),
        )
    }
}
