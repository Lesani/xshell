// Agent access (ADR-0023), the pure part: what a Terminal holds, why the dialog is unavailable,
// which Terminals can be a Link target, and how a pending request reads. Everything here is read
// from the registry's `terminals` lists, the only authority for rights (no reply overlay).

import type { Tab } from "../types";
import { AGENTS, type AgentId } from "../agents";
import { daemonHost, LOCAL_HOST } from "../hosts/localHost";
import { isUsableStatus, resolveHostAlias, type RegistrySnapshot } from "../hosts/registry";
import { keyOfTab, lookupKey } from "../hosts/projectKey";
import { fmt as hostsFmt } from "../hosts/strings";
import { AGENT_CONTROL_CAPABILITY, AGENT_PEER_CAPABILITY, TERM_CONTROL_DEBT_CAPABILITY, TERM_RIGHTS_READ_CAPABILITY, type CrossView, type HostControl, type RemoteControl } from "../hosts/rights";
import type { Grantor, HostId, InboundLink, RightRequest, TerminalInfo, TerminalRef, TerminalRights } from "../hosts/types";
import { fmtc } from "../ring/copy";
import { kindKey } from "../ring/members";
import type { MemberView } from "../ring/types";
import { fmt } from "./strings";

export interface AccessMarks { control: boolean; links: number; asks: number }
export const NO_MARKS: AccessMarks = { control: false, links: 0, asks: 0 };

// The Terminal a Tab shows, on its Daemon: `host` as the Tab names it (the id every `host_*`
// command takes), `wire` resolved through Host aliases (the key of the registry's lists).
export interface AccessTerminal { host: HostId; wire: HostId; terminal: string }

export function accessTerminalOf(tab: Tab, snap: RegistrySnapshot): AccessTerminal | null {
  const host = daemonHost(tab);
  return tab.type === "terminal" && host && tab.terminal ? { host, wire: resolveHostAlias(snap, host), terminal: tab.terminal } : null;
}

export function infoOf(snap: RegistrySnapshot, wire: HostId, terminal: string): TerminalInfo | undefined {
  return snap.live[wire]?.find(t => t.terminal === terminal);
}

export function rightsOf(tab: Tab, snap: RegistrySnapshot): TerminalRights | null {
  const at = accessTerminalOf(tab, snap);
  return (at && infoOf(snap, at.wire, at.terminal)?.rights) || null;
}

export function accessMarks(rights: TerminalRights | null | undefined): AccessMarks {
  if (!rights) return NO_MARKS;
  return { control: !!rights.control, links: rights.links?.length ?? 0, asks: rights.requests?.length ?? 0 };
}

export const hasAgentControl = (snap: RegistrySnapshot, wire: HostId): boolean =>
  !!snap.status[wire]?.daemonCapabilities?.includes(AGENT_CONTROL_CAPABILITY);

// Whether a Host's Daemon takes rights across Hosts (slice 5).
export const hasAgentPeer = (snap: RegistrySnapshot, wire: HostId): boolean =>
  [AGENT_PEER_CAPABILITY, TERM_RIGHTS_READ_CAPABILITY, TERM_CONTROL_DEBT_CAPABILITY].every(c => !!snap.status[wire]?.daemonCapabilities?.includes(c));

export type AccessUnavailable = "inProcess" | "shell" | "offline" | "unsupported" | "gone";

export function accessUnavailableReason(tab: Tab, snap: RegistrySnapshot): AccessUnavailable | null {
  if (tab.type !== "terminal") return "gone";
  const at = accessTerminalOf(tab, snap);
  if (!at) return "inProcess";
  if (tab.shellMode === "raw") return "shell";
  if (!isUsableStatus(snap.status[at.wire])) return "offline";
  if (!hasAgentControl(snap, at.wire)) return "unsupported";
  const info = infoOf(snap, at.wire, at.terminal);
  if (!info) return "gone";
  if (info.spec.shellMode === "raw") return "shell";
  return null;
}

export function accessUnavailable(tab: Tab, snap: RegistrySnapshot): string | null {
  const reason = accessUnavailableReason(tab, snap);
  return reason ? fmt(`access.menu.unavailable.${reason}`) : null;
}

