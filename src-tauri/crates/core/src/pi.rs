//! Read-only Pi 1.3+ default-storage history and conventional context resources.
//! Tree metadata follows Pi's linked entries; accounting deliberately includes all branches.

use crate::agent_context::{AgentContextItem, AgentContextSection};
use crate::ctx::HostCtx;
use crate::sessions::{CodexProjectInfo, SessionInfo};
use crate::time::{iso_to_unix_ms, unix_ms_to_iso};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

const SUMMARY_CACHE_MAX: usize = 512;
type SummaryCache = HashMap<PathBuf, (SystemTime, u64, Option<SessionInfo>)>;

fn summary_cache() -> &'static Mutex<SummaryCache> {
    static CACHE: OnceLock<Mutex<SummaryCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

// Called only for the current scan's confined regular files. The lock protects summaries,
// never file I/O or parsing, and no JSON entry trees survive in the cache.
fn cached_summary(
    path: &Path,
    cache: &Mutex<SummaryCache>,
    load: &mut impl FnMut(&Path) -> Option<SessionInfo>,
) -> Option<SessionInfo> {
    let metadata = fs::metadata(path).ok()?;
    let (modified, len) = (metadata.modified().ok()?, metadata.len());
    if let Ok(cache) = cache.lock() {
        if let Some((t, l, summary)) = cache.get(path) {
            if *t == modified && *l == len {
                return summary.clone();
            }
        }
    }
    let summary = load(path);
    if let Ok(mut cache) = cache.lock() {
        crate::codex::bounded_insert(
            &mut cache,
            SUMMARY_CACHE_MAX,
            path.to_path_buf(),
            (modified, len, summary.clone()),
        );
    }
    summary
}

/// Pi IDs are project-scoped. Windows paths compare by separator/case, Unix paths do not.
/// Used by discovery and the Daemon without changing the LaunchSpec wire contract.
pub fn project_key(cwd: &str) -> String {
    // A leading // is ambiguous on Unix; only the Windows Host treats it as UNC.
    let windows_path = crate::direct_exec::windows_fully_qualified(cwd)
        && (cfg!(windows) || !cwd.starts_with("//"));
    if windows_path {
        cwd.replace('\\', "/").trim_end_matches('/').to_lowercase()
    } else {
        let path = cwd.trim_end_matches('/');
        if path.is_empty() && cwd.starts_with('/') {
            "/".into()
        } else {
            path.to_string()
        }
    }
}

// Check every component below a trusted base, not just the final file. Never descend into
// symlinks (including .pi/agent/sessions itself). Missing components also fail closed.
fn confined(base: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(base) else {
        return false;
    };
    let mut p = base.to_path_buf();
    if !fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink()) {
        return false;
    }
    for c in rel.components() {
        if !matches!(c, std::path::Component::Normal(_)) {
            return false;
        }
        p.push(c);
        if !fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink()) {
            return false;
        }
    }
    true
}

pub fn parse_pi_sessions(ctx: &HostCtx) -> Vec<SessionInfo> {
    parse_pi_sessions_with(ctx, summary_cache(), &mut parse_session)
}

fn parse_pi_sessions_with(
    ctx: &HostCtx,
    cache: &Mutex<SummaryCache>,
    load: &mut impl FnMut(&Path) -> Option<SessionInfo>,
) -> Vec<SessionInfo> {
    let Some(home) = ctx.home().and_then(|p| std::path::absolute(p).ok()) else {
        return vec![];
    };
    let root = home.join(".pi/agent/sessions");
    if !confined(&home, &root) {
        return vec![];
    }
    // Default storage is exactly sessions/<group>/<file>.jsonl; no configuration or
    // parentSession paths are followed. Sort paths so duplicate-file winners are stable.
    let mut files = Vec::new();
    for group in fs::read_dir(&root).ok().into_iter().flatten().flatten() {
        if !group.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for file in fs::read_dir(group.path())
            .ok()
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = file.path();
            if file.file_type().is_ok_and(|t| t.is_file())
                && p.extension().is_some_and(|e| e == "jsonl")
                && confined(&home, &p)
            {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut sessions = BTreeMap::new();
    for p in files {
        if let Some(s) = cached_summary(&p, cache, load) {
            sessions.insert((project_key(&s.project_path), s.id.clone()), s);
        }
    }
    sessions.into_values().collect()
}

pub fn list_pi_projects(ctx: &HostCtx) -> Vec<CodexProjectInfo> {
    let mut projects: BTreeMap<String, CodexProjectInfo> = BTreeMap::new();
    for s in parse_pi_sessions(ctx) {
        let p = projects
            .entry(project_key(&s.project_path))
            .or_insert(CodexProjectInfo {
                path: s.project_path,
                session_count: 0,
                last_active: String::new(),
            });
        p.session_count += 1;
        p.last_active = p.last_active.clone().max(s.timestamp);
    }
    projects.into_values().collect()
}

// ── The session a Pi report names ─────────────────────────────────────────

/// The name of Pi's default session directory for `cwd` (Pi's `getDefaultSessionDirPath`):
/// one leading `/` or `\` dropped, every `/`, `\` and `:` replaced with `-`, wrapped in
/// `--…--`. `cwd` is the resolved path Pi works in; trailing separators are dropped as
/// Node's `path.resolve` drops them (a root stays). Windows verbatim forms (`\\?\C:\…`,
/// `\\?\UNC\server\share\…`), which Rust's canonical paths use, are first written the way
/// Node writes them (`C:\…`, `\\server\share\…`).
pub fn session_dir_name(cwd: &str) -> String {
    let unc;
    let mut p = cwd;
    if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        unc = format!(r"\\{rest}");
        p = &unc;
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        p = rest;
    }
    let trimmed = p.trim_end_matches(['/', '\\']);
    let p = if trimmed.is_empty() {
        &p[..p.len().min(1)]
    } else if trimmed.len() == 2 && trimmed.ends_with(':') && p.len() > 2 {
        // `C:\` stays a root.
        &p[..3]
    } else {
        trimmed
    };
    let s = p.strip_prefix(['/', '\\']).unwrap_or(p);
    format!("--{}--", s.replace(['/', '\\', ':'], "-"))
}

/// The most of a session file's first lines that is scanned for its header (Pi's limit).
const HEADER_MAX: u64 = 1 << 20;

/// What one lookup may spend: a deadline, directory entries visited and bytes read. The
/// Daemon's final resolve (a Relaunch, a stop) shares one budget across its lookups.
#[derive(Debug, Clone)]
pub struct LookupBudget {
    pub deadline: Option<std::time::Instant>,
    pub entries: usize,
    pub bytes: u64,
}

impl LookupBudget {
    pub fn new(time: std::time::Duration, entries: usize, bytes: u64) -> Self {
        Self {
            deadline: Some(std::time::Instant::now() + time),
            entries,
            bytes,
        }
    }

    /// Spend one directory entry; `false` when the budget is gone.
    fn entry(&mut self) -> bool {
        if self.entries == 0 || self.expired() {
            return false;
        }
        self.entries -= 1;
        true
    }

    fn read(&mut self, n: u64) -> bool {
        if self.bytes < n || self.expired() {
            self.bytes = 0;
            return false;
        }
        self.bytes -= n;
        true
    }

    pub fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
    }
}

