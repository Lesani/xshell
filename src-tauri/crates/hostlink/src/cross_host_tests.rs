//! The sequences of [`super::CrossHost`] against fake Daemons that apply the protocol's own
//! rules (`Revision::check` for conditional writes, `ControlRecord::apply` for Control
//! across Hosts), with faults injected per Host and operation.

use super::*;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use xshell_protocol::agent_control::{Grantor, Link, RemovedLink, RequestedRight, RightRequest};
use xshell_protocol::peer::{ControlHolder, ControlRecord, WriteCheck};

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Refused with this code; nothing applied.
    Refuse(&'static str),
    /// Applied, then the answer was lost.
    LoseAnswer,
}

#[derive(Default)]
struct Daemon {
    key: String,
    online: bool,
    peer: bool,
    terminals: BTreeMap<Uuid, TerminalRights>,
    control: BTreeMap<String, (ControlRecord, u64)>,
    /// What `terminals()` answers instead of the live state (a list from before).
    stale_list: Option<BTreeMap<Uuid, TerminalRights>>,
    /// This Desktop has no list of this Host.
    no_list: bool,
}

#[derive(Default)]
struct Ring {
    daemons: Mutex<BTreeMap<String, Daemon>>,
    faults: Mutex<VecDeque<(String, &'static str, Fault)>>,
    /// (host, op, write id) of every request that reached a Daemon.
    log: Mutex<Vec<(String, String, Option<Uuid>)>>,
}

fn op_name(c: &RightsChange) -> &'static str {
    match c {
        RightsChange::LinkAdd { .. } => "link-add",
        RightsChange::LinkSetAnswer { .. } => "link-set-answer",
        RightsChange::LinkRemove { .. } => "link-remove",
        RightsChange::Control { .. } => "control",
        RightsChange::Grant { .. } => "grant",
        RightsChange::Decline { .. } => "decline",
        RightsChange::InboundAdd { .. } => "inbound-add",
        RightsChange::InboundSetAnswer { .. } => "inbound-set-answer",
        RightsChange::InboundRemove { .. } => "inbound-remove",
        RightsChange::GrantGiven { .. } => "grant-given",
    }
}

fn write_of(c: &RightsChange) -> Option<Uuid> {
    match c {
        RightsChange::InboundAdd { write, .. }
        | RightsChange::InboundSetAnswer { write, .. }
        | RightsChange::InboundRemove { write, .. } => Some(write.id),
        _ => None,
    }
}

fn e(code: &str) -> RightsError {
    rerr(code, code)
}

fn slot(r: &TerminalRights, holder: &TerminalRef) -> Revision {
    if let Some(l) = r.inbound.iter().find(|l| &l.holder == holder) {
        return Revision {
            rev: l.rev,
            write: l.write,
        };
    }
    r.removed
        .iter()
        .find(|t| &t.holder == holder)
        .map(|t| Revision {
            rev: t.rev,
            write: t.write,
        })
        .unwrap_or_default()
}