// ── Hosts and names ──

const isLocalWire = (wire: HostId) => wire === LOCAL_HOST;

export function hostLabel(snap: RegistrySnapshot, wire: HostId): string {
  if (isLocalWire(wire)) return hostsFmt("picker.group.local");
  return snap.available.find(h => h.id === wire || h.aliases.includes(wire))?.name || snap.configs.find(c => c.id === wire)?.name || wire;
}

// A Host's name in a sentence that names two Hosts (the confirmation of a Link across Hosts):
// another Host as `hostLabel` names it; this computer by its own name, as Settings → Ring lists
// it (the member that is this machine: the one with the local Daemon's key, else the first),
// "This computer" only while that is not known.
export function hostNameIn(snap: RegistrySnapshot, wire: HostId, members: readonly MemberView[] | null | undefined): string {
  if (!isLocalWire(wire)) return hostLabel(snap, wire);
  const key = hostKeyOf(snap, wire);
  const mine = (members ?? []).filter(m => m.thisApp || m.thisComputer);
  const me = mine.find(m => !!key && (m.daemonKey === key || m.signKey === key)) ?? mine[0];
  return me?.name || hostLabel(snap, wire);
}

// The Ring sign key a Daemon uses for a Host in a TerminalRef.
export const hostKeyOf = (snap: RegistrySnapshot, wire: HostId): string | null =>
  snap.available.find(h => h.id === wire || h.aliases.includes(wire))?.daemonKey ?? null;

// The wire Host a ref names, relative to the Daemon on `base` (absent host: that Host). Null when
// no known Host has that sign key.
export function wireOfRef(snap: RegistrySnapshot, base: HostId, ref: TerminalRef): HostId | null {
  if (!ref.host) return base;
  if (hostKeyOf(snap, base) === ref.host) return base;
  return snap.available.find(h => h.daemonKey === ref.host)?.id ?? null;
}

const tabFor = (tabs: readonly Tab[], snap: RegistrySnapshot, wire: HostId, terminal: string) =>
  tabs.find(t => t.terminal === terminal && t.type === "terminal" && daemonHost(t) && resolveHostAlias(snap, daemonHost(t)!) === wire);

const basename = (path: string | undefined) => (path ?? "").replace(/[\\/]+$/, "").split(/[\\/]/).pop() ?? "";
const metaString = (info: TerminalInfo | undefined, key: string): string => {
  const v = info?.meta?.[key];
  return typeof v === "string" ? v : "";
};
const agentOf = (info: TerminalInfo | undefined, tab: Tab | undefined): AgentId => {
  const a = (tab?.agent ?? info?.spec.agent ?? "claude") as AgentId;
  return a in AGENTS ? a : "claude";
};

// A Terminal's name as its Tab shows it (custom name first), else from its record.
export function terminalName(tabs: readonly Tab[], snap: RegistrySnapshot, wire: HostId, terminal: string): string | null {
  const tab = tabFor(tabs, snap, wire, terminal);
  if (tab) return tab.customTitle || tab.title;
  const info = infoOf(snap, wire, terminal);
  if (!info) return null;
  return metaString(info, "customTitle") || metaString(info, "title") || AGENTS[agentOf(info, undefined)].label;
}

// A ref's name; a Terminal not in any list falls back to its id prefix (with its Host's name when
// that is another Host), an unknown Host is said.
export function nameOfRef(ref: TerminalRef, base: HostId, tabs: readonly Tab[], snap: RegistrySnapshot): string {
  const prefix = ref.terminal.slice(0, 8);
  const wire = wireOfRef(snap, base, ref);
  if (!wire) return fmt("access.picker.unknownHost", { id: prefix });
  return terminalName(tabs, snap, wire, ref.terminal) ?? (wire === base ? prefix : fmt("access.ref.otherHost", { id: prefix, host: hostLabel(snap, wire) }));
}