impl Default for LookupBudget {
    /// The last-line worker's budget for one lookup.
    fn default() -> Self {
        Self::new(std::time::Duration::from_secs(10), 100_000, 64 << 20)
    }
}

/// Where Pi keeps the session a report names, as far as xshell can tell. Only Pi's
/// default storage (`~/.pi/agent/sessions`) is looked at: `PI_CODING_AGENT_DIR`,
/// `PI_CODING_AGENT_SESSION_DIR` and a `sessionDir` setting are not followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiLookup {
    /// The one regular session file in the Terminal's Project directory whose header names
    /// the session, in the Terminal's working directory: what `pi --session-id` opens there.
    Here(PathBuf),
    /// No file of the Project names it, but a file of another Project's directory does.
    Elsewhere,
    /// Every file of Pi's storage was read and none names it: `pi --session-id` starts it
    /// empty.
    Absent,
    /// Two files of the Project name it: which one Pi opens depends on the directory order.
    Ambiguous,
    /// It cannot be told: storage missing or not plain, a directory that could not be read,
    /// the budget ran out, or no file names it but one could not be told (a symlink or
    /// other non-regular `.jsonl`, an unreadable file, a header not complete within Pi's
    /// scan limit). Such a file does not hide a session that one regular file names.
    Unknown(String),
    /// The file names it but runs in another working directory.
    Invalid(String),
}

/// What the start of a session file says.
enum Header {
    Session(Value),
    /// The first entry is not a session header: Pi takes the file for no session.
    NotSession,
    Unknown(String),
}

/// Look up Pi session `sid` for a Terminal working in `cwd`, the way `pi --session-id`
/// finds it (Pi's `SessionManager.findById`: the header `id` of any `.jsonl` in the
/// Project's session directory), and whether another Project keeps it. The directory is
/// named for the real path of `cwd` (Pi's `process.cwd()`), then for `cwd` as written.
pub fn lookup_session(ctx: &HostCtx, cwd: &str, sid: &str, budget: &mut LookupBudget) -> PiLookup {
    let Some(home) = ctx.home().and_then(|p| std::path::absolute(p).ok()) else {
        return PiLookup::Unknown("no home directory".into());
    };
    let root = home.join(".pi/agent/sessions");
    if !confined(&home, &root) || !root.is_dir() {
        return PiLookup::Unknown("no plain Pi session storage in the home".into());
    }
    let mut names = Vec::new();
    if let Ok(real) = fs::canonicalize(cwd) {
        names.push(session_dir_name(&real.to_string_lossy()));
    }
    let written = session_dir_name(cwd);
    if !names.contains(&written) {
        names.push(written);
    }
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    // A file skipped as unclear (empty, unreadable, a symlink...): Pi skips it too, so it
    // never hides a session found here, but it keeps absence from being proven.
    let mut unclear: Option<String> = None;
    for name in &names {
        let dir = root.join(name);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return PiLookup::Unknown(format!("cannot read {name}: {e}")),
            Ok(m) if !m.is_dir() => {
                return PiLookup::Unknown(format!("the session directory {name} is not plain"))
            }
            Ok(_) => {}
        }
        let r = scan_dir(&root, &dir, budget, &mut |h, path| {
            if h.get("id").and_then(Value::as_str) == Some(sid) {
                let c = h
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                found.push((path.to_path_buf(), c));
            }
            false
        });
        match r {
            Err(why) => return PiLookup::Unknown(why),
            Ok(u) => unclear = unclear.or(u),
        }
    }
    match found.as_slice() {
        [] => {}
        [(path, header_cwd)] => {
            return if same_dir(header_cwd, cwd) {
                PiLookup::Here(path.clone())
            } else {
                PiLookup::Invalid(format!(
                    "its session runs in {header_cwd:?}, the terminal in {cwd:?}"
                ))
            }
        }
        _ => return PiLookup::Ambiguous,
    }
    if let Some(why) = unclear.take() {
        return PiLookup::Unknown(why);
    }
    // Not in the Project: does another Project keep it?
    let groups = match fs::read_dir(&root) {
        Ok(g) => g,
        Err(e) => return PiLookup::Unknown(format!("cannot read the session storage: {e}")),
    };
    for group in groups {
        if !budget.entry() {
            return PiLookup::Unknown("the lookup ran out of time or budget".into());
        }
        let Ok(group) = group else {
            return PiLookup::Unknown("cannot read the session storage".into());
        };
        let gname = group.file_name().to_string_lossy().into_owned();
        if names.contains(&gname) {
            continue;
        }
        match group.file_type() {
            Ok(t) if t.is_dir() => {}
            Ok(t) if t.is_file() => continue,
            _ => {
                unclear.get_or_insert(format!("{gname} in the session storage is not plain"));
                continue;
            }
        }
        let mut elsewhere = false;
        let r = scan_dir(&root, &group.path(), budget, &mut |h, _| {
            elsewhere = h.get("id").and_then(Value::as_str) == Some(sid);
            elsewhere
        });
        match r {
            Err(why) => return PiLookup::Unknown(why),
            Ok(_) if elsewhere => return PiLookup::Elsewhere,
            Ok(u) => unclear = unclear.or(u),
        }
    }
    match unclear {
        Some(why) => PiLookup::Unknown(why),
        None => PiLookup::Absent,
    }
}

/// Read the header of every `.jsonl` in `dir` and hand each session header to `each`; stop
/// early when it returns `true`. `Ok(Some(why))`: a file could not be told (it is skipped,
/// as Pi skips it); `Err`: the directory could not be read or the budget ran out.
fn scan_dir(
    root: &Path,
    dir: &Path,
    budget: &mut LookupBudget,
    each: &mut dyn FnMut(&Value, &Path) -> bool,
) -> Result<Option<String>, String> {
    let mut unclear = None;
    let shown = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {shown}: {e}"))?;
    for entry in entries {
        if !budget.entry() {
            return Err("the lookup ran out of time or budget".into());
        }
        let entry = entry.map_err(|e| format!("cannot read {shown}: {e}"))?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if !file.ends_with(".jsonl") {
            continue;
        }
        match entry.file_type() {
            Ok(t) if t.is_file() => {}
            _ => {
                unclear.get_or_insert(format!("{shown}/{file} is not a regular file"));
                continue;
            }
        }
        let path = entry.path();
        match read_header(root, &path, budget) {
            Header::Session(h) => {
                if each(&h, &path) {
                    return Ok(unclear);
                }
            }
            Header::NotSession => {}
            Header::Unknown(why) if budget.expired() || budget.bytes == 0 => {
                return Err(format!("{shown}/{file}: {why}"))
            }
            Header::Unknown(why) => {
                unclear.get_or_insert(format!("{shown}/{file}: {why}"));
            }
        }
    }
    Ok(unclear)
}

