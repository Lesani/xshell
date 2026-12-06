//! The settings of agent sessions (Startup Parameters, Lesani/xshell#141, P-6 to P-8): the
//! pair (skip-permissions, Startup Parameters) per agent session, kept in the state file
//! beside the Terminal records. Opening a session that no Terminal runs starts it with its
//! stored settings, whatever the request carries.
//!
//! Key: the agent and the session id, for Pi also the Project of the working directory (Pi
//! session ids are Project-scoped, as in `Terminal::runs_session`). An entry is written
//! whenever a Terminal that runs a session has its spec applied (open, Relaunch, session
//! link); both settings off removes it. Bounded by entries and bytes, the oldest write
//! evicted first.
//!
//! Lock order: `Daemon.session_settings` is taken only under the registry lock and released
//! before anything else is locked, so a snapshot taken under the registry lock sees
//! Terminals and settings together. A change is staged on a copy and installed only with the
//! snapshot that holds it (`Daemon::commit_record`).

use xshell_core::launch::LaunchSpec;
use xshell_core::startup_params::normalize;
use xshell_core::terminal::state::PersistedSessionSettings;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SessionSettings {
    /// Oldest write first.
    entries: Vec<PersistedSessionSettings>,
    max: usize,
    max_bytes: usize,
}

fn project(agent: &str, cwd: &str) -> String {
    if agent == "pi" {
        xshell_core::pi::project_key(cwd)
    } else {
        String::new()
    }
}

fn same_key(e: &PersistedSessionSettings, agent: &str, sid: &str, cwd: &str) -> bool {
    e.agent == agent && e.session_id == sid && project(agent, &e.cwd) == project(agent, cwd)
}

fn bytes(e: &PersistedSessionSettings) -> usize {
    e.agent.len()
        + e.session_id.len()
        + e.cwd.len()
        + e.startup_parameters.iter().map(String::len).sum::<usize>()
}

/// Why a loaded entry is not one the Daemon could have written, if it is not: its shape, the
/// agent-free entry checks and the agent's own rules (a managed option stored in it would
/// override every open of the session and the planner would refuse each one).
fn invalid(e: &PersistedSessionSettings) -> Option<String> {
    if e.agent.is_empty() || e.session_id.is_empty() {
        return Some("no agent or session id".into());
    }
    if !e.skip_permissions && e.startup_parameters.is_empty() {
        return Some("no settings".into());
    }
    let bin = xshell_core::launch::agent_binary(Some(&e.agent));
    xshell_core::startup_params::words(bin, &e.startup_parameters)
        .err()
        .map(|r| r.to_string())
}

