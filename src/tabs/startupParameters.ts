import type { Tab } from "../types";
import { AGENTS, AGENT_IDS, type AgentId } from "../agents";
import { fmt, type StringKey } from "../hosts/strings";
import { isUsableStatus } from "../hosts/registry";
import { daemonHost } from "../hosts/localHost";
import type { LaunchSpec, TerminalInfo } from "../hosts/types";
import { relaunchBlocked, type RelaunchContext } from "./skipPermissions";

// Startup Parameters (Lesani/xshell#141): the rules of the Tab's button, the popover's draft,
// the offered lists and the Daemon's refusals. Pure: no React, no store, no invoke.
// A Startup Parameter is the text as the user typed it, trimmed: one entry, such as
// `--model opus`. The Daemon splits it into argv words and refuses what it cannot take.

export const MAX_PARAMS = 16;        // per session (P-1; xshell-protocol STARTUP_PARAMETERS_MAX)
export const MAX_PARAM_BYTES = 200;  // UTF-8 bytes (P-1; STARTUP_PARAMETER_MAX_BYTES)

// ── The button ──────────────────────────────────────────────────────

export type ParamsButtonState =
  | { kind: "hidden" }
  | { kind: "disabled"; reason: string }
  | { kind: "available" };

// The Terminal's spec from the live list (ADR-0001), never from the Tab.
function liveSpec(tab: Tab, live: TerminalInfo[] | null | undefined): LaunchSpec | undefined {
  return tab.terminal ? live?.find(i => i.terminal === tab.terminal)?.spec : undefined;
}

// The agent runs inside a wrapping shell (`shellId`/`shellCommand`): the Daemon refuses
// Startup Parameters there (A9), so the button says so instead of offering them.
export function isWrapped(spec: LaunchSpec | undefined): boolean {
  const set = (v: string | null | undefined) => !!v && v.length > 0;
  return !!spec && (set(spec.shellCommand) || set(spec.shellId));
}

// Hidden for raw shells, unknown agents and in-process Tabs (the in-process PTY is reached only
// in tests, B2). Shown on every agent Terminal of a Daemon, with or without a skip-permissions
// flag (P-5, P-13, B4), without a capability check (G1). Disabled by the shared Relaunch rule,
// except that an ended agent Terminal with a session can be started again (B3), and by a
// wrapping shell (B6).
export function paramsButtonState(tab: Tab, c: RelaunchContext): ParamsButtonState {
  if ((tab.shellMode || "claude") === "raw") return { kind: "hidden" };
  if (!AGENTS[(tab.agent || "claude") as AgentId]) return { kind: "hidden" };
  if (!daemonHost(tab) || !tab.terminal) return { kind: "hidden" };
  if (isUsableStatus(c.status) && isWrapped(liveSpec(tab, c.live))) return { kind: "disabled", reason: fmt("tab.params.disabled.wrapped") };
  const reason = relaunchBlocked(tab, c, { endedOk: true });
  return reason ? { kind: "disabled", reason } : { kind: "available" };
}

// The Terminal's list from the live spec, never from the Tab. [] when none.
export function paramsOf(tab: Tab, live: TerminalInfo[] | null | undefined): string[] {
  return [...(liveSpec(tab, live)?.startupParameters ?? [])];
}

// ── Entries ─────────────────────────────────────────────────────────

export type EntryError = "empty" | "tooLong" | "control";
export type EntryCheck = { ok: true; entry: string } | { ok: false; error: EntryError };

const CONTROL = /\p{Cc}/u;
const utf8 = new TextEncoder();

// Typed text -> entry, by the checks that need no agent knowledge (as xshell-protocol's
// `check_entry`): trimmed, not empty, at most 200 bytes, no control character.
export function checkEntry(text: string): EntryCheck {
  const entry = text.trim();
  if (!entry) return { ok: false, error: "empty" };
  if (utf8.encode(entry).length > MAX_PARAM_BYTES) return { ok: false, error: "tooLong" };
  if (CONTROL.test(entry)) return { ok: false, error: "control" };
  return { ok: true, entry };
}