/// The header of session file `path` inside `root`, as Pi reads it (`readSessionHeader`):
/// blank lines and lines that are not JSON (or are a falsy JSON value) are skipped; the
/// first parsed entry is the header when it is a `session` with a string id. Within
/// [`HEADER_MAX`] bytes; a file that ends before any entry is not complete yet.
fn read_header(root: &Path, path: &Path, budget: &mut LookupBudget) -> Header {
    use std::io::Read;
    let Some(f) = crate::last_line::open_confined(root, path) else {
        return Header::Unknown("cannot be opened inside storage".into());
    };
    let mut r = BufReader::new(f.take(HEADER_MAX + 1));
    let mut scanned = 0u64;
    loop {
        let mut line = Vec::new();
        let n = match r.read_until(b'\n', &mut line) {
            Ok(n) => n as u64,
            Err(e) => return Header::Unknown(format!("cannot be read: {e}")),
        };
        if !budget.read(n) {
            return Header::Unknown("the lookup ran out of time or budget".into());
        }
        if n == 0 {
            return Header::Unknown("no entry yet".into());
        }
        scanned += n;
        let ended = line.last() == Some(&b'\n');
        if scanned > HEADER_MAX {
            return Header::Unknown("no header within Pi's scan limit".into());
        }
        if ended {
            line.pop();
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) if !ended => return Header::Unknown("its first entry is incomplete".into()),
            Err(_) => continue,
        };
        let falsy = match &v {
            Value::Null | Value::Bool(false) => true,
            Value::Number(n) => n.as_f64() == Some(0.0),
            Value::String(s) => s.is_empty(),
            _ => false,
        };
        if falsy {
            continue;
        }
        let session = v.get("type").and_then(Value::as_str) == Some("session")
            && v.get("id").is_some_and(Value::is_string);
        return if session {
            Header::Session(v)
        } else {
            Header::NotSession
        };
    }
}