impl SessionSettings {
    pub fn new(max: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            max,
            max_bytes,
        }
    }

    /// The store a state file held: invalid entries dropped, of duplicates the last kept,
    /// then the bound applied.
    pub fn from_loaded(
        entries: Vec<PersistedSessionSettings>,
        max: usize,
        max_bytes: usize,
    ) -> Self {
        let mut s = Self::new(max, max_bytes);
        for e in entries {
            if let Some(why) = invalid(&e) {
                crate::log!(
                    "WARN",
                    "dropping the stored settings of {} session {:?}: {why}",
                    e.agent,
                    e.session_id.chars().take(64).collect::<String>()
                );
                continue;
            }
            s.entries
                .retain(|o| !same_key(o, &e.agent, &e.session_id, &e.cwd));
            s.entries.push(e);
        }
        s.evict();
        s
    }

    pub fn get(&self, agent: &str, sid: &str, cwd: &str) -> Option<&PersistedSessionSettings> {
        self.entries.iter().find(|e| same_key(e, agent, sid, cwd))
    }

    /// Store `spec`'s settings for the session it runs. Raw shells and specs without a
    /// session store nothing. Both off removes the entry; otherwise it is written and moved
    /// to the end, then the oldest entries are evicted while over the bound. Whether
    /// anything changed.
    pub fn remember(&mut self, spec: &LaunchSpec) -> bool {
        let Some((agent, sid)) = spec.agent_session() else {
            return false;
        };
        let skip = spec.skip_permissions == Some(true);
        let params = normalize(spec.startup_parameters.clone()).unwrap_or_default();
        let before = self.entries.clone();
        self.entries.retain(|e| !same_key(e, agent, sid, &spec.cwd));
        if skip || !params.is_empty() {
            self.entries.push(PersistedSessionSettings {
                agent: agent.to_string(),
                session_id: sid.to_string(),
                cwd: spec.cwd.clone(),
                skip_permissions: skip,
                startup_parameters: params,
            });
            self.evict();
        }
        self.entries != before
    }

    fn evict(&mut self) {
        let mut total: usize = self.entries.iter().map(bytes).sum();
        while !self.entries.is_empty() && (self.entries.len() > self.max || total > self.max_bytes)
        {
            total -= bytes(&self.entries.remove(0));
        }
    }

    pub fn list(&self) -> Vec<PersistedSessionSettings> {
        self.entries.clone()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(agent: &str, sid: &str, skip: bool, params: &[&str]) -> LaunchSpec {
        LaunchSpec {
            agent: Some(agent.into()),
            session_id: Some(sid.into()),
            cwd: "/w".into(),
            skip_permissions: skip.then_some(true),
            startup_parameters: (!params.is_empty())
                .then(|| params.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }
    }

    fn sids(s: &SessionSettings) -> Vec<String> {
        s.list().into_iter().map(|e| e.session_id).collect()
    }

    #[test]
    fn remember_upserts_and_moves_to_end() {
        let mut s = SessionSettings::new(10, 1 << 20);
        assert!(s.remember(&spec("claude", "a", true, &[])));
        assert!(s.remember(&spec("codex", "b", false, &["-m o3"])));
        assert!(s.remember(&spec("claude", "a", false, &["--model opus"])));
        assert_eq!(sids(&s), ["b", "a"]);
        let a = s.get("claude", "a", "/w").unwrap();
        assert!(!a.skip_permissions);
        assert_eq!(a.startup_parameters, ["--model opus"]);
        // The same values again change nothing.
        assert!(!s.remember(&spec("claude", "a", false, &["--model opus"])));
    }

    #[test]
    fn remember_off_and_empty_removes() {
        let mut s = SessionSettings::new(10, 1 << 20);
        s.remember(&spec("claude", "a", true, &["--x"]));
        assert!(s.remember(&spec("claude", "a", false, &[])));
        assert!(s.get("claude", "a", "/w").is_none());
        // An empty list counts as none.
        let mut empty = spec("claude", "b", false, &[]);
        empty.startup_parameters = Some(vec![]);
        assert!(!s.remember(&empty));
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn remember_ignores_raw_shells_and_specs_without_session() {
        let mut s = SessionSettings::new(10, 1 << 20);
        let mut raw = spec("claude", "a", true, &["--x"]);
        raw.shell_mode = Some("raw".into());
        assert!(!s.remember(&raw));
        let mut new_chat = spec("codex", "a", true, &["--x"]);
        new_chat.session_id = None;
        assert!(!s.remember(&new_chat));
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn bound_evicts_oldest_write_first_by_count() {
        let mut s = SessionSettings::new(2, 1 << 20);
        for sid in ["a", "b", "c"] {
            s.remember(&spec("claude", sid, true, &[]));
        }
        assert_eq!(sids(&s), ["b", "c"]);
        // Rewriting b makes c the oldest.
        s.remember(&spec("claude", "b", false, &["--m"]));
        s.remember(&spec("claude", "d", true, &[]));
        assert_eq!(sids(&s), ["b", "d"]);
    }

    #[test]
    fn bound_evicts_oldest_write_first_by_bytes() {
        // Each entry: "claude"(6) + sid(1) + "/w"(2) + 10 = 19 bytes.
        let p = "--abcdefgh";
        let mut s = SessionSettings::new(100, 40);
        for sid in ["a", "b", "c"] {
            s.remember(&spec("claude", sid, false, &[p]));
        }
        assert_eq!(sids(&s), ["b", "c"]);
    }

    #[test]
    fn pi_entries_scoped_by_project() {
        let mut s = SessionSettings::new(10, 1 << 20);
        let mut a = spec("pi", "x", false, &["--thinking high"]);
        a.cwd = "/p1".into();
        let mut b = spec("pi", "x", false, &["--thinking low"]);
        b.cwd = "/p2".into();
        s.remember(&a);
        s.remember(&b);
        assert_eq!(s.len(), 2);
        assert_eq!(
            s.get("pi", "x", "/p1").unwrap().startup_parameters,
            ["--thinking high"]
        );
        assert_eq!(
            s.get("pi", "x", "/p2").unwrap().startup_parameters,
            ["--thinking low"]
        );
        // Claude ids are global: another directory is the same session.
        s.remember(&spec("claude", "c", true, &[]));
        assert!(s.get("claude", "c", "/elsewhere").is_some());
    }

    #[test]
    fn from_loaded_drops_invalid_and_keeps_last_duplicate() {
        let e = |sid: &str, skip: bool, params: &[&str]| PersistedSessionSettings {
            agent: "claude".into(),
            session_id: sid.into(),
            cwd: "/w".into(),
            skip_permissions: skip,
            startup_parameters: params.iter().map(|s| s.to_string()).collect(),
        };
        let s = SessionSettings::from_loaded(
            vec![
                e("a", true, &[]),
                e("", true, &[]),
                e("off", false, &[]),
                e("bad", false, &["--x\ty"]),
                // Well-shaped, but a managed option: it would lock the session out.
                e("managed", false, &["--resume other"]),
                e("b", true, &[]),
                e("a", false, &["--model opus"]),
            ],
            10,
            1 << 20,
        );
        assert_eq!(sids(&s), ["b", "a"]);
        assert_eq!(
            s.get("claude", "a", "/w").unwrap().startup_parameters,
            ["--model opus"]
        );
        let bounded = SessionSettings::from_loaded(
            vec![e("a", true, &[]), e("b", true, &[]), e("c", true, &[])],
            2,
            1 << 20,
        );
        assert_eq!(sids(&bounded), ["b", "c"]);
    }
}