// A Terminal on Host `wire` as another Host's Daemon names it (its `host` = the sign key).
export const refOn = (snap: RegistrySnapshot, wire: HostId, terminal: string): TerminalRef | null => {
  const key = hostKeyOf(snap, wire);
  return key ? { host: key, terminal } : null;
};
const sameRef = (a: TerminalRef, b: TerminalRef | null) => !!b && a.terminal === b.terminal && (a.host ?? "") === (b.host ?? "");

export function grantorLabel(by: Grantor, base: HostId, tabs: readonly Tab[], snap: RegistrySnapshot): string {
  if (by.kind === "terminal") return fmt("access.link.by.terminal", { name: nameOfRef(by.terminal, base, tabs, snap) });
  if (by.kind === "desktop" || by.kind === "mobile" || by.kind === "user") return fmt(`access.link.by.${by.kind}`);
  return "";
}

// Whether a ref (relative to the Daemon on `base`) names this Terminal.
export function refIs(snap: RegistrySnapshot, base: HostId, ref: TerminalRef, wire: HostId, terminal: string): boolean {
  return ref.terminal === terminal && wireOfRef(snap, base, ref) === wire;
}

// ── Link targets ──

// `unsupported`: the target's Host needs an update; `holderUnsupported`: the holder's does (for
// a Link to another Host); `noRing`: one of the two Hosts is not in this Desktop's Ring.
export type CandidateDisabled = "shell" | "linked" | "offline" | "unsupported" | "holderUnsupported" | "noRing";

export interface LinkCandidate {
  // As sent to the holder's Daemon: `host` omitted on the holder's own Host (D5); another Host's
  // sign key otherwise (a Link across Hosts, written on that Host first).
  ref: TerminalRef;
  wire: HostId;
  hostName: string;
  terminal: string;
  name: string;
  // The agent it runs; null for a shell (shown as the Tab bar shows it: `shellId`'s icon).
  agent: AgentId | null;
  shellId?: string | null;
  project: string;
  disabled?: CandidateDisabled;
  // The holder already has a Link to it (with or without Answer prompts). Add Link disables
  // such a Terminal; a grant may still pick it, to add Answer prompts or leave the Link as is.
  existing?: { answerPrompts: boolean };
}

export interface CandidateGroup { wire: HostId; hostName: string; candidates: LinkCandidate[] }

const ended = (info: TerminalInfo) => info.exitCode !== null || info.agentStatus === "ended";

// The Link `holder` has to Terminal `terminal` on Host `wire`, as far as this Desktop knows: on
// another Host, that Host's inbound record decides (the holder's copy only counts while that
// Host's list is not known).
export function existingLink(holder: AccessTerminal, snap: RegistrySnapshot, wire: HostId, terminal: string): { answerPrompts: boolean } | null {
  const copy = infoOf(snap, holder.wire, holder.terminal)?.rights?.links?.find(l => refIs(snap, holder.wire, l.target, wire, terminal));
  if (wire === holder.wire) return copy ? { answerPrompts: copy.answerPrompts } : null;
  const me = refOn(snap, holder.wire, holder.terminal);
  const inbound = infoOf(snap, wire, terminal)?.rights?.inbound?.find(l => sameRef(l.holder, me));
  if (inbound) return { answerPrompts: inbound.answerPrompts };
  return copy && !snap.live[wire] ? { answerPrompts: copy.answerPrompts } : null;
}

