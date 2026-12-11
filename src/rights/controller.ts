// The "Agent access" dialog's state (ADR-0023, Lesani/xshell#176): one Terminal, one change at a
// time, and a confirmation before anything that gives more (Control, Answer prompts, a grant).
//
// The `terminals` list is the only authority for what a Terminal holds (D7): a reply never
// shows. A change stays pending until the list already shows it at the reply, or a list newer
// than the reply arrives, or an error returns. When no newer list comes within LIST_WAIT_MS
// (another Desktop may have undone the change before our reply, and its lists came first), the
// registry's list is fetched once more and the change settles on that, whatever it shows: never
// pending for ever, never settled by a list from before the reply. The dialog and its confirmation close when their
// Terminal closes or leaves the list, and every submit checks again first (D6).

import type { Tab } from "../types";
import { daemonHost } from "../hosts/localHost";
import { resolveHostAlias, type RegistrySnapshot } from "../hosts/registry";
import { changeRights, type SendRights } from "../hosts/rights";
import { invoke } from "@tauri-apps/api/core";
import type { HostId, RightsChange, TerminalInfo, TerminalRef } from "../hosts/types";
import { accessUnavailable, accessTerminalOf, infoOf, linkCandidates, refIs, wireOfRef } from "./model";
import { fmt, type AccessStringKey } from "./strings";

export interface AccessDialogTarget {
  tabId: string;
  host: HostId; // as every `host_*` command takes it
  wire: HostId;
  terminal: string;
  configGeneration: number | undefined;
  config: string;
}

// What waits for the person's confirmation. Names are captured when it opens: the person
// confirms exactly what they saw (D3).
export type AccessConfirm =
  | { kind: "control" }
  | { kind: "link-answer"; holder: string; target: TerminalRef; inbound: boolean }
  | { kind: "grant-control"; request: string }
  | { kind: "ring-remove"; request: string; device: string }
  | { kind: "grant-link"; request: string; target: TerminalRef; answerPrompts: boolean; holderName: string; targetName: string; existing?: { answerPrompts: boolean } };

export interface AccessPending {
  terminal: string; // the Terminal the change was sent to (the holder of a Link change)
  change: RightsChange;
  replied: boolean;
  listAtReply: TerminalInfo[] | null | undefined;
}

// A change whose outcome is unknown (timeout, indeterminate): its error stays until a list
// newer than the error shows the change, which then clears it.
export interface AccessUnconfirmed { terminal: string; change: RightsChange; listAtError: TerminalInfo[] | null | undefined }

export interface AccessDialogState extends AccessDialogTarget {
  confirm: AccessConfirm | null;
  pending: AccessPending | null;
  error: string | null;
  unconfirmed?: AccessUnconfirmed | null;
}

export interface AccessState { dialog: AccessDialogState | null }

// How long a replied change waits for a newer list before fetching one, and how long that fetch
// may take before the change settles anyway.
export const LIST_WAIT_MS = 1500;
export const LIST_REFRESH_MS = 5000;

const configOf = (snap: RegistrySnapshot, host: string) => JSON.stringify([snap.configs.find(c => c.id === host) ?? null, snap.available?.find(h => h.id === host || h.aliases.includes(host))?.daemonKey ?? null]);

export function captureAccessTarget(tab: Tab, snap: RegistrySnapshot): AccessDialogTarget | null {
  const at = accessTerminalOf(tab, snap);
  if (!at) return null;
  return { tabId: tab.id, host: at.host, wire: at.wire, terminal: at.terminal, configGeneration: snap.status[at.wire]?.configGeneration, config: configOf(snap, at.host) };
}

export function accessTargetMatches(target: AccessDialogTarget, tab: Tab, snap: RegistrySnapshot): boolean {
  return tab.id === target.tabId && tab.terminal === target.terminal && daemonHost(tab) === target.host
    && resolveHostAlias(snap, target.host) === target.wire
    && snap.status[target.wire]?.configGeneration === target.configGeneration && configOf(snap, target.host) === target.config;
}

// Whether a change needs the person's confirmation first: anything that gives more.
export function needsConfirmation(change: RightsChange): boolean {
  return (change.op === "control" && change.on) || (change.op === "link-set-answer" && change.answerPrompts)
    || (change.op === "link-add" && !!change.answerPrompts) || change.op === "grant";
}

const CODE_KEYS: Record<string, AccessStringKey> = {
  already_held: "access.err.alreadyHeld",
  limit_reached: "access.err.limit",
  not_agent: "access.err.notAgent",
  self_target: "access.err.self",
  unknown_terminal: "access.err.unknownTerminal",
  remote_unsupported: "access.err.remote",
  exited: "access.err.exited",
  person_only: "access.err.personOnly",
  main_window_only: "access.err.mainWindowOnly",
  "update-needed": "access.updateNeeded",
  offline: "access.menu.unavailable.offline",
  timeout: "access.err.notConfirmed",
  indeterminate: "access.err.notConfirmed",
};