// Order-insensitive equality of two lists of entries (entries never repeat).
export function sameSet(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  const s = new Set(a);
  return b.every(e => s.has(e));
}

// ── The popover's draft ─────────────────────────────────────────────

export interface ParamsDraft {
  base: string[];      // the spec when the draft was made or last followed
  ticked: string[];    // ticked entries, in the order the user ticked or typed them
  typed: string[];     // entries the user typed in this popover
  touched: boolean;    // the user changed something
  changedElsewhere: boolean; // the spec changed under a touched draft
}

export type DraftResult = { draft: ParamsDraft } | { error: EntryError | "tooMany" };

export function initDraft(spec: readonly string[]): ParamsDraft {
  return { base: [...spec], ticked: [...spec], typed: [], touched: false, changedElsewhere: false };
}

// A new spec arrived while the popover is open: an untouched draft follows it; a touched one
// keeps the user's ticks and sets changedElsewhere when the spec really differs from base.
export function followSpec(d: ParamsDraft, spec: readonly string[]): ParamsDraft {
  if (sameSet(d.base, spec)) return d;
  if (!d.touched) return initDraft(spec);
  return { ...d, base: [...spec], changedElsewhere: true };
}

function tick(d: ParamsDraft, entry: string, typed: boolean): DraftResult {
  const nextTyped = typed && !d.typed.includes(entry) ? [...d.typed, entry] : d.typed;
  if (d.ticked.includes(entry)) return { draft: { ...d, typed: nextTyped, touched: true } };
  // The limit of 16 applies to ticking (B11).
  if (d.ticked.length >= MAX_PARAMS) return { error: "tooMany" };
  return { draft: { ...d, ticked: [...d.ticked, entry], typed: nextTyped, touched: true } };
}

export function toggle(d: ParamsDraft, entry: string): DraftResult {
  if (d.ticked.includes(entry)) return { draft: { ...d, ticked: d.ticked.filter(e => e !== entry), touched: true } };
  return tick(d, entry, false);
}

// Adds a typed entry, ticked. An entry already in the rows is just ticked.
export function addTyped(d: ParamsDraft, text: string, listed: readonly string[]): DraftResult {
  const c = checkEntry(text);
  if (!c.ok) return { error: c.error };
  return tick(d, c.entry, !listed.includes(c.entry));
}

// What Apply sends: entries of the spec that stay ticked, in spec order, then the other ticked
// entries in display order. The argv order of kept entries never changes.
export function applyList(d: ParamsDraft, spec: readonly string[], display: readonly string[]): string[] {
  const ticked = new Set(d.ticked);
  const kept = spec.filter(e => ticked.has(e));
  const keptSet = new Set(kept);
  const added = display.filter(e => ticked.has(e) && !keptSet.has(e));
  // A ticked entry is always in the rows (B11); anything else would still be sent.
  const rest = d.ticked.filter(e => !keptSet.has(e) && !added.includes(e));
  return [...kept, ...added, ...rest];
}

// Dirty is derived from the payload (B11): Apply would change the Terminal's set.
export function isDirty(d: ParamsDraft, spec: readonly string[], display: readonly string[]): boolean {
  return !sameSet(applyList(d, spec, display), spec);
}

// The typed entries that Apply sends; only these join the offered list on success (B11).
export function typedSent(d: ParamsDraft, sent: readonly string[]): string[] {
  return d.typed.filter(e => sent.includes(e));
}

// The rows: the offered list in stored order, then spec entries missing from it, then ticked
// entries missing from both (another Tab may have removed one from the offered list, B11),
// then the typed ones.
export function displayList(offered: readonly string[], spec: readonly string[], ticked: readonly string[], typed: readonly string[]): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const e of [...offered, ...spec, ...ticked, ...typed]) if (!seen.has(e)) { seen.add(e); out.push(e); }
  return out;
}