/// The same directory: the same path, the same Project key, or the same real path.
fn same_dir(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b || project_key(a) == project_key(b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn timestamp(v: &Value) -> Option<u64> {
    v["timestamp"]
        .as_str()
        .and_then(iso_to_unix_ms)
        .or_else(|| {
            // Typed fallback only. Bound untrusted milliseconds before the date formatter.
            v["message"]["timestamp"]
                .as_u64()
                .filter(|ms| *ms <= 253_402_300_799_999)
        })
}

fn usage(v: &Value) -> Option<&Value> {
    match v["type"].as_str()? {
        "message"
            if matches!(
                v["message"]["role"].as_str(),
                Some("assistant" | "toolResult")
            ) =>
        {
            v["message"].get("usage")
        }
        "usage" | "compaction" | "branch_summary" => v.get("usage"),
        _ => None,
    }
}

fn tokens(u: &Value) -> [u64; 4] {
    ["input", "cacheWrite", "cacheRead", "output"].map(|k| u[k].as_u64().unwrap_or(0))
}

fn text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_session(path: &Path) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let mut header = None;
    let mut name = String::new();
    let mut entries = Vec::new();
    let mut index = HashMap::new();
    let mut leaf = None;
    let mut first_ms = None::<u64>;
    let mut last_ms = None::<u64>;
    for bytes in BufReader::new(file).split(b'\n').map_while(Result::ok) {
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(ms) = timestamp(&v) {
            first_ms = Some(first_ms.map_or(ms, |n| n.min(ms)));
            last_ms = Some(last_ms.map_or(ms, |n| n.max(ms)));
        }
        if v["type"] == "session" {
            if header.is_none()
                && v["version"] == 3
                && v["id"].as_str().is_some_and(|s| !s.is_empty())
                && v["cwd"].as_str().is_some_and(|s| !s.is_empty())
            {
                header = Some(v);
            }
            continue;
        }
        if v["type"] == "session_info" {
            if let Some(n) = v["name"].as_str() {
                name = n.trim().to_string();
            }
        }
        // Linked session_info IS a tree entry and advances the leaf, just like unknown
        // linked entry types. Legacy unlinked metadata updates only the global name.
        if let Some(id) = v["id"].as_str().filter(|s| !s.is_empty()) {
            if v.get("parentId")
                .is_some_and(|p| p.is_null() || p.is_string())
            {
                let id = id.to_string();
                if let Some(&at) = index.get(&id) {
                    entries[at] = v;
                } else {
                    index.insert(id.clone(), entries.len());
                    entries.push(v);
                }
                leaf = Some(id);
            }
        }
    }
    let h = header?;
    let cwd = h["cwd"].as_str()?.to_string();
    let mut s = SessionInfo {
        id: h["id"].as_str()?.to_string(),
        title: String::new(),
        timestamp: last_ms.map(unix_ms_to_iso).unwrap_or_default(),
        message_count: 0,
        project_name: cwd
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .into(),
        project_path: cwd,
        git_branch: String::new(),
        claude_version: String::new(),
        tool_use_count: 0,
        duration_ms: last_ms.unwrap_or(0).saturating_sub(first_ms.unwrap_or(0)),
        model: String::new(),
        context_tokens: 0,
        context_limit: 0,
        cost_usd: 0.0,
        is_authoritative_stats: false,
        daily_cost: BTreeMap::new(),
        rate_limit_5h_pct: None,
        rate_limit_7d_pct: None,
        total_input_tokens: 0,
        total_cache_creation_tokens: 0,
        total_cache_read_tokens: 0,
        total_output_tokens: 0,
        daily_tokens: BTreeMap::new(),
        agent: "pi".into(),
    };
    // Lifetime recorded accounting, once per entry ID, regardless of the active branch.
    for v in &entries {
        let Some(u) = usage(v) else { continue };
        let t = tokens(u);
        s.total_input_tokens = s.total_input_tokens.saturating_add(t[0]);
        s.total_cache_creation_tokens = s.total_cache_creation_tokens.saturating_add(t[1]);
        s.total_cache_read_tokens = s.total_cache_read_tokens.saturating_add(t[2]);
        s.total_output_tokens = s.total_output_tokens.saturating_add(t[3]);
        let cost = u["cost"]["total"]
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(0.0);
        s.cost_usd += cost;
        if let Some(ms) = timestamp(v) {
            let day = unix_ms_to_iso(ms)[..10].to_string();
            *s.daily_cost.entry(day.clone()).or_default() += cost;
            let bucket = s.daily_tokens.entry(day).or_default();
            for (sum, n) in bucket.iter_mut().zip(t) {
                *sum = sum.saturating_add(n);
            }
        }
    }
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    while let Some(id) = leaf {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(&at) = index.get(&id) else { break };
        let v = &entries[at];
        chain.push(v);
        leaf = v["parentId"].as_str().map(str::to_string);
    }
    for v in chain.into_iter().rev() {
        if v["type"] == "model_change" {
            if let Some(m) = v["modelId"].as_str() {
                s.model = m.into();
            }
        }
        if v["type"] != "message" {
            continue;
        }
        let m = &v["message"];
        match m["role"].as_str() {
            Some("user") => {
                s.message_count += 1;
                if s.title.is_empty() {
                    s.title = text(&m["content"]).trim().chars().take(200).collect();
                }
            }
            Some("assistant") => {
                s.message_count += 1;
                if let Some(model) = m["model"].as_str() {
                    s.model = model.into();
                }
                s.tool_use_count += m["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "toolCall")
                    .count();
                // Only a main assistant's prompt usage is current context. No price/window
                // estimates, no reasoning or cacheWrite1h subsets added again.
                s.context_tokens = 0;
                if let Some(u) = m.get("usage") {
                    let t = tokens(u);
                    s.context_tokens = t[0].saturating_add(t[1]).saturating_add(t[2]);
                }
            }
            _ => {}
        }
    }
    if !name.is_empty() {
        s.title = name;
    }
    if s.title.is_empty() {
        s.title = "New Pi session".into();
    }
    Some(s)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PiContext {
    pub present: bool,
    pub sections: Vec<AgentContextSection>,
}

/// Names/files only: not Pi's resolved package loadout, config values or extension output.
pub fn get_pi_context(ctx: &HostCtx, project_path: String) -> PiContext {
    let mut result = PiContext {
        present: false,
        sections: Vec::new(),
    };
    let project = PathBuf::from(project_path);
    let mut roots = Vec::new();
    if let Some(home) = ctx.home() {
        let global = home.join(".pi/agent");
        if confined(home, &global) {
            roots.push((global, "Global"));
        }
    }
    if project.is_absolute() && confined(&project, &project) {
        roots.push((project, "Project"));
    }
    for (base, scope) in roots {
        let resources = if scope == "Project" {
            base.join(".pi")
        } else {
            base.clone()
        };
        result.present |= confined(&base, &resources) && resources.is_dir();
        let mut instructions = Vec::new();
        let variants = if confined(&base, &base.join("AGENTS.override.md")) {
            vec!["AGENTS.override.md"]
        } else {
            vec!["AGENTS.md", "AGENTS.MD", "CLAUDE.md", "CLAUDE.MD"]
        };
        for name in variants {
            add_resource(&base, &base.join(name), scope, &mut instructions);
        }
        for name in ["SYSTEM.md", "APPEND_SYSTEM.md"] {
            add_resource(&base, &resources.join(name), scope, &mut instructions);
        }
        // Case-insensitive volumes can resolve two spelling variants to one file.
        // File identity also preserves genuinely distinct case-sensitive Unix files;
        // different logical names (e.g. SYSTEM.md) retain their separate roles.
        let mut instruction_files = HashSet::new();
        instructions.retain(|item| {
            crate::last_line::open_confined(&base, Path::new(&item.path))
                .and_then(|file| crate::last_line::file_id(&file))
                .is_none_or(|identity| {
                    instruction_files.insert((item.name.to_lowercase(), identity))
                })
        });
        if !instructions.is_empty() {
            result.sections.push(AgentContextSection {
                title: format!("{scope} instructions"),
                items: instructions,
            });
        }
        for (dir, title) in [
            ("skills", "skills"),
            ("prompts", "prompts"),
            ("extensions", "extensions"),
        ] {
            let mut items = Vec::new();
            let root = resources.join(dir);
            if !confined(&base, &root) {
                continue;
            }
            let mut stack = vec![(root, 0)];
            let mut budget = 4096usize;
            while let Some((p, depth)) = stack.pop() {
                let mut children: Vec<_> = fs::read_dir(&p)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .take(budget)
                    .collect();
                children.sort_by_key(|e| e.path());
                for e in children {
                    if budget == 0 {
                        break;
                    }
                    budget -= 1;
                    let p = e.path();
                    let Ok(ft) = e.file_type() else { continue };
                    if ft.is_dir() && depth < 8 {
                        stack.push((p, depth + 1));
                    } else if ft.is_file()
                        && match dir {
                            "skills" => p.file_name().is_some_and(|n| n == "SKILL.md"),
                            "prompts" => p.extension().is_some_and(|e| e == "md"),
                            _ => p.extension().is_some_and(|e| {
                                e == "ts" || e == "js" || e == "mjs" || e == "cjs"
                            }),
                        }
                    {
                        add_resource(&base, &p, scope, &mut items);
                    }
                }
                if budget == 0 {
                    break;
                }
            }
            items.sort_by(|a, b| a.path.cmp(&b.path));
            if !items.is_empty() {
                result.sections.push(AgentContextSection {
                    title: format!("{scope} {title}"),
                    items,
                });
            }
        }
    }
    result.present |= !result.sections.is_empty();
    result
}

fn add_resource(base: &Path, p: &Path, scope: &str, items: &mut Vec<AgentContextItem>) {
    if confined(base, p) && p.is_file() {
        let path = p.to_string_lossy().into_owned();
        // Windows resolves case aliases to one file (AGENTS.md/AGENTS.MD).
        if items
            .iter()
            .any(|item| project_key(&item.path) == project_key(&path))
        {
            return;
        }
        items.push(AgentContextItem {
            name: if p.file_name().is_some_and(|n| n == "SKILL.md") {
                p.parent()
                    .and_then(Path::file_name)
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            } else {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
            detail: format!("{scope} conventional resource"),
            path,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use serde_json::json;

    fn header(cwd: &str, id: &str) -> Value {
        json!({"type":"session", "version":3, "id":id, "cwd":cwd, "timestamp":"2026-01-01T00:00:00Z"})
    }
    fn user(id: &str, parent: Value, content: Value) -> Value {
        json!({"type":"message", "id":id, "parentId":parent, "message":{"role":"user", "content":content}})
    }
    fn assistant(id: &str, parent: Value, model: &str, usage: Value) -> Value {
        json!({"type":"message", "id":id, "parentId":parent,
            "timestamp":"2026-01-02T00:00:00Z", "message":{"role":"assistant", "model":model,
                "content":[{"type":"text", "text":"answer"}, {"type":"toolCall", "id":"call", "name":"read"}], "usage":usage}})
    }
    fn parse(entries: Vec<Value>) -> SessionInfo {
        let fx = Fixture::new();
        let p = fx.write_jsonl("home/.pi/agent/sessions/arbitrary/file.jsonl", &entries);
        parse_session(&p).unwrap()
    }
    fn recorded() -> Value {
        json!({"input":10,"cacheWrite":20,"cacheWrite1h":20,"cacheRead":30,
            "output":40,"reasoning":15,"totalTokens":100,"cost":{"total":0.25}})
    }

    #[test]
    fn pi_active_branch_excludes_abandoned_text() {
        let s = parse(vec![
            header("/work/a", "same"),
            user("a", Value::Null, json!("abandoned")),
            assistant("b", json!("a"), "wrong", recorded()),
            user("c", Value::Null, json!("active")),
            assistant("d", json!("c"), "right", json!({"input":5})),
        ]);
        assert_eq!(s.title, "active");
        assert_eq!(s.model, "right");
        assert_eq!((s.message_count, s.tool_use_count), (2, 1));
        assert_eq!(s.context_tokens, 5);
        assert_eq!(s.total_input_tokens, 15);
    }

    #[test]
    fn pi_linked_session_info_advances_leaf_and_global_blank_name_clears() {
        let entries = vec![
            header("/work/a", "s"),
            user("a", Value::Null, json!("first branch")),
            user("b", Value::Null, json!("second branch")),
            json!({"type":"session_info", "id":"name", "parentId":"a", "name":"Global name"}),
        ];
        let s = parse(entries.clone());
        assert_eq!((s.title.as_str(), s.message_count), ("Global name", 1));
        let mut child = entries.clone();
        child.push(assistant(
            "child",
            json!("name"),
            "child-model",
            Value::Null,
        ));
        let s = parse(child);
        assert_eq!((s.model.as_str(), s.message_count), ("child-model", 2));
        let mut blank = entries;
        blank.push(json!({"type":"session_info", "name":"  "}));
        assert_eq!(parse(blank.clone()).title, "first branch");
        blank.push(json!({"type":"session_info", "name":"Legacy global"}));
        let s = parse(blank);
        assert_eq!((s.title.as_str(), s.message_count), ("Legacy global", 1));
    }

    #[test]
    fn pi_multiple_roots_and_unknown_entries() {
        let s = parse(vec![
            header("/a", "s"),
            user("a", Value::Null, json!("old root")),
            user("b", Value::Null, json!("new root")),
            json!({"type":"future", "id":"x", "parentId":"b"}),
            assistant("c", json!("x"), "new-model", Value::Null),
            json!({"type":"unknown", "data":"not a tree entry"}),
        ]);
        assert_eq!(
            (s.title.as_str(), s.model.as_str()),
            ("new root", "new-model")
        );
        assert_eq!(s.message_count, 2);
    }

    #[test]
    fn pi_missing_parent_cycle_and_truncated_tail() {
        let fx = Fixture::new();
        let p = fx.write_jsonl(
            "home/s.jsonl",
            &[
                header("/a", "s"),
                user("old", Value::Null, json!("abandoned")),
                user("orphan", json!("missing"), json!("orphan")),
            ],
        );
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"\xff\n{\"type\":")
            .unwrap();
        assert_eq!(parse_session(&p).unwrap().title, "orphan");
        let s = parse(vec![
            header("/a", "s"),
            user("a", json!("b"), json!("cycle")),
            assistant("b", json!("a"), "model", Value::Null),
        ]);
        assert_eq!(s.message_count, 2);
        assert_eq!(s.title, "cycle");
        assert_eq!(parse(vec![header("/a", "s")]).title, "New Pi session");
    }

    #[test]
    fn pi_text_blocks_tools_and_model_changes() {
        let s = parse(vec![
            header(r"C:\work\Project", "s"),
            user(
                "a",
                Value::Null,
                json!([{"type":"image", "data":"ignore"}, {"type":"text", "text":"one"}, {"type":"text", "text":"two"}]),
            ),
            assistant("b", json!("a"), "physical", recorded()),
            json!({"type":"message", "id":"c", "parentId":"b", "message":{"role":"toolResult", "isError":true,"content":[{"type":"text","text":"not assistant"}]}}),
            json!({"type":"model_change", "id":"d", "parentId":"c", "modelId":"selected"}),
        ]);
        assert_eq!(
            (s.title.as_str(), s.model.as_str(), s.project_name.as_str()),
            ("one\ntwo", "selected", "Project")
        );
        assert_eq!((s.message_count, s.tool_use_count), (2, 1));
    }

    #[test]
    fn pi_entry_iso_and_message_millisecond_timestamps() {
        let mut a = assistant("b", json!("a"), "model", recorded());
        a["timestamp"] = json!("2026-01-02T01:00:00+02:00");
        let mut b = assistant("c", json!("b"), "model", recorded());
        b["timestamp"] = json!("bad");
        b["message"]["timestamp"] = json!(1_767_312_000_123u64); // Jan 2, 00:00 UTC
        let s = parse(vec![
            header("/a", "s"),
            user("a", Value::Null, json!("hi")),
            a,
            b,
        ]);
        assert_eq!(s.timestamp, "2026-01-02T00:00:00Z");
        assert_eq!(s.duration_ms, 86_400_123);
        assert_eq!(s.daily_tokens["2026-01-01"], [10, 20, 30, 40]);
        assert_eq!(s.daily_tokens["2026-01-02"], [10, 20, 30, 40]);
    }

    #[test]
    fn pi_lifetime_usage_counts_all_recorded_sources_once() {
        let mut entries = vec![
            header("/a", "s"),
            assistant("a", Value::Null, "main", recorded()),
        ];
        // A repeated physical entry is not another charge.
        entries.push(entries[1].clone());
        for (i, ty) in ["usage", "compaction", "branch_summary"].iter().enumerate() {
            entries.push(json!({"type":ty, "id":format!("top{i}"), "parentId":null,
                "timestamp":"2026-01-03T00:00:00Z", "usage":recorded(), "tokensBefore":999999, "fromId":"a"}));
        }
        entries.push(json!({"type":"message", "id":"tool", "parentId":null,
            "message":{"role":"toolResult", "usage":recorded(), "timestamp":1767398400000u64}}));
        let s = parse(entries);
        assert_eq!(
            (
                s.total_input_tokens,
                s.total_cache_creation_tokens,
                s.total_cache_read_tokens,
                s.total_output_tokens
            ),
            (50, 100, 150, 200)
        );
        assert_eq!(s.cost_usd, 1.25);
        assert_eq!(s.daily_cost.values().sum::<f64>(), s.cost_usd);
        assert_eq!(s.context_tokens, 0); // no active main assistant
        assert_eq!(s.model, "");
    }

    #[test]
    fn pi_reasoning_and_cache_write_subsets_not_double_counted() {
        let s = parse(vec![
            header("/a", "s"),
            assistant("a", Value::Null, "m", recorded()),
        ]);
        assert_eq!(s.total_output_tokens, 40);
        assert_eq!(s.total_cache_creation_tokens, 20);
        assert_eq!(s.context_tokens, 60);
    }

    #[test]
    fn pi_recorded_costs_only_and_unknown_context_limit() {
        let s = parse(vec![
            header("/a", "s"),
            assistant(
                "a",
                Value::Null,
                "known-model",
                json!({"input":100000,"output":100}),
            ),
        ]);
        assert_eq!(s.cost_usd, 0.0);
        assert_eq!(s.context_limit, 0);
        assert!(!s.is_authoritative_stats);
        assert_eq!((s.rate_limit_5h_pct, s.rate_limit_7d_pct), (None, None));
    }

    #[test]
    fn pi_summary_cache_reuses_unchanged_summaries_and_none_without_locking_io() {
        let fx = Fixture::new();
        fx.write_jsonl(
            "home/.pi/agent/sessions/group/good.jsonl",
            &[header("/work/a", "s")],
        );
        fx.write("home/.pi/agent/sessions/group/invalid.jsonl", "not JSON\n");
        let cache = Mutex::new(SummaryCache::new());
        let loads = std::cell::Cell::new(0);
        let mut load = |p: &Path| {
            assert!(cache.try_lock().is_ok(), "cache locked across loader I/O");
            loads.set(loads.get() + 1);
            parse_session(p)
        };
        let first = parse_pi_sessions_with(&fx.ctx(), &cache, &mut load);
        assert_eq!(first.len(), 1);
        assert_eq!(loads.get(), 2);
        let second = parse_pi_sessions_with(&fx.ctx(), &cache, &mut load);
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(second).unwrap()
        );
        assert_eq!(loads.get(), 2);
        assert_eq!(cache.lock().unwrap().len(), 2);
        assert!(cache.lock().unwrap().values().any(|(_, _, s)| s.is_none()));
    }

    #[test]
    fn pi_summary_cache_invalidates_append_and_equal_size_rewrite() {
        use std::io::Write;
        use std::time::Duration;
        let fx = Fixture::new();
        let path = fx.write_jsonl(
            "home/.pi/agent/sessions/group/file.jsonl",
            &[header("/work/a", "s")],
        );
        let cache = Mutex::new(SummaryCache::new());
        let loads = std::cell::Cell::new(0);
        let mut load = |p: &Path| {
            loads.set(loads.get() + 1);
            parse_session(p)
        };
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut load)[0].title,
            "New Pi session"
        );
        let original_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            json!({"type":"session_info", "name":"one"})
        )
        .unwrap();
        // Length alone must invalidate even if the timestamp is unchanged.
        fx.set_mtime(&path, original_mtime);
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut load)[0].title,
            "one"
        );
        let old_len = fs::metadata(&path).unwrap().len();
        let rewritten = fs::read_to_string(&path).unwrap().replace("one", "two");
        fs::write(&path, rewritten).unwrap();
        fx.set_mtime(&path, original_mtime + Duration::from_secs(10));
        assert_eq!(fs::metadata(&path).unwrap().len(), old_len);
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut load)[0].title,
            "two"
        );
        assert_eq!(loads.get(), 3);
    }

    #[test]
    fn pi_summary_cache_lists_current_files_and_preserves_duplicate_winner() {
        let fx = Fixture::new();
        let first = fx.write_jsonl(
            "home/.pi/agent/sessions/group/a.jsonl",
            &[
                header("/work/a", "same"),
                json!({"type":"session_info", "name":"first"}),
            ],
        );
        let winner = fx.write_jsonl(
            "home/.pi/agent/sessions/group/z.jsonl",
            &[
                header("/work/a", "same"),
                json!({"type":"session_info", "name":"winner"}),
            ],
        );
        let cache = Mutex::new(SummaryCache::new());
        let loads = std::cell::Cell::new(0);
        let mut load = |p: &Path| {
            loads.set(loads.get() + 1);
            parse_session(p)
        };
        for _ in 0..2 {
            let rows = parse_pi_sessions_with(&fx.ctx(), &cache, &mut load);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].title, "winner");
        }
        assert_eq!(loads.get(), 2);
        fs::remove_file(winner).unwrap();
        let rows = parse_pi_sessions_with(&fx.ctx(), &cache, &mut load);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "first");
        fs::remove_file(first).unwrap();
        assert!(parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).is_empty());
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn pi_summary_cache_is_bounded() {
        let fx = Fixture::new();
        for i in 0..=SUMMARY_CACHE_MAX {
            fx.write_jsonl(
                format!("home/.pi/agent/sessions/group/{i}.jsonl"),
                &[header("/work/a", &format!("s{i}"))],
            );
        }
        let cache = Mutex::new(SummaryCache::new());
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut parse_session).len(),
            SUMMARY_CACHE_MAX + 1
        );
        assert_eq!(cache.lock().unwrap().len(), SUMMARY_CACHE_MAX);
        assert!(cache.lock().unwrap().keys().all(|p| p.is_absolute()));
    }

    #[cfg(unix)]
    #[test]
    fn pi_summary_cache_never_bypasses_confinement() {
        use std::os::unix::fs::symlink;
        let fx = Fixture::new();
        let path = fx.write_jsonl(
            "home/.pi/agent/sessions/group/file.jsonl",
            &[header("/work/a", "s")],
        );
        let cache = Mutex::new(SummaryCache::new());
        let loads = std::cell::Cell::new(0);
        let mut load = |p: &Path| {
            loads.set(loads.get() + 1);
            parse_session(p)
        };
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).len(),
            1
        );
        // Each replacement still resolves to exactly the cached bytes and mtime.
        // A cached summary must not authorize a newly symlinked file or ancestor.
        let outside = fx.dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let moved_file = outside.join("file.jsonl");
        fs::rename(&path, &moved_file).unwrap();
        symlink(&moved_file, &path).unwrap();
        assert!(parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).is_empty());
        fs::remove_file(&path).unwrap();
        fs::rename(&moved_file, &path).unwrap();
        assert_eq!(
            parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).len(),
            1
        );
        let group = path.parent().unwrap();
        let moved_group = outside.join("group");
        fs::rename(group, &moved_group).unwrap();
        symlink(&moved_group, group).unwrap();
        assert!(parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).is_empty());
        fs::remove_file(group).unwrap();
        fs::rename(&moved_group, group).unwrap();
        let root = group.parent().unwrap();
        let moved_root = outside.join("sessions");
        fs::rename(root, &moved_root).unwrap();
        symlink(&moved_root, root).unwrap();
        assert!(parse_pi_sessions_with(&fx.ctx(), &cache, &mut load).is_empty());
        assert_eq!(loads.get(), 1);
    }

    #[test]
    fn pi_only_project_is_discoverable() {
        let fx = Fixture::new();
        fx.write_jsonl(
            "home/.pi/agent/sessions/not-encoded/a.jsonl",
            &[header("/work/pi-only", "custom")],
        );
        fx.write_jsonl(
            "home/.pi/agent/sessions/not-encoded/b.jsonl",
            &[header("/work/other", "custom")],
        );
        fx.write_jsonl(
            "home/.pi/agent/sessions/duplicate/c.jsonl",
            &[header("/work/pi-only", "custom")],
        );
        let projects = list_pi_projects(&fx.ctx());
        assert_eq!(projects.len(), 2);
        assert!(projects.iter().all(|p| p.session_count == 1));
        let rows = crate::sessions::get_sessions(
            &fx.ctx(),
            crate::claude::encode_project_name("/work/pi-only"),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent, "pi");
        assert_eq!(
            crate::sessions::get_all_recent_sessions(&fx.ctx(), 10).len(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn pi_discovery_uses_header_cwd_and_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let fx = Fixture::new();
        let outside = fx.write_jsonl("outside/file.jsonl", &[header("/outside", "bad")]);
        let good = fx.write_jsonl(
            "home/.pi/agent/sessions/wrong-encoded/good.jsonl",
            &[header("/actual/cwd", "good")],
        );
        let root = fx.home().join(".pi/agent/sessions");
        symlink(&outside, root.join("wrong-encoded/link.jsonl")).unwrap();
        symlink(outside.parent().unwrap(), root.join("linked-group")).unwrap();
        let rows = parse_pi_sessions(&fx.ctx());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project_path, "/actual/cwd");
        fs::remove_file(good).unwrap();
        fs::remove_dir_all(root.join("wrong-encoded")).unwrap();
        fs::remove_file(root.join("linked-group")).unwrap();
        fs::remove_dir(&root).unwrap();
        symlink(outside.parent().unwrap(), &root).unwrap();
        assert!(parse_pi_sessions(&fx.ctx()).is_empty());
        fs::remove_file(&root).unwrap();
        fs::remove_dir(root.parent().unwrap()).unwrap();
        symlink(outside.parent().unwrap(), fx.home().join(".pi/agent")).unwrap();
        assert!(parse_pi_sessions(&fx.ctx()).is_empty());
    }

    #[test]
    fn pi_project_keys_preserve_unix_case_and_normalize_windows_spelling() {
        assert_ne!(project_key("/Work/A"), project_key("/work/a"));
        assert_eq!(project_key("/Work/A/"), project_key("/Work/A"));
        assert_eq!(project_key("/"), "/");
        #[cfg(not(windows))]
        assert_ne!(project_key("//Work/A"), project_key("//work/a"));
        assert_eq!(project_key(r"C:\Work\A\"), project_key("c:/work/a"));
        assert_eq!(
            project_key(r"\\Host\Share\A"),
            project_key("//host/share/a")
        );
    }

    #[test]
    fn pi_context_deduplicates_physical_instruction_aliases() {
        let fx = Fixture::new();
        let original = fx.write("home/.pi/agent/AGENTS.md", "instructions");
        let alias = original.with_file_name("AGENTS.MD");
        // Case-sensitive volumes can reproduce a case-insensitive volume's aliases
        // with a hardlink to the same physical file.
        if !alias.exists() {
            fs::hard_link(&original, &alias).unwrap();
        }
        let context = get_pi_context(&fx.ctx(), String::new());
        let items: Vec<_> = context.sections.iter().flat_map(|s| &s.items).collect();
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn pi_context_keeps_distinct_instruction_files_and_roles() {
        let fx = Fixture::new();
        let original = fx.write("home/.pi/agent/AGENTS.md", "instructions");
        let alias = original.with_file_name("AGENTS.MD");
        let case_sensitive = !alias.exists();
        if case_sensitive {
            fs::write(&alias, "distinct instructions").unwrap();
        }
        fs::hard_link(&original, original.with_file_name("APPEND_SYSTEM.md")).unwrap();
        let context = get_pi_context(&fx.ctx(), String::new());
        let items: Vec<_> = context.sections.iter().flat_map(|s| &s.items).collect();
        assert_eq!(items.len(), if case_sensitive { 3 } else { 2 });
        assert!(items.iter().any(|item| item.name == "APPEND_SYSTEM.md"));
    }

    #[cfg(windows)]
    #[test]
    fn pi_context_deduplicates_windows_case_aliases() {
        let fx = Fixture::new();
        fx.write("home/.pi/agent/CLAUDE.md", "instructions");
        let context = get_pi_context(&fx.ctx(), String::new());
        let items: Vec<_> = context.sections.iter().flat_map(|s| &s.items).collect();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "CLAUDE.md");
    }

    #[test]
    fn pi_context_is_conventional_read_only_resources() {
        let fx = Fixture::new();
        fx.write("home/.claude/CLAUDE.md", "not Pi");
        let project = fx.dir.path().join("project");
        fs::create_dir(&project).unwrap();
        assert!(!get_pi_context(&fx.ctx(), project.to_string_lossy().into()).present);
        for (path, content) in [
            ("home/.pi/agent/AGENTS.md", "suppressed"),
            ("home/.pi/agent/AGENTS.override.md", "instructions"),
            ("home/.pi/agent/auth.json", "secret"),
            ("home/.pi/agent/settings.json", "secret"),
            ("home/.pi/agent/skills/test/SKILL.md", "skill"),
            ("home/.pi/agent/prompts/review.md", "prompt"),
            (
                "home/.pi/agent/extensions/a.ts",
                "throw new Error('must not run')",
            ),
            ("project/AGENTS.MD", "project"),
            ("project/.pi/SYSTEM.md", "system"),
            ("project/.pi/APPEND_SYSTEM.md", "append"),
            ("project/.pi/skills/p/SKILL.md", "skill"),
            ("project/.pi/prompts/p.md", "prompt"),
            ("project/.pi/extensions/e/index.js", "extension"),
        ] {
            fx.write(path, content);
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                fx.home().join(".pi/agent/prompts"),
                project.join(".pi/prompts/link"),
            )
            .unwrap();
        }
        let c = get_pi_context(&fx.ctx(), project.to_string_lossy().into());
        assert!(c.present);
        let items: Vec<_> = c.sections.iter().flat_map(|s| &s.items).collect();
        assert_eq!(items.len(), 10);
        assert!(items.iter().all(|i| !["auth.json", "settings.json"]
            .iter()
            .any(|name| i.name.eq_ignore_ascii_case(name))));
        let global_instructions = c
            .sections
            .iter()
            .find(|s| s.title == "Global instructions")
            .unwrap();
        assert_eq!(global_instructions.items.len(), 1);
        assert_eq!(global_instructions.items[0].name, "AGENTS.override.md");
        let path_key = |p: &Path| project_key(&p.to_string_lossy());
        assert_eq!(
            project_key(&global_instructions.items[0].path),
            path_key(&fx.home().join(".pi/agent/AGENTS.override.md"))
        );
        assert!(items
            .iter()
            .all(|i| project_key(&i.path) != path_key(&fx.home().join(".claude/CLAUDE.md"))));
        // The Project's file remains visible even when a case-insensitive volume
        // reports AGENTS.MD through the AGENTS.md spelling alias.
        let project_instruction =
            crate::last_line::open_no_follow(&project.join("AGENTS.MD")).unwrap();
        let project_instruction_id = crate::last_line::file_id(&project_instruction).unwrap();
        assert!(items.iter().any(|item| {
            item.detail.starts_with("Project")
                && crate::last_line::open_no_follow(Path::new(&item.path))
                    .and_then(|file| crate::last_line::file_id(&file))
                    == Some(project_instruction_id)
        }));
        assert_eq!(
            fs::read_to_string(fx.home().join(".pi/agent/auth.json")).unwrap(),
            "secret"
        );
    }

    // ── lookup_session ────────────────────────────────────────────────────

    /// Golden pairs computed with Pi 1.8.0's own `getDefaultSessionDirPath` rule under
    /// Node's `path.posix` and `path.win32`.
    #[test]
    fn pi_session_dir_name_matches_pi() {
        for (cwd, name) in [
            ("/scratch/a b/proj", "--scratch-a b-proj--"),
            ("/a/b/", "--a-b--"),
            ("/", "----"),
            (r"C:\Users\x\proj", "--C--Users-x-proj--"),
            ("C:/Users/x/proj", "--C--Users-x-proj--"),
            (r"C:\Users\x\proj\", "--C--Users-x-proj--"),
            (r"C:\", "--C----"),
            (r"\\server\share\proj", "---server-share-proj--"),
            // Rust's canonical Windows forms are written as Node writes them first.
            (r"\\?\C:\Users\x\proj", "--C--Users-x-proj--"),
            (r"\\?\UNC\server\share\proj", "---server-share-proj--"),
        ] {
            assert_eq!(session_dir_name(cwd), name, "{cwd}");
        }
    }

    const PSID: &str = "01a24af8-817a-754e-8000-000000000001";

    /// A project directory under the fixture and its Pi session directory (relative).
    fn pi_project(fx: &Fixture, name: &str) -> (String, String) {
        let cwd = fx.dir.path().join(name);
        fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.to_string_lossy().into_owned();
        let dir = format!("home/.pi/agent/sessions/{}", session_dir_name(&cwd));
        (cwd, dir)
    }

    fn pi_file(fx: &Fixture, dir: &str, file: &str, header_cwd: &str, id: &str) -> PathBuf {
        fx.write_jsonl(format!("{dir}/{file}"), &[header(header_cwd, id)])
    }

    fn look(fx: &Fixture, cwd: &str) -> PiLookup {
        lookup_session(&fx.ctx(), cwd, PSID, &mut LookupBudget::default())
    }

    #[test]
    fn pi_session_file_found_by_name_and_header() {
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let p = pi_file(
            &fx,
            &dir,
            &format!("2026-01-01T00-00-00-000Z_{PSID}.jsonl"),
            &cwd,
            PSID,
        );
        assert_eq!(look(&fx, &cwd), PiLookup::Here(p));
        // Pi reads the header of any file: a renamed transcript is found too.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let p = pi_file(&fx, &dir, "renamed.jsonl", &cwd, PSID);
        assert_eq!(look(&fx, &cwd), PiLookup::Here(p));
    }

    /// Pi skips leading blank lines, lines that are not JSON and falsy JSON values.
    #[test]
    fn pi_header_reader_skips_what_pi_skips() {
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let h = header(&cwd, PSID);
        let p = fx.write(
            format!("{dir}/a.jsonl"),
            format!("\n  \nnot json\n0\nnull\n{h}\n"),
        );
        assert_eq!(look(&fx, &cwd), PiLookup::Here(p));
        // The first parsed entry is not a header: no session (Pi's rule), so absent.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        fx.write(
            format!("{dir}/a.jsonl"),
            format!("{{\"type\":\"message\"}}\n{h}\n"),
        );
        assert_eq!(look(&fx, &cwd), PiLookup::Absent);
        // A header at the end of the file without a newline counts.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let p = fx.write(format!("{dir}/a.jsonl"), header(&cwd, PSID).to_string());
        assert_eq!(look(&fx, &cwd), PiLookup::Here(p));
    }

    #[test]
    fn pi_session_file_absent_elsewhere_and_unknown() {
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        // No storage at all: cannot be told.
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
        // Storage, no Project directory yet: absent.
        fs::create_dir_all(fx.home().join(".pi/agent/sessions")).unwrap();
        assert_eq!(look(&fx, &cwd), PiLookup::Absent);
        // Other sessions in the Project, none of this id: absent.
        pi_file(&fx, &dir, "a_other.jsonl", &cwd, "other");
        assert_eq!(look(&fx, &cwd), PiLookup::Absent);
        // A file named for it whose header names another id: Pi does not find it either.
        pi_file(&fx, &dir, &format!("x_{PSID}.jsonl"), &cwd, "another");
        assert_eq!(look(&fx, &cwd), PiLookup::Absent);
        // Another Project keeps it, under any name.
        let (other_cwd, other_dir) = pi_project(&fx, "other");
        pi_file(&fx, &other_dir, "renamed.jsonl", &other_cwd, PSID);
        assert_eq!(look(&fx, &cwd), PiLookup::Elsewhere);
    }

    #[test]
    fn pi_session_file_partial_ambiguous_and_budget() {
        // An empty file (Pi may be writing it) or a cut first entry: cannot be told.
        for body in ["", "{\"type\":\"session\",\"id\":"] {
            let fx = Fixture::new();
            let (cwd, dir) = pi_project(&fx, "proj");
            fx.write(format!("{dir}/a.jsonl"), body);
            assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)), "{body:?}");
        }
        // Two files name it.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        pi_file(&fx, &dir, "a.jsonl", &cwd, PSID);
        pi_file(&fx, &dir, "b.jsonl", &cwd, PSID);
        assert_eq!(look(&fx, &cwd), PiLookup::Ambiguous);
        // The budget runs out: cannot be told.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        for i in 0..5 {
            pi_file(&fx, &dir, &format!("{i}.jsonl"), &cwd, &format!("s{i}"));
        }
        let mut few = LookupBudget {
            entries: 3,
            ..Default::default()
        };
        assert!(matches!(
            lookup_session(&fx.ctx(), &cwd, PSID, &mut few),
            PiLookup::Unknown(_)
        ));
        let mut no_bytes = LookupBudget {
            bytes: 10,
            ..Default::default()
        };
        assert!(matches!(
            lookup_session(&fx.ctx(), &cwd, PSID, &mut no_bytes),
            PiLookup::Unknown(_)
        ));
        let mut late = LookupBudget::new(std::time::Duration::ZERO, 100, 1 << 20);
        assert!(matches!(
            lookup_session(&fx.ctx(), &cwd, PSID, &mut late),
            PiLookup::Unknown(_)
        ));
    }

    #[test]
    fn pi_session_file_refuses_other_cwd_and_truncated_header() {
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let (other, _) = pi_project(&fx, "other");
        pi_file(&fx, &dir, &format!("a_{PSID}.jsonl"), &other, PSID);
        assert!(matches!(look(&fx, &cwd), PiLookup::Invalid(_)));
        // A first line longer than Pi's scan limit: cannot be told.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let long = format!(
            r#"{{"type":"session","id":"{PSID}","cwd":{},"pad":"{}"}}"#,
            Value::from(cwd.clone()),
            "x".repeat(HEADER_MAX as usize)
        );
        fx.write(format!("{dir}/a_{PSID}.jsonl"), format!("{long}\n"));
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
    }

    #[cfg(unix)]
    #[test]
    fn pi_session_file_symlinks_cannot_be_told() {
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let real = pi_file(&fx, "elsewhere", "a.jsonl", &cwd, PSID);
        fs::create_dir_all(fx.dir.path().join(&dir)).unwrap();
        // Any name: Pi would follow it.
        std::os::unix::fs::symlink(&real, fx.dir.path().join(&dir).join("renamed.jsonl")).unwrap();
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
        // The Project directory itself a symlink.
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        pi_file(&fx, "real-dir", &format!("a_{PSID}.jsonl"), &cwd, PSID);
        fs::create_dir_all(fx.home().join(".pi/agent/sessions")).unwrap();
        std::os::unix::fs::symlink(fx.dir.path().join("real-dir"), fx.dir.path().join(&dir))
            .unwrap();
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
        // The storage a symlink.
        let fx = Fixture::new();
        let (cwd, _) = pi_project(&fx, "proj");
        fs::create_dir_all(fx.dir.path().join("store")).unwrap();
        fs::create_dir_all(fx.home().join(".pi/agent")).unwrap();
        std::os::unix::fs::symlink(
            fx.dir.path().join("store"),
            fx.home().join(".pi/agent/sessions"),
        )
        .unwrap();
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
    }

    /// Files Pi skips (empty, unreadable, a symlink, a cut first line) never hide a session
    /// that one regular file names; they only keep absence from being proven.
    #[cfg(unix)]
    #[test]
    fn pi_unclear_files_matter_only_for_absence() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new();
        let (cwd, dir) = pi_project(&fx, "proj");
        let real = pi_file(&fx, "elsewhere", "x.jsonl", &cwd, "someone-else");
        fx.write(format!("{dir}/empty.jsonl"), "");
        fx.write(format!("{dir}/cut.jsonl"), "{\"type\":\"session\",\"id\":");
        let locked = fx.write(format!("{dir}/locked.jsonl"), "{}\n");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink(&real, fx.dir.path().join(&dir).join("link.jsonl")).unwrap();
        // No file names it: cannot be told (not absent).
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
        // One regular file names it: found, whatever else is there.
        let p = pi_file(&fx, &dir, "mine.jsonl", &cwd, PSID);
        assert_eq!(look(&fx, &cwd), PiLookup::Here(p));
        // Two still are ambiguous.
        pi_file(&fx, &dir, "copy.jsonl", &cwd, PSID);
        assert_eq!(look(&fx, &cwd), PiLookup::Ambiguous);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        // An unclear file in another Project's directory also keeps absence unproven.
        let fx = Fixture::new();
        let (cwd, _) = pi_project(&fx, "proj");
        let (_, other_dir) = pi_project(&fx, "other");
        fs::create_dir_all(fx.home().join(".pi/agent/sessions")).unwrap();
        assert_eq!(look(&fx, &cwd), PiLookup::Absent);
        fx.write(format!("{other_dir}/empty.jsonl"), "");
        assert!(matches!(look(&fx, &cwd), PiLookup::Unknown(_)));
    }

    #[cfg(unix)]
    #[test]
    fn pi_session_file_finds_canonical_cwd_of_symlinked_project() {
        let fx = Fixture::new();
        let (real, dir) = pi_project(&fx, "proj");
        let link = fx.dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = pi_file(&fx, &dir, &format!("a_{PSID}.jsonl"), &real, PSID);
        assert_eq!(look(&fx, &link.to_string_lossy()), PiLookup::Here(p));
    }
}
