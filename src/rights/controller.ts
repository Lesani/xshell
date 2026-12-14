// The "Agent access" dialog's state (ADR-0023, Lesani/xshell#176, #177): one Terminal, one change
// at a time, and a confirmation before anything that gives more (Control, Answer prompts, a grant).
//
// The `terminals` list is the only authority for what a Terminal holds (D7): a reply never
// shows. A change stays pending until the list already shows it at the reply, or a list newer
// than the reply arrives, or an error returns. When no newer list comes within LIST_WAIT_MS
// (another Desktop may have undone the change before our reply, and its lists came first), the
// registry's list is fetched once more and the change settles on that, whatever it shows: never
// pending for ever, never settled by a list from before the reply. The dialog and its confirmation close when their
// Terminal closes or leaves the list, and every submit checks again first (D6).
//
// A Link whose holder and target are on two Hosts (slice 5) is one change for the person: one
// confirmation naming holder, target and both Hosts, then the Desktop's two-Host sequence
// (`host_link_across`: the target's Host first, decided on its authoritative read). Each change
// names the slot revision the dialog showed (`rev`), so it is refused when the slot moved since.
// Its list to watch is the target's Host's (the authority). Control, and a granted Control
// request, are set on every Host of the Ring when the Desktop knows other Hosts
// (`host_control_across`). Every confirmation carries a token: OK confirms exactly the change
// it showed, never one that replaced it meanwhile.

import type { Tab } from "../types";
import { daemonHost } from "../hosts/localHost";
import { resolveHostAlias, type RegistrySnapshot } from "../hosts/registry";
import { changeControlAcross, changeLinkAcross, changeRights, type LinkChange, type LinkDone, type LinkEnds, type SendRights } from "../hosts/rights";
import { invoke } from "@tauri-apps/api/core";
import type { HostId, RightsChange, TerminalInfo, TerminalRef } from "../hosts/types";
import type { MemberView } from "../ring/types";
import { accessUnavailable, accessTerminalOf, existingLink, hostKeyOf, hostLabel, hostNameIn, infoOf, linkCandidates, refIs, slotRev, terminalName, wireOfRef } from "./model";
import { fmt, type AccessStringKey } from "./strings";

export interface AccessDialogTarget {
  tabId: string;
  host: HostId; // as every `host_*` command takes it
  wire: HostId;
  terminal: string;
  configGeneration: number | undefined;
  config: string;
}

// What waits for the person's confirmation. Names (and, across Hosts, the slot revision `rev`)
// are captured when it opens: the person confirms exactly what they saw (D3). `holderWire`: an
// inbound Link's holder on another Host. `token`: which confirmation OK answers.
export type AccessConfirm = { token: number } & (
  | { kind: "control" }
  | { kind: "link-answer"; holder: string; target: TerminalRef; inbound: boolean; holderWire?: HostId; holderName: string; targetName: string; rev?: number }
  | { kind: "link-add"; target: TerminalRef; holderName: string; targetName: string; holderHost: string; targetHost: string; rev?: number }
  | { kind: "grant-control"; request: string }
  | { kind: "ring-remove"; request: string; device: string }
  | { kind: "grant-link"; request: string; target: TerminalRef; answerPrompts: boolean; holderName: string; targetName: string; existing?: { answerPrompts: boolean }; rev?: number });

// What opens a confirmation (the controller adds the token).
type Distribute<T> = T extends unknown ? Omit<T, "token"> : never;
export type AccessConfirmRequest = Distribute<AccessConfirm>;

export interface AccessPending {
  terminal: string; // the Terminal the change was sent to (the holder of a Link change)
  change: RightsChange;
  replied: boolean;
  listAtReply: TerminalInfo[] | null | undefined;
  // A change across Hosts: the Host whose list decides, and what it must show.
  watch?: HostId;
  check?: (snap: RegistrySnapshot) => boolean;
}

// A change whose outcome is unknown (timeout, indeterminate): its error stays until a list
// newer than the error shows the change, which then clears it.
export interface AccessUnconfirmed {
  terminal: string; change: RightsChange; listAtError: TerminalInfo[] | null | undefined;
  watch?: HostId; check?: (snap: RegistrySnapshot) => boolean;
}