/// G's and H's rules for a Desktop's `term.rights` (as `xshelld` applies them).
fn apply(r: &mut TerminalRights, c: &RightsChange) -> Result<(), RightsError> {
    match c {
        RightsChange::InboundAdd {
            holder,
            answer_prompts,
            write,
        } => match slot(r, holder).check(write) {
            WriteCheck::Unchanged => Ok(()),
            WriteCheck::Conflict => Err(e("conflict")),
            WriteCheck::Apply(_) if r.inbound.iter().any(|l| &l.holder == holder) => {
                Err(e("conflict"))
            }
            WriteCheck::Apply(next) => {
                r.removed.retain(|t| &t.holder != holder);
                r.inbound.push(InboundLink {
                    holder: holder.clone(),
                    answer_prompts: *answer_prompts,
                    by: Grantor::Desktop,
                    at_ms: 1,
                    rev: next.rev,
                    write: next.write,
                    control: None,
                });
                Ok(())
            }
        },
        RightsChange::InboundSetAnswer {
            holder,
            answer_prompts,
            write,
        } => match slot(r, holder).check(write) {
            WriteCheck::Unchanged => Ok(()),
            WriteCheck::Conflict => Err(e("conflict")),
            WriteCheck::Apply(next) => {
                let Some(l) = r.inbound.iter_mut().find(|l| &l.holder == holder) else {
                    return Err(e("conflict"));
                };
                l.answer_prompts = *answer_prompts;
                l.rev = next.rev;
                l.write = next.write;
                Ok(())
            }
        },
        RightsChange::InboundRemove { holder, write } => match slot(r, holder).check(write) {
            WriteCheck::Unchanged => Ok(()),
            WriteCheck::Conflict => Err(e("conflict")),
            WriteCheck::Apply(_) if !r.inbound.iter().any(|l| &l.holder == holder) => {
                Err(e("conflict"))
            }
            WriteCheck::Apply(next) => {
                r.inbound.retain(|l| &l.holder != holder);
                r.removed.retain(|t| &t.holder != holder);
                r.removed.push(RemovedLink {
                    holder: holder.clone(),
                    rev: next.rev,
                    write: next.write,
                });
                Ok(())
            }
        },
        RightsChange::LinkAdd {
            target,
            answer_prompts,
        } => {
            if r.links.iter().any(|l| &l.target == target) {
                return Err(e("already_held"));
            }
            r.links.push(Link {
                target: target.clone(),
                answer_prompts: *answer_prompts,
                by: Grantor::Desktop,
                at_ms: 1,
            });
            Ok(())
        }
        RightsChange::LinkSetAnswer {
            target,
            answer_prompts,
        } => {
            let l = r
                .links
                .iter_mut()
                .find(|l| &l.target == target)
                .ok_or_else(|| e("not_found"))?;
            l.answer_prompts = *answer_prompts;
            Ok(())
        }
        RightsChange::LinkRemove { target } => {
            let n = r.links.len();
            r.links.retain(|l| &l.target != target);
            if r.links.len() == n {
                return Err(e("not_found"));
            }
            Ok(())
        }
        RightsChange::Control { on } => {
            r.control = *on;
            Ok(())
        }
        RightsChange::GrantGiven { request, .. } => {
            let n = r.requests.len();
            r.requests.retain(|q| &q.id != request);
            if r.requests.len() == n {
                return Err(e("not_found"));
            }
            Ok(())
        }
        RightsChange::Grant { .. } | RightsChange::Decline { .. } => Err(e("bad_request")),
    }
}

impl Ring {
    fn new(hosts: &[&str]) -> Arc<Ring> {
        let ring = Ring::default();
        for h in hosts {
            ring.daemons.lock().unwrap().insert(
                h.to_string(),
                Daemon {
                    key: format!("key-{h}"),
                    online: true,
                    peer: true,
                    ..Default::default()
                },
            );
        }
        Arc::new(ring)
    }
    fn with<R>(&self, host: &str, f: impl FnOnce(&mut Daemon) -> R) -> R {
        f(self.daemons.lock().unwrap().get_mut(host).unwrap())
    }
    fn add_terminal(&self, host: &str, t: Uuid) {
        self.with(host, |d| d.terminals.insert(t, TerminalRights::default()));
    }
    fn rights(&self, host: &str, t: Uuid) -> TerminalRights {
        self.with(host, |d| d.terminals[&t].clone())
    }
    fn set_online(&self, host: &str, online: bool) {
        self.with(host, |d| d.online = online);
    }
    fn fault(&self, host: &str, op: &'static str, f: Fault) {
        self.faults
            .lock()
            .unwrap()
            .push_back((host.to_string(), op, f));
    }
    fn take_fault(&self, host: &str, op: &str) -> Option<Fault> {
        let mut q = self.faults.lock().unwrap();
        let i = q.iter().position(|(h, o, _)| h == host && *o == op)?;
        q.remove(i).map(|(_, _, f)| f)
    }
    fn writes(&self) -> Vec<(String, String, Option<Uuid>)> {
        self.log.lock().unwrap().clone()
    }
    fn ops(&self) -> Vec<String> {
        self.writes()
            .into_iter()
            .map(|(h, o, _)| format!("{h}:{o}"))
            .collect()
    }
    fn record(&self, host: &str, holder: &TerminalRef) -> ControlRecord {
        self.with(host, |d| {
            d.control
                .get(&holder_key(holder))
                .map(|(r, _)| r.clone())
                .unwrap_or_default()
        })
    }
}