// ── Offered lists (per Desktop and per agent, P-15) ─────────────────

// Every Terminal list this Desktop knows -> the entries held per agent. Raw shells and
// unknown agents are skipped; a missing agent is "claude" (as tabFromTerminal).
export function heldByAgent(lists: readonly (readonly TerminalInfo[])[]): Map<AgentId, Set<string>> {
  const held = new Map<AgentId, Set<string>>();
  for (const list of lists) for (const t of list) {
    if ((t.spec.shellMode || "claude") === "raw") continue;
    const agent = (t.spec.agent || "claude") as AgentId;
    if (!AGENT_IDS.includes(agent)) continue;
    for (const e of t.spec.startupParameters ?? []) {
      let s = held.get(agent);
      if (!s) held.set(agent, s = new Set());
      s.add(e);
    }
  }
  return held;
}

export type OfferedLists = Partial<Record<AgentId, string[]>>;
export const OFFERED_VERSION = 1;

// The stored value of `startup_parameters_offered`. Wrong version, not an object, unknown
// agent, non-string, invalid or duplicate entry: dropped. A store from rjw.15 has no key: {}.
export function decodeOffered(raw: unknown): OfferedLists {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const r = raw as { version?: unknown; agents?: unknown };
  if (r.version !== OFFERED_VERSION || !r.agents || typeof r.agents !== "object" || Array.isArray(r.agents)) return {};
  const out: OfferedLists = {};
  for (const [agent, list] of Object.entries(r.agents as Record<string, unknown>)) {
    if (!AGENT_IDS.includes(agent as AgentId) || !Array.isArray(list)) continue;
    const entries: string[] = [];
    for (const v of list) {
      if (typeof v !== "string") continue;
      const c = checkEntry(v);
      if (c.ok && !entries.includes(c.entry)) entries.push(c.entry);
    }
    if (entries.length) out[agent as AgentId] = entries;
  }
  return out;
}

export function encodeOffered(o: OfferedLists): { version: 1; agents: OfferedLists } {
  return { version: OFFERED_VERSION, agents: o };
}

// Adds `entries` not yet offered to `agent`, at the end. Returns `o` itself when nothing is new.
export function addOffered(o: OfferedLists, agent: AgentId, entries: readonly string[]): OfferedLists {
  const have = o[agent] ?? [];
  const add = entries.filter((e, i) => !have.includes(e) && entries.indexOf(e) === i);
  return add.length ? { ...o, [agent]: [...have, ...add] } : o;
}

// Adds every held entry not yet offered, at the end, per agent. Returns `o` itself when nothing
// is new (the caller skips the write). No cap and no eviction (B14): the user removes entries.
export function mergeSeen(o: OfferedLists, held: ReadonlyMap<AgentId, ReadonlySet<string>>): OfferedLists {
  let out = o;
  for (const [agent, entries] of held) out = addOffered(out, agent, [...entries]);
  return out;
}

// An offered entry has an X exactly while no known Terminal of this agent holds it (P-15).
export function removable(entry: string, agent: AgentId, held: ReadonlyMap<AgentId, ReadonlySet<string>>): boolean {
  return !held.get(agent)?.has(entry);
}

export function removeOffered(o: OfferedLists, agent: AgentId, entry: string): OfferedLists {
  const have = o[agent];
  if (!have?.includes(entry)) return o;
  const rest = have.filter(e => e !== entry);
  const out = { ...o };
  if (rest.length) out[agent] = rest; else delete out[agent];
  return out;
}

// ── Refusals and other Apply failures ───────────────────────────────