export interface AccessDialogState extends AccessDialogTarget {
  confirm: AccessConfirm | null;
  pending: AccessPending | null;
  error: string | null;
  unconfirmed?: AccessUnconfirmed | null;
  // What the person should know after a change went through (a Host that catches up later).
  note?: AccessNote | null;
}

// A note after a change. `removal`: the Link removal the Desktop still owes another Host; the
// note holds only while the Desktop's record of what it owes (`cross_host_pending`) has it, and
// goes with the first read after it that does not (the panel drops it, see `dropNote`).
export interface AccessNote { text: string; removal?: { holder: string; target: string } }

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
  host_needs_update: "access.updateNeeded",
  offline: "access.menu.unavailable.offline",
  host_offline: "access.err.bothHosts",
  timeout: "access.err.notConfirmed",
  indeterminate: "access.err.notConfirmed",
  conflict: "access.err.conflict",
  save_failed: "access.err.saveFailed",
  "half-linked": "access.err.halfLinked",
  unknown_host: "access.err.unknownHost",
  "unknown-host": "access.err.unknownHost",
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
// `across`: a change on two Hosts.
export function accessError(e: unknown, change: RightsChange, ringRemove = false, across = false): string | null {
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
  if (across && code === "offline") return fmt("access.err.bothHosts");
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
    case "grant": case "decline": case "grant-given": return !r.requests?.some(q => q.id === change.request);
  }
}

// A Link change of the dialog, resolved to its two Hosts.
interface Across { ends: LinkEnds; change: LinkChange; check: (snap: RegistrySnapshot) => boolean }

function linkChangeOf(change: RightsChange, rev: number | undefined): LinkChange | null {
  const seen = rev === undefined ? {} : { rev };
  switch (change.op) {
    case "link-add": return { op: "add", answerPrompts: !!change.answerPrompts, ...seen };
    case "link-set-answer": return { op: "set-answer", answerPrompts: change.answerPrompts, ...seen };
    case "link-remove": return { op: "remove", ...seen };
    default: return null;
  }
}

export class AgentAccessController {
  private state: AccessState = { dialog: null };
  private listeners = new Set<() => void>();
  private tokens = 0;
  // Ended with its Terminal binding: no more sends, outcomes or timers.
  private disposed = false;
  private timers = new Set<ReturnType<typeof setTimeout>>();
  private wakers = new Set<() => void>();
  constructor(
    private tabs: () => Tab[],
    private snapshot: () => RegistrySnapshot,
    private send: SendRights = invoke,
    // Fetches the `terminals` lists again (the registry's `hosts_status` snapshot).
    private refresh: () => Promise<void> = async () => {},
    // The Ring's members (`ring:status`), for this computer's name in a sentence.
    private members: () => readonly MemberView[] | null = () => null,
  ) {}
  private ask(confirm: AccessConfirmRequest) {
    this.patch({ confirm: { ...confirm, token: ++this.tokens } as AccessConfirm, error: null, note: null });
  }
  private terminalName(wire: HostId, terminal: string): string {
    return terminalName(this.tabs(), this.snapshot(), wire, terminal) ?? terminal.slice(0, 8);
  }
  subscribe = (listener: () => void) => { this.listeners.add(listener); return () => { this.listeners.delete(listener); }; };
  getSnapshot = () => this.state;
  private emit(dialog: AccessDialogState | null) { this.state = { dialog }; for (const l of this.listeners) l(); }
  private patch(change: Partial<AccessDialogState>) { if (this.state.dialog) this.emit({ ...this.state.dialog, ...change }); }