impl HostPort for Arc<Ring> {
    fn hosts(&self) -> Vec<PortHost> {
        self.daemons
            .lock()
            .unwrap()
            .iter()
            .map(|(id, d)| PortHost {
                id: id.clone(),
                key: d.key.clone(),
                name: format!("Host {id}"),
            })
            .collect()
    }
    fn ready(&self, id: &str) -> Result<(), RightsError> {
        self.with(id, |d| {
            if !d.online {
                Err(e("offline"))
            } else if !d.peer {
                Err(e("update-needed"))
            } else {
                Ok(())
            }
        })
    }
    fn terminals(&self, id: &str) -> Option<Vec<(Uuid, TerminalRights)>> {
        self.with(id, |d| {
            if d.no_list {
                return None;
            }
            Some(
                d.stale_list
                    .as_ref()
                    .unwrap_or(&d.terminals)
                    .iter()
                    .map(|(t, r)| (*t, r.clone()))
                    .collect(),
            )
        })
    }
    fn term_rights(
        &self,
        id: &str,
        terminal: Uuid,
        change: RightsChange,
    ) -> Result<TerminalRights, RightsError> {
        self.ready(id)?;
        let op = op_name(&change);
        self.log
            .lock()
            .unwrap()
            .push((id.to_string(), op.to_string(), write_of(&change)));
        let fault = self.take_fault(id, op);
        if let Some(Fault::Refuse(code)) = fault {
            return Err(e(code));
        }
        let r = self.with(id, |d| {
            let r = d
                .terminals
                .get_mut(&terminal)
                .ok_or_else(|| e("unknown_terminal"))?;
            apply(r, &change)?;
            Ok(r.clone())
        });
        match fault {
            Some(Fault::LoseAnswer) => Err(e("indeterminate")),
            _ => r,
        }
    }
    fn ring_control(&self, id: &str, change: ControlChange) -> Result<Value, RightsError> {
        self.ready(id)?;
        let op = match &change {
            ControlChange::Set { .. } => "control-set",
            ControlChange::Remove { .. } => "control-remove",
            ControlChange::List => "control-list",
        };
        self.log
            .lock()
            .unwrap()
            .push((id.to_string(), op.to_string(), None));
        let fault = self.take_fault(id, op);
        if let Some(Fault::Refuse(code)) = fault {
            return Err(e(code));
        }
        let v = self.with(id, |d| match &change {
            ControlChange::List => serde_json::to_value(ControlHolders {
                holders: d
                    .control
                    .iter()
                    .filter_map(|(k, (r, at))| {
                        let (host, t) = k.split_once('/').unwrap();
                        r.active.map(|g| ControlHolder {
                            holder: TerminalRef {
                                host: Some(host.to_string()),
                                terminal: t.parse().unwrap(),
                            },
                            generation: g,
                            by: Grantor::Desktop,
                            at_ms: *at,
                        })
                    })
                    .collect(),
            })
            .unwrap(),
            ControlChange::Set { holder, .. } | ControlChange::Remove { holder, .. } => {
                let (rec, at) = d.control.entry(holder_key(holder)).or_default();
                let step = rec.apply(&change);
                if let ControlChange::Set { .. } = change {
                    *at = 1;
                }
                serde_json::to_value(ControlAnswer {
                    outcome: step.outcome,
                    current: None,
                })
                .unwrap()
            }
        });
        match fault {
            Some(Fault::LoseAnswer) => Err(e("indeterminate")),
            _ => Ok(v),
        }
    }
}