// A Ring removal's own codes (slice 6): the Daemon's answer to the grant of a `ring-remove`
// request, and the command's own "not confirmed".
const RING_REMOVE_KEYS: Record<string, AccessStringKey> = {
  relay_offline: "access.ask.ringRemove.err.offline",
  conflict: "access.ask.ringRemove.err.conflict",
  uncertain: "access.ask.ringRemove.err.uncertain",
  timeout: "access.ask.ringRemove.err.uncertain",
  indeterminate: "access.ask.ringRemove.err.uncertain",
  desktop_busy: "access.ask.ringRemove.err.busy",
  no_desktop: "access.ask.ringRemove.err.noDesktop",
  no_right: "access.ask.ringRemove.err.noRight",
  caller_stale_run: "access.ask.ringRemove.err.staleRun",
  member_changed: "access.ask.ringRemove.err.changed",
  expired: "access.ask.ringRemove.err.expired",
  not_found: "access.err.requestGone",
  person_only: "access.err.personOnly",
  main_window_only: "access.err.mainWindowOnly",
  "update-needed": "access.updateNeeded",
  offline: "access.menu.unavailable.offline",
};

// What the answered row of a granted Ring removal says came of it (persisted by the Daemon).
export function ringRemoveOutcome(state: "given" | "declined" | "expired", outcome?: { state: string; code?: string }): string {
  if (outcome?.state === "removed") return fmt("access.ask.ringRemove.removed");
  if (outcome?.state === "uncertain") return fmt("access.ask.ringRemove.err.uncertain");
  if (outcome?.state === "failed") {
    const key = outcome.code ? RING_REMOVE_KEYS[outcome.code] : undefined;
    return key ? fmt(key) : fmt("access.ask.ringRemove.err.failed", { error: outcome.code ?? "" });
  }
  if (state === "given") return fmt("access.ask.ringRemove.approved");
  return state === "declined" ? fmt("access.ask.ringRemove.declined") : fmt("access.ask.ringRemove.expired");
}

// Codes whose change may or may not have happened.
const UNCONFIRMED = new Set(["timeout", "indeterminate", "uncertain"]);
// The error's code; a Daemon text that reached us whole (`remote`, `<code>: <message>`) by its prefix.
const errorCode = (e: unknown): string => {
  const code = typeof e === "object" && e && typeof (e as { code?: unknown }).code === "string" ? (e as { code: string }).code : "";
  const message = typeof e === "object" && e && typeof (e as { message?: unknown }).message === "string" ? (e as { message: string }).message : "";
  return code === "remote" ? /^([a-z_]+):/.exec(message)?.[1] ?? code : code;
};

// The message for a refused or unconfirmed change; null when the refusal is the wanted end
// (a Link to remove that is already gone).
// `ringRemove`: the change is the grant of a `ring-remove` request (its own messages).
export function accessError(e: unknown, change: RightsChange, ringRemove = false): string | null {
  let code = typeof e === "object" && e && typeof (e as { code?: unknown }).code === "string" ? (e as { code: string }).code : "";
  let message = typeof e === "object" && e && typeof (e as { message?: unknown }).message === "string" ? (e as { message: string }).message : e instanceof Error ? e.message : String(e);
  // A Daemon text that reached us whole: `<code>: <message>` (D8).
  const prefixed = code === "remote" ? /^([a-z_]+): ?(.*)$/s.exec(message) : null;
  if (prefixed) { code = prefixed[1]; message = prefixed[2]; }
  if (ringRemove) {
    const key = RING_REMOVE_KEYS[code];
    return key ? fmt(key) : fmt("access.ask.ringRemove.err.failed", { error: message || code });
  }
  if (code === "not_found") {
    if (change.op === "grant" || change.op === "decline") return fmt("access.err.requestGone");
    if (change.op === "link-remove") return null;
  }
  const key = CODE_KEYS[code];
  return key ? fmt(key) : fmt("access.err.failed", { error: message || code });
}

// Whether a Terminal's rights in the list already show the change.
function reflects(info: TerminalInfo | undefined, change: RightsChange, snap: RegistrySnapshot, wire: HostId): boolean {
  const r = info?.rights ?? {};
  const link = (t: TerminalRef) => r.links?.find(l => refIs(snap, wire, l.target, wireOfRef(snap, wire, t) ?? "", t.terminal));
  switch (change.op) {
    case "control": return !!r.control === change.on;
    case "link-add": return !!link(change.target);
    case "link-set-answer": return link(change.target)?.answerPrompts === change.answerPrompts;
    case "link-remove": return !link(change.target);
    case "grant": case "decline": return !r.requests?.some(q => q.id === change.request);
  }
}