// The refusal codes of xshell-protocol's `RefusalCode` (A7). The Daemon may send a code this
// Desktop has no text for: it shows the English reason then (B18).
export type KnownRefusalCode = "managed" | "skipPermissions" | "bareSeparator" | "cannotSplit" | "notOption" | "movesSession"
  | "secret" | "wrapped" | "tooLong" | "control" | "tooMany" | "duplicate" | "empty" | "shell" | "inlineConfig" | "shellValue";
export type RefusalCode = KnownRefusalCode | (string & {});

export interface Refusal { entry: string; code: RefusalCode; reason: string }

const REFUSED = "startup parameter refused: ";

// The refusal in a Daemon error: `startup parameter refused: <entry as a JSON string>: <code>:
// <English reason>`, possibly after other text (as xshell-protocol's `Refusal::parse`).
export function parseRefusal(message: string): Refusal | null {
  const at = message.indexOf(REFUSED);
  if (at < 0) return null;
  const rest = message.slice(at + REFUSED.length);
  const m = /^"(?:[^"\\]|\\.)*"/.exec(rest);
  if (!m) return null;
  let entry: string;
  try { entry = JSON.parse(m[0]) as string; } catch { return null; }
  const tail = rest.slice(m[0].length);
  if (!tail.startsWith(": ")) return null;
  const body = tail.slice(2);
  const sep = body.indexOf(": ");
  const code = sep < 0 ? body : body.slice(0, sep);
  if (!/^[A-Za-z][A-Za-z0-9]*$/.test(code)) return null;
  return { entry, code, reason: sep < 0 ? "" : body.slice(sep + 2) };
}

const REFUSAL_TEXT: Partial<Record<string, StringKey>> = {
  managed: "tab.params.refusal.managed",
  skipPermissions: "tab.params.refusal.skipPermissions",
  bareSeparator: "tab.params.refusal.bareSeparator",
  cannotSplit: "tab.params.refusal.cannotSplit",
  notOption: "tab.params.refusal.notOption",
  movesSession: "tab.params.refusal.movesSession",
  secret: "tab.params.refusal.secret",
  wrapped: "tab.params.refusal.wrapped",
  tooMany: "tab.params.refusal.tooMany",
  duplicate: "tab.params.refusal.duplicate",
  inlineConfig: "tab.params.refusal.inlineConfig",
  shellValue: "tab.params.refusal.shellValue",
  tooLong: "tab.params.invalid.tooLong",
  control: "tab.params.invalid.control",
};

// The Desktop's text for a refusal's code; the Daemon's English reason for a code without one.
export function refusalText(r: Refusal): string {
  const key = Object.prototype.hasOwnProperty.call(REFUSAL_TEXT, r.code) ? REFUSAL_TEXT[r.code] : undefined;
  return key ? fmt(key, { entry: r.entry }) : r.reason || r.code;
}

// Which sent entry a Daemon refusal names, or null. A `secret` refusal names only the option
// (`--api-key …`), never a sent entry: it shows at the popover level (B15).
export function refusedEntry(message: string, sent: readonly string[]): string | null {
  const r = parseRefusal(message);
  return r && sent.includes(r.entry) ? r.entry : null;
}

// The Relaunch ran but its save was not confirmed (A13): the outcome is unknown, not refused.
export function isUnknownOutcome(message: string): boolean {
  return /^relaunched \(pid \d+\), but /.test(message);
}

export type ApplyFailure =
  | { kind: "refused"; entry: string | null; text: string }
  | { kind: "unknown" }
  | { kind: "failed"; text: string };

export function applyFailure(message: string, sent: readonly string[]): ApplyFailure {
  if (isUnknownOutcome(message)) return { kind: "unknown" };
  const r = parseRefusal(message);
  if (r) return { kind: "refused", entry: sent.includes(r.entry) ? r.entry : null, text: refusalText(r) };
  return { kind: "failed", text: message };
}

// The chip's tooltip body: the entries, one per line.
export function chipList(entries: readonly string[]): string {
  return entries.join("\n");
}