const NOW: u64 = 1_000_000;

fn cross(ring: &Arc<Ring>) -> CrossHost<Arc<Ring>> {
    CrossHost::with_clock(ring.clone(), Store::memory(), || NOW)
}

struct Two {
    ring: Arc<Ring>,
    t1: Uuid,
    t2: Uuid,
    ends: LinkEnds,
}

fn two() -> Two {
    let ring = Ring::new(&["g", "h"]);
    let (t1, t2) = (Uuid::from_u128(1), Uuid::from_u128(2));
    ring.add_terminal("h", t1);
    ring.add_terminal("g", t2);
    Two {
        ring,
        t1,
        t2,
        ends: LinkEnds {
            holder_host: "h".into(),
            holder: t1,
            target_host: "g".into(),
            target: t2,
        },
    }
}

fn holder(t1: Uuid) -> TerminalRef {
    TerminalRef {
        host: Some("key-h".into()),
        terminal: t1,
    }
}
fn target(t2: Uuid) -> TerminalRef {
    TerminalRef {
        host: Some("key-g".into()),
        terminal: t2,
    }
}

const ADD: LinkChange = LinkChange::Add {
    answer_prompts: false,
    request: None,
};

#[test]
fn add_writes_the_target_host_first_then_the_holder_copy() {
    let s = two();
    let x = cross(&s.ring);
    assert_eq!(x.link(&s.ends, ADD).unwrap(), LinkDone::default());
    assert_eq!(s.ring.ops(), ["g:inbound-add", "h:link-add"]);
    let g = s.ring.rights("g", s.t2);
    assert_eq!(g.inbound.len(), 1);
    assert_eq!(g.inbound[0].holder, holder(s.t1));
    assert_eq!(g.inbound[0].rev, 1);
    let h = s.ring.rights("h", s.t1);
    assert_eq!(h.links[0].target, target(s.t2));
}

#[test]
fn holder_refusal_rolls_the_target_back_with_the_revision_it_made() {
    let s = two();
    s.ring
        .fault("h", "link-add", Fault::Refuse("limit_reached"));
    let err = cross(&s.ring).link(&s.ends, ADD).unwrap_err();
    assert_eq!(err.code, "limit_reached");
    assert_eq!(
        s.ring.ops(),
        ["g:inbound-add", "h:link-add", "g:inbound-remove"]
    );
    let g = s.ring.rights("g", s.t2);
    assert!(g.inbound.is_empty());
    // The tombstone keeps the slot's revision: a delayed old add would conflict.
    assert_eq!(g.removed[0].rev, 2);
    assert!(s.ring.rights("h", s.t1).links.is_empty());
}

#[test]
fn rollback_that_fails_reports_half_linked() {
    let s = two();
    s.ring
        .fault("h", "link-add", Fault::Refuse("limit_reached"));
    s.ring.fault("g", "inbound-remove", Fault::Refuse("failed"));
    let err = cross(&s.ring).link(&s.ends, ADD).unwrap_err();
    assert_eq!(err.code, HALF_LINKED, "{err:?}");
    // G still has it, H does not: the dialog shows it half-linked with Remove.
    assert_eq!(s.ring.rights("g", s.t2).inbound.len(), 1);
    assert!(s.ring.rights("h", s.t1).links.is_empty());
    // Remove cleans it (G's record, H's absent copy is fine).
    cross(&s.ring).link(&s.ends, LinkChange::Remove).unwrap();
    assert!(s.ring.rights("g", s.t2).inbound.is_empty());
}