export class AgentAccessController {
  private state: AccessState = { dialog: null };
  private listeners = new Set<() => void>();
  constructor(
    private tabs: () => Tab[],
    private snapshot: () => RegistrySnapshot,
    private send: SendRights = invoke,
    // Fetches the `terminals` lists again (the registry's `hosts_status` snapshot).
    private refresh: () => Promise<void> = async () => {},
  ) {}
  subscribe = (listener: () => void) => { this.listeners.add(listener); return () => { this.listeners.delete(listener); }; };
  getSnapshot = () => this.state;
  private emit(dialog: AccessDialogState | null) { this.state = { dialog }; for (const l of this.listeners) l(); }
  private patch(change: Partial<AccessDialogState>) { if (this.state.dialog) this.emit({ ...this.state.dialog, ...change }); }

  open(tab: Tab): boolean {
    const snap = this.snapshot();
    if (accessUnavailable(tab, snap)) return false;
    const target = captureAccessTarget(tab, snap);
    if (!target) return false;
    this.emit({ ...target, confirm: null, pending: null, error: null });
    return true;
  }

  // The Tab the dialog is for, while it still shows that Terminal and the list (when known) has it.
  currentTab(): Tab | undefined {
    const d = this.state.dialog;
    if (!d) return undefined;
    const snap = this.snapshot();
    const tab = this.tabs().find(t => accessTargetMatches(d, t, snap));
    const list = snap.live[d.wire];
    if (!tab || (list && !list.some(t => t.terminal === d.terminal))) return undefined;
    return tab;
  }

  // Call on every Tab or registry change.
  invalidate = () => {
    const d = this.state.dialog;
    if (!d) return;
    if (!this.currentTab()) { this.dismiss(); return; }
    const u = d.unconfirmed;
    if (u) {
      const snap = this.snapshot();
      if (snap.live[d.wire] !== u.listAtError && reflects(infoOf(snap, d.wire, u.terminal), u.change, snap, d.wire)) this.patch({ error: null, unconfirmed: null });
    }
    const p = this.state.dialog?.pending;
    if (p?.replied) {
      const snap = this.snapshot();
      if (snap.live[d.wire] !== p.listAtReply || reflects(infoOf(snap, d.wire, p.terminal), p.change, snap, d.wire)) this.patch({ pending: null });
    }
  };

  dismiss = () => { this.emit(null); };

  // A change of the dialog's Terminal (or, for an inbound Link, of its holder `terminal`).
  // Anything that gives more asks first; the rest is sent at once.
  change = (change: RightsChange, terminal?: string) => {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const holder = terminal ?? d.terminal;
    if (change.op === "control" && change.on) { this.patch({ confirm: { kind: "control" }, error: null }); return; }
    if (change.op === "link-set-answer" && change.answerPrompts) {
      this.patch({ confirm: { kind: "link-answer", holder, target: change.target, inbound: holder !== d.terminal }, error: null }); return;
    }
    if (needsConfirmation(change)) return; // grants go through requestGrant
    void this.submit(holder, change);
  };

  // Grant one of the dialog Terminal's requests: always confirmed first, with the exact target
  // (picked, or the named one found in the list) and the person's own Answer prompts choice.
  requestGrant = (request: string, pick?: { target: TerminalRef; holderName: string; targetName: string; answerPrompts: boolean; existing?: { answerPrompts: boolean } }) => {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const req = infoOf(this.snapshot(), d.wire, d.terminal)?.rights?.requests?.find(q => q.id === request);
    if (!req) { this.patch({ error: fmt("access.err.requestGone") }); return; }
    if (req.right.kind === "control") { this.patch({ confirm: { kind: "grant-control", request }, error: null }); return; }
    if (req.right.kind !== "link" || !pick) return; // a Ring removal goes through grantRingRemove; an unknown kind is never granted
    this.patch({ confirm: { kind: "grant-link", request, ...pick }, error: null });
  };

  // Approve a `ring-remove` request: always confirmed first (destructive; Cancel has the focus).
  // Once confirmed it may take up to ~45 s: the Desktop on the requester's Host removes the
  // device through the Relay before the Daemon answers. Nothing is sent once it has expired.
  grantRingRemove = (request: string, now = Date.now()) => {
    const d = this.state.dialog;
    if (!d || d.pending || d.confirm) return;
    const req = infoOf(this.snapshot(), d.wire, d.terminal)?.rights?.requests?.find(q => q.id === request);
    if (!req || req.right.kind !== "ring-remove") { this.patch({ error: fmt("access.err.requestGone") }); return; }
    if (now >= req.right.expiresAtMs) { this.patch({ error: fmt("access.ask.ringRemove.err.expired") }); return; }
    this.patch({ confirm: { kind: "ring-remove", request, device: req.right.member.name }, error: null });
  };