// Every agent Terminal of every listed Host, grouped by Host with this computer first. Ended
// Terminals and the holder itself are left out; the rest is listed, disabled with a reason where
// a Link cannot be added (shells included, so the person sees why). A Terminal on another Host
// needs both Hosts in the Ring and updated. `mode` "grant" (answering a request) keeps a
// Terminal the holder is already linked to selectable, marked `existing`.
export function linkCandidates(holder: AccessTerminal, tabs: readonly Tab[], snap: RegistrySnapshot, mode: "add" | "grant" = "add"): CandidateGroup[] {
  const holderKey = hostKeyOf(snap, holder.wire);
  const holderPeer = hasAgentPeer(snap, holder.wire);
  const wires = new Set<HostId>();
  for (const id of Object.keys(snap.live)) wires.add(resolveHostAlias(snap, id));
  for (const h of snap.available) wires.add(h.id);
  const groups: CandidateGroup[] = [];
  for (const wire of wires) {
    const list = snap.live[wire];
    if (!list) continue;
    const usable = isUsableStatus(snap.status[wire]);
    const sameHost = wire === holder.wire;
    const hostKey = hostKeyOf(snap, wire);
    const hostName = hostLabel(snap, wire);
    const candidates: LinkCandidate[] = [];
    for (const info of list) {
      if (ended(info) || (sameHost && info.terminal === holder.terminal)) continue;
      const ref: TerminalRef = sameHost || !hostKey ? { terminal: info.terminal } : { host: hostKey, terminal: info.terminal };
      const tab = tabFor(tabs, snap, wire, info.terminal);
      const linkTo = existingLink(holder, snap, wire, info.terminal);
      const shell = info.spec.shellMode === "raw";
      const disabled: CandidateDisabled | undefined = shell ? "shell"
        : !usable ? "offline"
        : !hasAgentControl(snap, wire) ? "unsupported"
        : !sameHost && (!hostKey || !holderKey) ? "noRing"
        : !sameHost && !hasAgentPeer(snap, wire) ? "unsupported"
        : !sameHost && !holderPeer ? "holderUnsupported"
        : linkTo && mode === "add" ? "linked" : undefined;
      candidates.push({
        ref, wire, hostName, terminal: info.terminal,
        name: terminalName(tabs, snap, wire, info.terminal) ?? info.terminal.slice(0, 8),
        ...(shell ? { agent: null, shellId: tab?.shellId ?? info.spec.shellId ?? null } : { agent: agentOf(info, tab) }),
        project: tab?.projectName || metaString(info, "projectName") || basename(info.spec.cwd),
        ...(disabled ? { disabled } : {}),
        ...(linkTo ? { existing: { answerPrompts: linkTo.answerPrompts } } : {}),
      });
    }
    if (candidates.length) groups.push({ wire, hostName, candidates });
  }
  return groups.sort((a, b) => (isLocalWire(a.wire) ? -1 : isLocalWire(b.wire) ? 1 : a.hostName.localeCompare(b.hostName)));
}

// What runs in a candidate, as its row says: the agent's name, or "Shell".
export const candidateKind = (c: Pick<LinkCandidate, "agent">): string => c.agent ? AGENTS[c.agent].label : fmt("access.picker.shell");

export function filterCandidates(groups: CandidateGroup[], query: string): CandidateGroup[] {
  const q = query.trim().toLowerCase();
  if (!q) return groups;
  return groups.map(g => ({ ...g, candidates: g.candidates.filter(c => [c.name, c.project, candidateKind(c), g.hostName].some(v => v.toLowerCase().includes(q))) }))
    .filter(g => g.candidates.length);
}

// ── Links in the dialog ──

// How a Link across Hosts stands: `halfLinked` (the target's Host has it, the holder's has no
// copy: it works, and Remove cleans it up), `notConfirmed` (the holder's copy only; the
// target's Host, connected, lacks it: it does not work).
export type LinkHealth = "ok" | "halfLinked" | "notConfirmed";

export interface LinkRow {
  // The target, relative to the holder's Daemon (as `link-*` changes name it).
  target: TerminalRef;
  wire: HostId | null; // the target's Host; null: not a known Host
  answerPrompts: boolean;
  by: Grantor | null;
  health: LinkHealth;
}

const listKnown = (snap: RegistrySnapshot, wire: HostId) => !!snap.live[wire] && isUsableStatus(snap.status[wire]);