#[test]
fn lost_answer_is_sent_again_with_the_same_write() {
    let s = two();
    s.ring.fault("g", "inbound-add", Fault::LoseAnswer);
    cross(&s.ring).link(&s.ends, ADD).unwrap();
    let w = s.ring.writes();
    assert_eq!(
        s.ring.ops(),
        ["g:inbound-add", "g:inbound-add", "h:link-add"]
    );
    assert_eq!(w[0].2, w[1].2, "the retry carries the same write id");
    let g = s.ring.rights("g", s.t2);
    assert_eq!((g.inbound.len(), g.inbound[0].rev), (1, 1));
}

#[test]
fn unknown_outcome_is_settled_by_reading_the_target_host() {
    let s = two();
    // Landed, answer lost; the retries never reach G; G's list shows the write.
    s.ring.fault("g", "inbound-add", Fault::LoseAnswer);
    s.ring
        .fault("g", "inbound-add", Fault::Refuse("indeterminate"));
    s.ring.fault("g", "inbound-add", Fault::Refuse("timeout"));
    cross(&s.ring).link(&s.ends, ADD).unwrap();
    assert_eq!(s.ring.rights("h", s.t1).links.len(), 1);

    // Not landed, answers lost every time: reported as unknown, H untouched.
    let s = two();
    for _ in 0..WRITE_TRIES {
        s.ring.fault("g", "inbound-add", Fault::Refuse("timeout"));
    }
    let err = cross(&s.ring).link(&s.ends, ADD).unwrap_err();
    assert_eq!(err.code, "indeterminate");
    assert!(s.ring.rights("h", s.t1).links.is_empty());
    assert!(s.ring.rights("g", s.t2).inbound.is_empty());
}

#[test]
fn offline_or_old_host_is_refused_before_any_write() {
    let s = two();
    s.ring.set_online("g", false);
    assert_eq!(
        cross(&s.ring).link(&s.ends, ADD).unwrap_err().code,
        "offline"
    );
    s.ring.set_online("g", true);
    s.ring.set_online("h", false);
    assert_eq!(
        cross(&s.ring).link(&s.ends, ADD).unwrap_err().code,
        "offline"
    );
    s.ring.set_online("h", true);
    s.ring.with("g", |d| d.peer = false);
    assert_eq!(
        cross(&s.ring).link(&s.ends, ADD).unwrap_err().code,
        "update-needed"
    );
    assert!(s.ring.writes().is_empty(), "{:?}", s.ring.writes());
}

#[test]
fn stale_revision_conflicts_and_changes_nothing_on_the_holder() {
    let s = two();
    // The list this Desktop has is from before another Desktop gave and removed the Link.
    s.ring
        .with("g", |d| d.stale_list = Some(d.terminals.clone()));
    s.ring.with("g", |d| {
        let r = d.terminals.get_mut(&s.t2).unwrap();
        r.removed.push(RemovedLink {
            holder: holder(s.t1),
            rev: 2,
            write: Some(Uuid::new_v4()),
        });
    });
    let err = cross(&s.ring).link(&s.ends, ADD).unwrap_err();
    assert_eq!(err.code, "conflict");
    assert_eq!(s.ring.ops(), ["g:inbound-add"]);
    // With the current list it goes through.
    s.ring.with("g", |d| d.stale_list = None);
    cross(&s.ring).link(&s.ends, ADD).unwrap();
    assert_eq!(s.ring.rights("g", s.t2).inbound[0].rev, 3);
}