  cancelConfirm = () => { this.patch({ confirm: null }); };

  confirm = async () => {
    const d = this.state.dialog;
    const c = d?.confirm;
    if (!d || !c || d.pending) return;
    const snap = this.snapshot();
    const tab = this.currentTab();
    if (!tab) { this.dismiss(); return; }
    const unavailable = accessUnavailable(tab, snap);
    if (unavailable) { this.patch({ confirm: null, error: unavailable }); return; }
    const rights = infoOf(snap, d.wire, d.terminal)?.rights;
    if (c.kind === "control") return this.submit(d.terminal, { op: "control", on: true });
    if (c.kind === "link-answer") {
      const holderRights = c.inbound ? infoOf(snap, d.wire, c.holder)?.rights : rights;
      if (!holderRights?.links?.some(l => refIs(snap, d.wire, l.target, wireOfRef(snap, d.wire, c.target) ?? "", c.target.terminal))) {
        this.patch({ confirm: null, error: fmt("access.err.unknownTerminal") }); return;
      }
      return this.submit(c.holder, { op: "link-set-answer", target: c.target, answerPrompts: true });
    }
    if (!rights?.requests?.some(q => q.id === c.request)) { this.patch({ confirm: null, error: fmt("access.err.requestGone") }); return; }
    if (c.kind === "ring-remove") {
      const req = rights.requests.find(q => q.id === c.request);
      if (req?.right.kind !== "ring-remove") { this.patch({ confirm: null, error: fmt("access.err.requestGone") }); return; }
      if (Date.now() >= req.right.expiresAtMs) { this.patch({ confirm: null, error: fmt("access.ask.ringRemove.err.expired") }); return; }
      return this.submit(d.terminal, { op: "grant", request: c.request }, true);
    }
    if (c.kind === "grant-control") return this.submit(d.terminal, { op: "grant", request: c.request });
    const holder = { host: d.host, wire: d.wire, terminal: d.terminal };
    const target = c.target;
    const candidate = linkCandidates(holder, this.tabs(), snap, "grant").flatMap(g => g.candidates).find(x => refIs(snap, d.wire, target, x.wire, x.terminal));
    if (!candidate || candidate.disabled) { this.patch({ confirm: null, error: fmt("access.err.unknownTerminal") }); return; }
    // The Link changed since the confirmation opened: show what the grant does now, send nothing.
    if (candidate.existing?.answerPrompts !== c.existing?.answerPrompts) {
      const { existing: _was, ...rest } = c;
      this.patch({ confirm: { ...rest, ...(candidate.existing ? { existing: candidate.existing } : {}) } }); return;
    }
    return this.submit(d.terminal, { op: "grant", request: c.request, target: candidate.ref, answerPrompts: c.answerPrompts });
  };

  private async submit(terminal: string, change: RightsChange, ringRemove = false) {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const tab = this.currentTab();
    if (!tab) { this.dismiss(); return; }
    const unavailable = accessUnavailable(tab, this.snapshot());
    if (unavailable) { this.patch({ confirm: null, error: unavailable }); return; }
    const pending: AccessPending = { terminal, change, replied: false, listAtReply: undefined };
    this.patch({ confirm: null, error: null, unconfirmed: null, pending });
    let error: string | null = null, ok = false, unknown = false;
    try { await changeRights(d.host, terminal, change, this.send); ok = true; } catch (e) { error = accessError(e, change, ringRemove); unknown = UNCONFIRMED.has(errorCode(e)); }
    const now = this.state.dialog;
    if (!now || now.pending !== pending) return; // dismissed or replaced meanwhile
    if (!ok) {
      this.patch({ pending: null, error, unconfirmed: unknown ? { terminal, change, listAtError: this.snapshot().live[now.wire] } : null });
      return;
    }
    const snap = this.snapshot();
    const settled = reflects(infoOf(snap, now.wire, terminal), change, snap, now.wire);
    if (settled) { this.patch({ pending: null }); return; }
    const waiting: AccessPending = { ...pending, replied: true, listAtReply: snap.live[now.wire] };
    this.patch({ pending: waiting });
    setTimeout(() => { void this.settleWithFreshList(waiting); }, LIST_WAIT_MS);
  }

  // No newer list came for a replied change: fetch the lists once (bounded) and settle.
  private async settleWithFreshList(waiting: AccessPending) {
    if (this.state.dialog?.pending !== waiting) return; // settled, failed or dismissed meanwhile
    let timer: ReturnType<typeof setTimeout> | undefined;
    const bound = new Promise<void>(resolve => { timer = setTimeout(resolve, LIST_REFRESH_MS); });
    try { await Promise.race([this.refresh().catch(() => {}), bound]); } finally { clearTimeout(timer); }
    if (this.state.dialog?.pending === waiting) this.patch({ pending: null });
  }
}