// The holder's Links: its copies, and, for targets on other Hosts, what those Hosts' records say
// (the authority): Answer prompts from there, Links only there (half-linked), copies there is
// no record of (not confirmed).
export function outboundLinks(holder: AccessTerminal, snap: RegistrySnapshot): LinkRow[] {
  const rights = infoOf(snap, holder.wire, holder.terminal)?.rights;
  const me = refOn(snap, holder.wire, holder.terminal);
  const rows: LinkRow[] = [];
  const seen = new Set<string>();
  for (const l of rights?.links ?? []) {
    const wire = wireOfRef(snap, holder.wire, l.target);
    let health: LinkHealth = "ok", answerPrompts = l.answerPrompts;
    if (wire && wire !== holder.wire) {
      seen.add(`${wire}/${l.target.terminal}`);
      const inbound = infoOf(snap, wire, l.target.terminal)?.rights?.inbound?.find(x => sameRef(x.holder, me));
      if (inbound) answerPrompts = inbound.answerPrompts;
      else if (listKnown(snap, wire)) health = "notConfirmed";
    }
    rows.push({ target: l.target, wire, answerPrompts, by: l.by, health });
  }
  if (!me) return rows;
  for (const id of Object.keys(snap.live)) {
    const wire = resolveHostAlias(snap, id);
    if (wire === holder.wire) continue;
    const key = hostKeyOf(snap, wire);
    for (const info of snap.live[id] ?? []) {
      const inbound = info.rights?.inbound?.find(x => sameRef(x.holder, me));
      if (!inbound || !key || seen.has(`${wire}/${info.terminal}`)) continue;
      seen.add(`${wire}/${info.terminal}`);
      rows.push({ target: { host: key, terminal: info.terminal }, wire, answerPrompts: inbound.answerPrompts, by: inbound.by, health: "halfLinked" });
    }
  }
  return rows;
}

export interface InboundRow {
  link: InboundLink;
  wire: HostId | null; // the holder's Host; null: not a known Host
  health: LinkHealth;
}

// Who may use this Terminal (its own record decides). A holder on another Host whose Host,
// connected, has no copy shows as half-linked.
export function inboundLinks(target: AccessTerminal, snap: RegistrySnapshot): InboundRow[] {
  const rights = infoOf(snap, target.wire, target.terminal)?.rights;
  const me = refOn(snap, target.wire, target.terminal);
  return (rights?.inbound ?? []).map(link => {
    const wire = wireOfRef(snap, target.wire, link.holder);
    if (!wire || wire === target.wire) return { link, wire, health: "ok" as const };
    const copy = infoOf(snap, wire, link.holder.terminal)?.rights?.links?.some(l => sameRef(l.target, me));
    return { link, wire, health: !copy && listKnown(snap, wire) && infoOf(snap, wire, link.holder.terminal) ? "halfLinked" as const : "ok" as const };
  });
}

// ── Control and removals waiting for Hosts ──

// Where this Terminal's Control across Hosts waits, all of it from its Host (the single source of
// truth) and the other Hosts' own reports: `hosts` = while Control is on, the Hosts that do not
// report the generation its Host has in force yet (any connected Desktop spreads it at its next
// tick; `stale` when that Host will not take it); `owed` = the removals its Host still owes other
// Hosts (whoever turned Control off; also while Control is on again): the stated gap of ADR-0023
// until they arrive.
export function controlPending(_holder: AccessTerminal, _snap: RegistrySnapshot, cross: CrossView): { on: boolean; hosts: HostControl[]; owed: HostControl[] } | null {
  const held = cross.held;
  const owed = held?.owed ?? [];
  const on = !!held?.on;
  const hosts: HostControl[] = held && on
    ? (cross.remote ?? []).filter(r => r.generation !== held.generation).map(r => ({ key: r.key, host: r.host, name: r.name, state: r.blocked ? "stale" as const : "pending" as const }))
    : [];
  return hosts.length || owed.length ? { on, hosts, owed } : null;
}

// Hosts whose own report says this Terminal still holds Control there while it is off on its
// Host (another Desktop's grant, or a removal that has not landed): whoever gave it.
export function survivingControl(on: boolean, cross: CrossView): RemoteControl[] {
  return on ? [] : (cross.remote ?? []).filter(r => typeof r.generation === "number");
}

// The holder's slot revision on the target's Host as this dialog shows it (that Host's list):
// what a change names so it is refused when the slot moved since. Undefined: no list.
export function slotRev(snap: RegistrySnapshot, holderWire: HostId, holderTerminal: string, targetWire: HostId, targetTerminal: string): number | undefined {
  const list = snap.live[targetWire];
  const me = refOn(snap, holderWire, holderTerminal);
  if (!list || !me) return undefined;
  const t = list.find(x => x.terminal === targetTerminal);
  if (!t) return undefined;
  const r = t.rights ?? {};
  return r.inbound?.find(l => sameRef(l.holder, me))?.rev ?? r.removed?.find(t => sameRef(t.holder, me))?.rev ?? 0;
}