#[test]
fn answer_prompts_on_is_undone_on_the_target_when_the_holder_refuses() {
    let s = two();
    let x = cross(&s.ring);
    x.link(&s.ends, ADD).unwrap();
    s.ring
        .fault("h", "link-set-answer", Fault::Refuse("failed"));
    let err = x
        .link(
            &s.ends,
            LinkChange::SetAnswer {
                answer_prompts: true,
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "failed");
    let g = s.ring.rights("g", s.t2);
    assert!(!g.inbound[0].answer_prompts);
    assert_eq!(g.inbound[0].rev, 3, "set, then set back: two writes");
    // Turning it off stands on G even when H misses its copy.
    x.link(
        &s.ends,
        LinkChange::SetAnswer {
            answer_prompts: true,
        },
    )
    .unwrap();
    s.ring
        .fault("h", "link-set-answer", Fault::Refuse("failed"));
    let done = x
        .link(
            &s.ends,
            LinkChange::SetAnswer {
                answer_prompts: false,
            },
        )
        .unwrap();
    assert_eq!(done.holder_error.unwrap().code, "failed");
    assert!(!s.ring.rights("g", s.t2).inbound[0].answer_prompts);
}

#[test]
fn remove_writes_the_target_first_and_waits_for_an_offline_target() {
    let s = two();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross-host.json");
    let x = CrossHost::with_clock(s.ring.clone(), Store::open(path.clone()), || NOW);
    x.link(&s.ends, ADD).unwrap();
    s.ring.set_online("g", false);
    let done = x.link(&s.ends, LinkChange::Remove).unwrap();
    assert!(done.pending);
    // G's Link stays valid until G takes the removal; the removal is on disk.
    assert_eq!(s.ring.rights("g", s.t2).inbound.len(), 1);
    assert!(std::fs::read_to_string(&path).unwrap().contains("removals"));
    assert_eq!(x.view().removals.len(), 1);
    assert_eq!(x.view().removals[0].target_name, "Host g");
    drop(x);
    // This Desktop restarts; G comes back.
    s.ring.set_online("g", true);
    let x = CrossHost::with_clock(s.ring.clone(), Store::open(path.clone()), || NOW);
    assert!(x.deliver_pending().unwrap());
    assert!(s.ring.rights("g", s.t2).inbound.is_empty());
    assert!(s.ring.rights("h", s.t1).links.is_empty());
    assert!(x.view().removals.is_empty());
    assert!(!x.deliver_pending().unwrap());
}

#[test]
fn remove_online_drops_target_record_then_holder_copy() {
    let s = two();
    let x = cross(&s.ring);
    x.link(&s.ends, ADD).unwrap();
    x.link(&s.ends, LinkChange::Remove).unwrap();
    assert_eq!(
        s.ring.ops(),
        [
            "g:inbound-add",
            "h:link-add",
            "g:inbound-remove",
            "h:link-remove"
        ]
    );
    assert!(s.ring.rights("g", s.t2).inbound.is_empty());
    assert!(s.ring.rights("h", s.t1).links.is_empty());
}

#[test]
fn request_with_a_target_on_another_host_is_marked_given_after_the_link() {
    let s = two();
    let req = Uuid::from_u128(77);
    s.ring.with("h", |d| {
        d.terminals
            .get_mut(&s.t1)
            .unwrap()
            .requests
            .push(RightRequest {
                id: req,
                right: RequestedRight::Link {
                    target: Some(target(s.t2)),
                    target_hint: None,
                    answer_prompts: false,
                },
                reason: None,
                at_ms: 1,
            })
    });
    cross(&s.ring)
        .link(
            &s.ends,
            LinkChange::Add {
                answer_prompts: false,
                request: Some(req),
            },
        )
        .unwrap();
    assert_eq!(
        s.ring.ops(),
        ["g:inbound-add", "h:link-add", "h:grant-given"]
    );
    assert!(s.ring.rights("h", s.t1).requests.is_empty());
    assert_eq!(s.ring.rights("g", s.t2).inbound.len(), 1);
}

fn three() -> (Arc<Ring>, Uuid, TerminalRef) {
    let ring = Ring::new(&["f", "g", "h"]);
    let t1 = Uuid::from_u128(1);
    ring.add_terminal("h", t1);
    (ring, t1, holder(t1))
}

#[test]
fn control_on_with_one_host_offline_is_pending_there_then_delivered() {
    let (ring, t1, h) = three();
    ring.set_online("f", false);
    let x = cross(&ring);
    let report = x.control("h", t1, true).unwrap();
    assert!(ring.rights("h", t1).control);
    let state = |r: &ControlReport, k: &str| r.hosts.iter().find(|c| c.key == k).unwrap().state;
    assert_eq!(state(&report, "key-g"), HostState::Done);
    assert_eq!(state(&report, "key-f"), HostState::Pending);
    assert_eq!(report.generation, NOW);
    assert_eq!(ring.record("g", &h).active, Some(NOW));
    assert_eq!(x.view().control[0].hosts[0].host.as_deref(), Some("f"));
    ring.set_online("f", true);
    assert!(x.deliver_pending().unwrap());
    assert_eq!(ring.record("f", &h).active, Some(NOW));
    assert!(x.view().control.is_empty());
    // A second "on" uses a newer generation.
    assert_eq!(x.control("h", t1, true).unwrap().generation, NOW + 1);
}

#[test]
fn control_off_with_one_host_offline_stays_owed_across_a_restart() {
    let (ring, t1, h) = three();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross-host.json");
    let x = CrossHost::with_clock(ring.clone(), Store::open(path.clone()), || NOW);
    x.control("h", t1, true).unwrap();
    ring.set_online("f", false);
    let off = CrossHost::with_clock(ring.clone(), Store::open(path.clone()), || NOW + 10);
    drop(x);
    let report = off.control("h", t1, false).unwrap();
    assert!(!ring.rights("h", t1).control);
    assert_eq!(ring.record("g", &h).active, None);
    assert_eq!(
        ring.record("f", &h).active,
        Some(NOW),
        "f still honours it: the gap"
    );
    let pending: Vec<_> = report
        .hosts
        .iter()
        .filter(|c| c.state == HostState::Pending)
        .map(|c| c.key.as_str())
        .collect();
    assert_eq!(pending, ["key-f"]);
    // Removals before Control off on H.
    let ops = ring.ops();
    let last = ops.iter().rposition(|o| o == "h:control").unwrap();
    assert!(ops[..last].contains(&"g:control-remove".to_string()));
    let view = off.view();
    assert_eq!(view.control.len(), 1);
    assert!(!view.control[0].on);
    assert_eq!(view.control[0].hosts[0].name, "Host f");
    drop(off);

    // The Desktop restarts while f is still away, then f is back.
    let again = CrossHost::with_clock(ring.clone(), Store::open(path.clone()), || NOW + 20);
    assert!(!again.deliver_pending().unwrap());
    ring.set_online("f", true);
    assert!(again.deliver_pending().unwrap());
    let rec = ring.record("f", &h);
    assert_eq!((rec.active, rec.removed), (None, NOW + 10));
    assert!(again.view().control.is_empty());
    assert!(!again.store.state().has_pending());
}

#[test]
fn control_off_removes_a_generation_another_desktop_gave() {
    let (ring, t1, h) = three();
    // Another Desktop with a fast clock gave Control at a generation above ours.
    for g in ["f", "g"] {
        ring.with(g, |d| {
            let r = ControlRecord {
                active: Some(NOW + 5_000),
                removed: 0,
            };
            d.control.insert(holder_key(&h), (r, 1));
        });
    }
    cross(&ring).control("h", t1, false).unwrap();
    assert_eq!(ring.record("g", &h).active, None);
    assert_eq!(ring.record("f", &h).active, None);
}

#[test]
fn control_on_refused_as_stale_after_a_newer_removal() {
    let (ring, t1, h) = three();
    ring.with("g", |d| {
        let r = ControlRecord {
            active: None,
            removed: NOW + 5_000,
        };
        d.control.insert(holder_key(&h), (r, 1));
    });
    let report = cross(&ring).control("h", t1, true).unwrap();
    let g = report.hosts.iter().find(|c| c.key == "key-g").unwrap();
    assert_eq!(g.state, HostState::Stale);
}

#[test]
fn on_again_delivers_the_owed_removal_first() {
    let (ring, t1, h) = three();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(NOW));
    let c = clock.clone();
    let x = CrossHost::with_clock(ring.clone(), Store::memory(), move || {
        c.load(std::sync::atomic::Ordering::SeqCst)
    });
    x.control("h", t1, true).unwrap();
    ring.set_online("f", false);
    clock.store(NOW + 10, std::sync::atomic::Ordering::SeqCst);
    x.control("h", t1, false).unwrap();
    clock.store(NOW + 20, std::sync::atomic::Ordering::SeqCst);
    x.control("h", t1, true).unwrap();
    ring.set_online("f", true);
    x.deliver_pending().unwrap();
    let f_ops: Vec<String> = ring
        .ops()
        .into_iter()
        .filter(|o| o.starts_with("f:"))
        .collect();
    assert_eq!(
        f_ops,
        ["f:control-set", "f:control-remove", "f:control-set"]
    );
    let rec = ring.record("f", &h);
    assert_eq!((rec.active, rec.removed), (Some(NOW + 20), NOW + 10));
}