  open(tab: Tab): boolean {
    if (this.disposed) return false;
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
      const watch = u.watch ?? d.wire;
      const shows = u.check ? u.check(snap) : reflects(infoOf(snap, d.wire, u.terminal), u.change, snap, d.wire);
      if (snap.live[watch] !== u.listAtError && shows) this.patch({ error: null, unconfirmed: null });
    }
    const p = this.state.dialog?.pending;
    if (p?.replied) {
      const snap = this.snapshot();
      const watch = p.watch ?? d.wire;
      const shows = p.check ? p.check(snap) : reflects(infoOf(snap, d.wire, p.terminal), p.change, snap, d.wire);
      if (snap.live[watch] !== p.listAtReply || shows) this.patch({ pending: null });
    }
  };

  dismiss = () => { this.emit(null); };

  // A removal note whose removal the Desktop no longer owes (a read after the note showed it gone).
  dropNote = (note: AccessNote) => { if (this.state.dialog?.note === note) this.patch({ note: null }); };

  // The panel showed what is here and closes (or leaves the screen): the outcome of a finished
  // change (its error, an unknown outcome, a note) has been seen and goes, as it did when the
  // dialog closed. A note of a removal still owed stays (it is still true); a pending change
  // and an open confirmation are not outcomes and stay.
  acknowledge = () => {
    const d = this.state.dialog;
    if (!d || (!d.error && !d.unconfirmed && !(d.note && !d.note.removal))) return;
    this.patch({ error: null, unconfirmed: null, ...(d.note && !d.note.removal ? { note: null } : {}) });
  };

  // The Terminal binding ended (its Tab closed or now shows another Terminal): the fallback
  // timers stop, a reply still on its way is dropped, and nothing can be opened again.
  dispose = () => {
    if (this.disposed) return;
    this.disposed = true;
    for (const t of this.timers) clearTimeout(t);
    this.timers.clear();
    for (const wake of this.wakers) wake();
    this.wakers.clear();
    this.emit(null);
    this.listeners.clear();
  };
  get isDisposed() { return this.disposed; }

  private later(fn: () => void, ms: number) {
    const t = setTimeout(() => { this.timers.delete(t); fn(); }, ms);
    this.timers.add(t);
    return t;
  }

  // A Link change whose two ends are on two Hosts, or null (same Host). `holderWire`: the holder
  // of an inbound Link (`terminal`) on that Host; else the holder is the dialog's Terminal.
  // `seen`: the slot revision a confirmation captured (else the one the lists show now).
  private across(change: RightsChange, terminal: string, holderWire?: HostId, seen?: { rev?: number }): Across | null {
    const d = this.state.dialog;
    const target = change.op === "link-add" || change.op === "link-set-answer" || change.op === "link-remove" ? change.target : null;
    if (!d || !target) return null;
    const snap = this.snapshot();
    let ends: LinkEnds;
    if (holderWire && holderWire !== d.wire) {
      ends = { holderHost: holderWire, holder: terminal, targetHost: d.wire, target: d.terminal };
    } else {
      const wire = wireOfRef(snap, d.wire, target);
      if (!wire || wire === d.wire) return null;
      ends = { holderHost: d.wire, holder: d.terminal, targetHost: wire, target: target.terminal };
    }
    const rev = seen ? seen.rev : slotRev(snap, ends.holderHost, ends.holder, ends.targetHost, ends.target);
    const lc = linkChangeOf(change, rev);
    if (!lc) return null;
    const holder = { host: ends.holderHost, wire: ends.holderHost, terminal: ends.holder };
    const now = (s: RegistrySnapshot) => existingLink(holder, s, ends.targetHost, ends.target);
    const check = lc.op === "remove" ? (s: RegistrySnapshot) => !now(s)
      : lc.op === "add" ? (s: RegistrySnapshot) => !!now(s)
      : (s: RegistrySnapshot) => now(s)?.answerPrompts === lc.answerPrompts;
    return { ends, change: lc, check };
  }

  // Whether Control goes to every Host of the Ring: the Terminal's Host is in the Ring and the
  // Desktop knows another Host of it.
  private controlAcross(): boolean {
    const d = this.state.dialog;
    if (!d) return false;
    const snap = this.snapshot();
    return !!hostKeyOf(snap, d.wire) && snap.available.some(h => !!h.daemonKey && h.id !== d.wire);
  }

  // A change of the dialog's Terminal (or, for an inbound Link, of its holder `terminal`, on
  // Host `holderWire` when that is another Host). Anything that gives more asks first; the rest
  // is sent at once.
  change = (change: RightsChange, terminal?: string, holderWire?: HostId) => {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const holder = terminal ?? d.terminal;
    if (change.op === "control" && change.on) { this.ask({ kind: "control" }); return; }
    if (change.op === "link-set-answer" && change.answerPrompts) {
      const across = this.across(change, holder, holderWire);
      const inbound = holder !== d.terminal;
      const holderAt = across?.ends.holderHost ?? d.wire;
      const targetAt = across?.ends.targetHost ?? wireOfRef(this.snapshot(), d.wire, change.target) ?? d.wire;
      this.ask({
        kind: "link-answer", holder, target: change.target, inbound,
        holderName: this.terminalName(holderAt, holder), targetName: this.terminalName(targetAt, change.target.terminal),
        ...(holderWire && holderWire !== d.wire ? { holderWire } : {}),
        ...(across && across.change.rev !== undefined ? { rev: across.change.rev } : {}),
      });
      return;
    }
    if (needsConfirmation(change)) return; // grants go through requestGrant
    if (change.op === "control" && this.controlAcross()) { void this.submitControl(false); return; }
    const across = this.across(change, holder, holderWire);
    // A new Link to another Host: confirmed first, naming both Terminals and both Hosts.
    if (across && change.op === "link-add") {
      const snap = this.snapshot();
      this.ask({
        kind: "link-add", target: change.target,
        holderName: this.terminalName(across.ends.holderHost, across.ends.holder), targetName: this.terminalName(across.ends.targetHost, across.ends.target),
        holderHost: hostNameIn(snap, across.ends.holderHost, this.members()), targetHost: hostNameIn(snap, across.ends.targetHost, this.members()),
        ...(across.change.rev !== undefined ? { rev: across.change.rev } : {}),
      });
      return;
    }
    if (across) { void this.submitAcross(across, change); return; }
    void this.submit(holder, change);
  };

  // Grant one of the dialog Terminal's requests: always confirmed first, with the exact target
  // (picked, or the named one found in the list) and the person's own Answer prompts choice.
  requestGrant = (request: string, pick?: { target: TerminalRef; holderName: string; targetName: string; answerPrompts: boolean; existing?: { answerPrompts: boolean } }) => {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const req = infoOf(this.snapshot(), d.wire, d.terminal)?.rights?.requests?.find(q => q.id === request);
    if (!req) { this.patch({ error: fmt("access.err.requestGone") }); return; }
    if (req.right.kind === "control") { this.ask({ kind: "grant-control", request }); return; }
    if (req.right.kind !== "link" || !pick) return; // a Ring removal goes through grantRingRemove; an unknown kind is never granted
    // A target on another Host: the holder's slot revision there as this confirmation shows it
    // (final review, finding 5); OK sends exactly that one.
    const snap = this.snapshot();
    const wire = wireOfRef(snap, d.wire, pick.target);
    const rev = wire && wire !== d.wire ? slotRev(snap, d.wire, d.terminal, wire, pick.target.terminal) : undefined;
    this.ask({ kind: "grant-link", request, ...pick, ...(rev === undefined ? {} : { rev }) });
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
    this.ask({ kind: "ring-remove", request, device: req.right.member.name });
  };

  cancelConfirm = () => { this.patch({ confirm: null }); };

  // `token`: the confirmation the person answered; another one (it replaced that one) is not
  // confirmed by it.
  confirm = async (token?: number) => {
    const d = this.state.dialog;
    const c = d?.confirm;
    if (!d || !c || d.pending) return;
    if (token !== undefined && token !== c.token) return;
    const snap = this.snapshot();
    const tab = this.currentTab();
    if (!tab) { this.dismiss(); return; }
    const unavailable = accessUnavailable(tab, snap);
    if (unavailable) { this.patch({ confirm: null, error: unavailable }); return; }
    const rights = infoOf(snap, d.wire, d.terminal)?.rights;
    if (c.kind === "control") return this.controlAcross() ? this.submitControl(true) : this.submit(d.terminal, { op: "control", on: true });
    if (c.kind === "link-add") {
      const change: RightsChange = { op: "link-add", target: c.target };
      const across = this.across(change, d.terminal, undefined, { rev: c.rev });
      if (!across) { this.patch({ confirm: null, error: fmt("access.err.conflict") }); return; }
      return this.submitAcross(across, change);
    }
    if (c.kind === "link-answer") {
      const change: RightsChange = { op: "link-set-answer", target: c.target, answerPrompts: true };
      const across = this.across(change, c.holder, c.holderWire, { rev: c.rev });
      // The target's Host decides on its own read whether the Link (at that revision) is there.
      if (across) return this.submitAcross(across, change);
      const holderRights = c.inbound ? infoOf(snap, d.wire, c.holder)?.rights : rights;
      if (!holderRights?.links?.some(l => refIs(snap, d.wire, l.target, wireOfRef(snap, d.wire, c.target) ?? "", c.target.terminal))) {
        this.patch({ confirm: null, error: fmt("access.err.unknownTerminal") }); return;
      }
      return this.submit(c.holder, change);
    }
    if (!rights?.requests?.some(q => q.id === c.request)) { this.patch({ confirm: null, error: fmt("access.err.requestGone") }); return; }
    if (c.kind === "ring-remove") {
      const req = rights.requests.find(q => q.id === c.request);
      if (req?.right.kind !== "ring-remove") { this.patch({ confirm: null, error: fmt("access.err.requestGone") }); return; }
      if (Date.now() >= req.right.expiresAtMs) { this.patch({ confirm: null, error: fmt("access.ask.ringRemove.err.expired") }); return; }
      return this.submit(d.terminal, { op: "grant", request: c.request }, true);
    }
    if (c.kind === "grant-control") return this.controlAcross() ? this.submitControl(true, c.request) : this.submit(d.terminal, { op: "grant", request: c.request });
    const holder = { host: d.host, wire: d.wire, terminal: d.terminal };
    const target = c.target;
    const candidate = linkCandidates(holder, this.tabs(), snap, "grant").flatMap(g => g.candidates).find(x => refIs(snap, d.wire, target, x.wire, x.terminal));
    if (!candidate || candidate.disabled) { this.patch({ confirm: null, error: fmt("access.err.unknownTerminal") }); return; }
    // The Link changed since the confirmation opened: show what the grant does now (a new
    // confirmation, its own token), send nothing.
    if (candidate.existing?.answerPrompts !== c.existing?.answerPrompts) {
      const { existing: _was, token: _token, rev: _rev, ...rest } = c;
      const rev = candidate.wire !== d.wire ? slotRev(snap, d.wire, d.terminal, candidate.wire, candidate.terminal) : undefined;
      this.ask({ ...rest, ...(candidate.existing ? { existing: candidate.existing } : {}), ...(rev === undefined ? {} : { rev }) }); return;
    }
    if (candidate.wire !== d.wire) {
      // Another Desktop replaced the Link (even with the same Answer prompts) since the
      // confirmation opened: refused, nothing sent.
      const now = slotRev(snap, d.wire, d.terminal, candidate.wire, candidate.terminal);
      if (now !== c.rev) { this.patch({ confirm: null, error: fmt("access.err.conflict") }); return; }
      return this.grantAcross(c.request, candidate.wire, candidate.terminal, c.answerPrompts, c.rev);
    }
    return this.submit(d.terminal, { op: "grant", request: c.request, target: candidate.ref, answerPrompts: c.answerPrompts });
  };

  // E10: a request whose target is on another Host: one two-Host sequence with the request. The
  // Desktop reads the target's Host first: a new Link is given; onto a Link that is there it
  // raises Answer prompts if the person chose it; then the holder's Host records the request as
  // given (never on a cached Link alone).
  private async grantAcross(request: string, wire: HostId, terminal: string, answerPrompts: boolean, rev: number | undefined) {
    const d = this.state.dialog!;
    const ends: LinkEnds = { holderHost: d.wire, holder: d.terminal, targetHost: wire, target: terminal };
    const holder = { host: d.wire, wire: d.wire, terminal: d.terminal };
    const given = (s: RegistrySnapshot) => !infoOf(s, d.wire, d.terminal)?.rights?.requests?.some(q => q.id === request);
    const ref = { host: hostKeyOf(this.snapshot(), wire) ?? undefined, terminal };
    const change: RightsChange = { op: "grant", request, target: ref, answerPrompts };
    const linked = (s: RegistrySnapshot) => !!existingLink(holder, s, wire, terminal) && given(s);
    return this.submitAcross({ ends, change: { op: "add", answerPrompts, request, ...(rev === undefined ? {} : { rev }) }, check: linked }, change, true);
  }

  private async submit(terminal: string, change: RightsChange, ringRemove = false) {
    const d = this.state.dialog;
    if (!d) return;
    return this.run(terminal, change, async () => { await changeRights(d.host, terminal, change, this.send); return null; }, { ringRemove });
  }

  private async submitAcross(across: Across, change: RightsChange, request = false) {
    const snap = this.snapshot();
    const holderName = hostLabel(snap, across.ends.holderHost), targetName = hostLabel(snap, across.ends.targetHost);
    const note = (done: LinkDone): AccessNote | null => done.pending
      ? { text: fmt("access.note.removalPending", { host: targetName }), removal: { holder: across.ends.holder, target: across.ends.target } }
      : done.holderError ? { text: request ? fmt("access.note.requestOpen") : fmt("access.note.holderLater", { host: holderName }) } : null;
    return this.run(across.ends.holder, change, async () => note(await changeLinkAcross(across.ends, across.change, this.send)),
      { watch: across.ends.targetHost, check: across.check, across: true });
  }

  // Control on every Host; with `request`, turning it on grants that Control request.
  private async submitControl(on: boolean, request?: string) {
    const d = this.state.dialog;
    if (!d) return;
    const change: RightsChange = request ? { op: "grant", request } : { op: "control", on };
    return this.run(d.terminal, change, async () => { await changeControlAcross(d.wire, d.terminal, on, request, this.send); return null; });
  }

  // Send a change and keep it pending until the list that decides shows it (see the top).
  // `send` answers a note for the person, or null.
  private async run(terminal: string, change: RightsChange, send: () => Promise<AccessNote | null>,
    opts: { watch?: HostId; check?: (snap: RegistrySnapshot) => boolean; across?: boolean; ringRemove?: boolean } = {}) {
    const d = this.state.dialog;
    if (!d || d.pending) return;
    const tab = this.currentTab();
    if (!tab) { this.dismiss(); return; }
    const unavailable = accessUnavailable(tab, this.snapshot());
    if (unavailable) { this.patch({ confirm: null, error: unavailable }); return; }
    const watched = { ...(opts.watch ? { watch: opts.watch } : {}), ...(opts.check ? { check: opts.check } : {}) };
    const pending: AccessPending = { terminal, change, replied: false, listAtReply: undefined, ...watched };
    this.patch({ confirm: null, error: null, unconfirmed: null, note: null, pending });
    let error: string | null = null, ok = false, unknown = false, note: AccessNote | null = null;
    try { note = await send(); ok = true; } catch (e) { error = accessError(e, change, opts.ringRemove, opts.across); unknown = UNCONFIRMED.has(errorCode(e)); }
    const now = this.state.dialog;
    if (!now || now.pending !== pending) return; // dismissed or replaced meanwhile
    const watch = opts.watch ?? now.wire;
    if (!ok) {
      this.patch({ pending: null, error, unconfirmed: unknown ? { terminal, change, listAtError: this.snapshot().live[watch], ...watched } : null });
      return;
    }
    const snap = this.snapshot();
    const settled = opts.check ? opts.check(snap) : reflects(infoOf(snap, now.wire, terminal), change, snap, now.wire);
    if (settled) { this.patch({ pending: null, note }); return; }
    const waiting: AccessPending = { ...pending, replied: true, listAtReply: snap.live[watch] };
    this.patch({ pending: waiting, note });
    this.later(() => { void this.settleWithFreshList(waiting); }, LIST_WAIT_MS);
  }

  // No newer list came for a replied change: fetch the lists once (bounded) and settle.
  private async settleWithFreshList(waiting: AccessPending) {
    if (this.state.dialog?.pending !== waiting) return; // settled, failed or dismissed meanwhile
    let timer: ReturnType<typeof setTimeout> | undefined;
    let wake: (() => void) | undefined;
    const bound = new Promise<void>(resolve => { wake = resolve; timer = this.later(resolve, LIST_REFRESH_MS); });
    this.wakers.add(wake!);
    try { await Promise.race([this.refresh().catch(() => {}), bound]); } finally { if (timer) { clearTimeout(timer); this.timers.delete(timer); } this.wakers.delete(wake!); }
    if (!this.disposed && this.state.dialog?.pending === waiting) this.patch({ pending: null });
  }
}