// Link removals of this holder that wait for the target's Host.
export function removalsPending(holder: AccessTerminal, snap: RegistrySnapshot, cross: CrossView) {
  const me = refOn(snap, holder.wire, holder.terminal);
  return me ? cross.removals.filter(r => sameRef(r.holder, me)) : [];
}

// The display name of a Host by its sign key (a name from the Desktop's record otherwise).
export function hostNameOfKey(snap: RegistrySnapshot, key: string, fallback: string): string {
  const wire = snap.available.find(h => h.daemonKey === key)?.id;
  return wire ? hostLabel(snap, wire) : fallback || key.slice(0, 8);
}

// ── Requests ──

export type RequestView =
  | { kind: "control" }
  // Remove a device from the Ring. `role` is the device's label as Settings → Ring shows it.
  | { kind: "ring-remove"; device: string; role: string; shortKey: string; expiresAtMs: number; expired: boolean; removal: string }
  // A kind this Desktop does not know: shown as such, never granted.
  | { kind: "unknown" }
  // The request names a target: found and available, or (`unavailable`) found but disabled,
  // or `missing` (not in any list). Only a found, available target is granted without a pick.
  | { kind: "link-named"; candidate: LinkCandidate | null; missing: boolean; unavailable?: CandidateDisabled; asksAnswer: boolean }
  // Only words: the person must pick the target.
  | { kind: "link-hint"; hint: string; asksAnswer: boolean };

// A device's label for its Ring role, the same words as Settings → Ring.
export function ringRoleLabel(member: { role: string; kind: string }): string {
  return fmtc(kindKey({ role: member.role, kind: member.kind || null } as Pick<MemberView, "kind" | "role">));
}

export const ringRemoveExpired = (expiresAtMs: number, now: number): boolean => now >= expiresAtMs;

// The time left until `expiresAtMs`, as m:ss (rounded up, never below 0:00).
export function timeLeft(expiresAtMs: number, now: number): string {
  const s = Math.max(0, Math.ceil((expiresAtMs - now) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

export function ringRemoveView(right: Extract<RightRequest["right"], { kind: "ring-remove" }>, now: number): Extract<RequestView, { kind: "ring-remove" }> {
  return { kind: "ring-remove", device: right.member.name, role: ringRoleLabel(right.member), shortKey: right.member.key.slice(0, 8),
    expiresAtMs: right.expiresAtMs, expired: ringRemoveExpired(right.expiresAtMs, now), removal: right.removal };
}

export function requestView(req: RightRequest, holder: AccessTerminal, groups: CandidateGroup[], snap: RegistrySnapshot, now = Date.now()): RequestView {
  const right = req.right;
  if (right.kind === "control") return { kind: "control" };
  if (right.kind === "ring-remove") return ringRemoveView(right, now);
  if (right.kind !== "link") return { kind: "unknown" };
  const asksAnswer = !!right.answerPrompts;
  if (right.target) {
    const target = right.target;
    const found = groups.flatMap(g => g.candidates).find(c => refIs(snap, holder.wire, target, c.wire, c.terminal)) ?? null;
    if (!found) return { kind: "link-named", candidate: null, missing: true, asksAnswer };
    return { kind: "link-named", candidate: found, missing: false, ...(found.disabled ? { unavailable: found.disabled } : {}), asksAnswer };
  }
  return { kind: "link-hint", hint: right.targetHint ?? "", asksAnswer };
}

// ── Sidebar ──

// Pending requests per Project (keyed like `activeCountByProject`).
export function asksByProject(tabs: readonly Tab[], snap: RegistrySnapshot): Map<string, number> {
  const out = new Map<string, number>();
  for (const tab of tabs) {
    const key = keyOfTab(tab);
    const asks = key ? accessMarks(rightsOf(tab, snap)).asks : 0;
    if (key && asks) out.set(lookupKey(key), (out.get(lookupKey(key)) ?? 0) + asks);
  }
  return out;
}