#[test]
fn reconcile_removes_only_on_an_explicit_negative_from_the_holder_host() {
    let (ring, t1, h) = three();
    let t3 = Uuid::from_u128(3);
    ring.add_terminal("h", t3);
    let h3 = holder(t3);
    for (holder, at) in [(&h, 1u64), (&h3, 1)] {
        ring.with("g", |d| {
            let r = ControlRecord {
                active: Some(5),
                removed: 0,
            };
            d.control.insert(holder_key(holder), (r, at));
        });
    }
    // t1 holds Control on h: kept. t3 does not: removed.
    ring.with("h", |d| d.terminals.get_mut(&t1).unwrap().control = true);
    let x = cross(&ring);
    assert_eq!(x.reconcile(), 1);
    assert_eq!(ring.record("g", &h).active, Some(5));
    assert_eq!(ring.record("g", &h3).active, None);
    // The holder's Host offline: missing data, nothing removed.
    ring.with("h", |d| d.terminals.get_mut(&t1).unwrap().control = false);
    ring.set_online("h", false);
    assert_eq!(x.reconcile(), 0);
    assert_eq!(ring.record("g", &h).active, Some(5));
    // A young record is left alone.
    ring.set_online("h", true);
    ring.with("g", |d| {
        d.control.get_mut(&holder_key(&h)).unwrap().1 = NOW - 1
    });
    assert_eq!(x.reconcile(), 0);
}

#[test]
fn store_file_survives_and_is_removed_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("cross-host.json");
    let s = Store::open(path.clone());
    s.update(|st| {
        st.generations.insert("k/t".into(), 3);
    })
    .unwrap();
    assert_eq!(Store::open(path.clone()).state().generations["k/t"], 3);
    s.update(|st| st.generations.clear()).unwrap();
    assert!(!path.exists());
}

#[test]
fn removal_without_a_list_of_the_offline_target_reads_the_revision_when_it_is_back() {
    let s = two();
    let x = cross(&s.ring);
    x.link(&s.ends, ADD).unwrap();
    // Removed and given again: the slot is at revision 3.
    x.link(&s.ends, LinkChange::Remove).unwrap();
    x.link(&s.ends, ADD).unwrap();
    assert_eq!(s.ring.rights("g", s.t2).inbound[0].rev, 3);
    s.ring.set_online("g", false);
    s.ring.with("g", |d| d.no_list = true);
    assert!(x.link(&s.ends, LinkChange::Remove).unwrap().pending);
    assert!(x.store.state().removals[0].read_rev);
    s.ring.set_online("g", true);
    // Back, but no list yet: it waits.
    assert!(!x.deliver_pending().unwrap());
    s.ring.with("g", |d| d.no_list = false);
    assert!(x.deliver_pending().unwrap());
    assert!(s.ring.rights("g", s.t2).inbound.is_empty());
    assert!(x.store.state().removals.is_empty());
}
