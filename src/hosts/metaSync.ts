import { registry } from "./registry";
import type { Tab } from "../types";
import { isHostError, type HostId, type TerminalInfo } from "./types";
import { daemonHost } from "./localHost";

// Pushes a Daemon Tab's (Remote, or Local on the wire Host "local") late-bound metadata (linked session id, title) to its Terminal with
// `host_term_update`, so every Desktop and the Daemon's restore see it (amendment 17).
//
// Only explicit local edits are sent: title-sync linking, a /rename picked up by the title
// poll, a /branch switch. Each edit is tracked as dirty → in-flight → acked, and stays tracked
// until a `terminals` list echoes the value. Differences that arrive from the Daemon's list are
// applied to the Tab by reconcile and never sent back, so two Desktops cannot echo each other.
//
// An edit the Daemon refuses because it is frozen (the short window of an update or stop that
// has saved its last state) is kept, not dropped (B17). It stays bound to the Host identity and
// the Terminal it was made for, and is dropped if the Tab is bound to another one. It is tried
// again with backoff on the same connection (a thaw publishes no new Host Status), at most
// MAX_FREEZE_RETRIES times, then dropped with a log line. A newer edit of the same field
// replaces it. Every attempt has its own token: a late reply to an older attempt never settles a
// newer edit, also when the values are the same (A -> B -> A). Other failures keep the earlier
// rule: one retry, then the edit is dropped.

export type MetaField = "sessionId" | "title";

interface Entry {
  value: string;
  state: "dirty" | "inflight" | "acked";
  attempts: number;
  token: number;   // of the attempt in flight (or the last one)
  // Set after a freeze refusal: where the edit belongs, how often it was refused, and when it
  // may be sent again (ms, the injected clock).
  kept?: { host: HostId; terminal: string; refusals: number; dueAt: number };
}

export interface MetaUpdate {
  tabId: string;
  host: HostId;
  terminal: string;
  sessionId?: string;
  meta?: { title: string };
  fields: MetaField[];
  values: Partial<Record<MetaField, string>>;
  tokens: Partial<Record<MetaField, number>>;
}

const MAX_ATTEMPTS = 2; // the first try plus one retry
export const MAX_FREEZE_RETRIES = 12;
// 1 s, 2 s, 4 s, ... at most 15 s: about two and a half minutes in all.
export function freezeBackoff(refusals: number): number {
  return Math.min(15_000, 1000 * 2 ** Math.max(0, refusals - 1));
}

// The Daemon's refusal of a `term.update` while frozen: `Daemon::commit_staged` in
// src-tauri/crates/xshelld/src/server/registry.rs:411-413 ("xshelld is upgrading or shutting
// down"; `refuse_frozen` in conn.rs:469 uses the same text). It arrives as a remote error.
export const FROZEN_REFUSAL = "xshelld is upgrading or shutting down";
export function isFreezeRefusal(err: unknown): boolean {
  return isHostError(err) && err.code === "remote" && err.message.includes(FROZEN_REFUSAL);
}

let nextToken = 0;

function listedValue(info: TerminalInfo, field: MetaField): string | undefined {
  if (field === "sessionId") return info.spec.sessionId || undefined;
  const t = info.meta.title;
  return typeof t === "string" ? t : undefined;
}

export class MetaSync {
  private entries = new Map<string, Partial<Record<MetaField, Entry>>>();
  constructor(
    private resolve: (host: HostId) => HostId = h => registry.resolveAlias(h),
    private now: () => number = () => Date.now(),
    private log: (msg: string) => void = m => console.warn(m),
  ) {}

  // A local edit of a remote tab. Re-marking the same value is a no-op (setState updaters may
  // run twice under StrictMode).
  markDirty(tabId: string, field: MetaField, value: string) {
    const fields = this.entries.get(tabId) ?? {};
    const cur = fields[field];
    if (cur && cur.value === value) return;
    fields[field] = { value, state: "dirty", attempts: 0, token: 0 };
    this.entries.set(tabId, fields);
  }

  isDirty(tabId: string, field: MetaField): boolean {
    return !!this.entries.get(tabId)?.[field];
  }

  hasPending(): boolean {
    for (const f of this.entries.values()) for (const e of Object.values(f)) if (e?.state === "dirty") return true;
    return false;
  }

  // Milliseconds until the next kept edit is due, or null when none is kept.
  nextKeptIn(): number | null {
    let best: number | null = null;
    const now = this.now();
    for (const f of this.entries.values()) for (const e of Object.values(f)) {
      if (e?.state !== "dirty" || !e.kept) continue;
      const d = Math.max(0, e.kept.dueAt - now);
      best = best === null ? d : Math.min(best, d);
    }
    return best;
  }

  // Dirty fields to send now (marked in-flight). One update per tab.
  takeUpdates(tabs: Tab[]): MetaUpdate[] {
    const out: MetaUpdate[] = [];
    const now = this.now();
    for (const tab of tabs) {
      const host = daemonHost(tab);
      if (!host || !tab.terminal) continue;
      const fields = this.entries.get(tab.id);
      if (!fields) continue;
      const u: MetaUpdate = { tabId: tab.id, host, terminal: tab.terminal, fields: [], values: {}, tokens: {} };
      for (const f of ["sessionId", "title"] as const) {
        const e = fields[f];
        if (!e || e.state !== "dirty") continue;
        if (e.kept) {
          // A kept edit goes only where it was made for.
          if (e.kept.host !== this.resolve(host) || e.kept.terminal !== tab.terminal) {
            delete fields[f];
            this.log(`metaSync: dropped a kept ${f} edit: the Tab is bound to another Terminal now`);
            continue;
          }
          if (now < e.kept.dueAt) continue;
        }
        e.state = "inflight";
        e.attempts++;
        e.token = ++nextToken;
        u.fields.push(f);
        u.values[f] = e.value;
        u.tokens[f] = e.token;
        if (f === "sessionId") u.sessionId = e.value;
        else u.meta = { title: e.value };
      }
      this.prune(tab.id);
      if (u.fields.length) out.push(u);
    }
    return out;
  }

  // Result of the host_term_update call for `u`; `err` is the failure.
  settled(u: MetaUpdate, ok: boolean, err?: unknown) {
    const frozen = !ok && isFreezeRefusal(err);
    const fields = this.entries.get(u.tabId);
    if (!fields) return;
    for (const f of u.fields) {
      const e = fields[f];
      // Superseded by a newer edit or a newer attempt (the token, not the value: A -> B -> A).
      if (!e || e.token !== u.tokens[f] || e.state !== "inflight") continue;
      if (ok) e.state = "acked";
      else if (frozen) {
        const refusals = (e.kept?.refusals ?? 0) + 1;
        if (refusals > MAX_FREEZE_RETRIES) {
          delete fields[f];
          this.log(`metaSync: dropped a ${f} edit: the Daemon stayed frozen through ${MAX_FREEZE_RETRIES} retries`);
          continue;
        }
        e.state = "dirty";
        e.attempts--;
        e.kept = { host: e.kept?.host ?? this.resolve(u.host), terminal: e.kept?.terminal ?? u.terminal, refusals, dueAt: this.now() + freezeBackoff(refusals) };
      }
      else if (e.attempts < MAX_ATTEMPTS) e.state = "dirty";
      else delete fields[f];
    }
    this.prune(u.tabId);
  }

  // A `terminals` list arrived. An echoed value clears the entry; an acked entry whose value
  // the list contradicts lost to a later writer and is dropped (last writer wins).
  observe(host: HostId, list: TerminalInfo[], tabs: Tab[]) {
    const byUuid = new Map(list.map(i => [i.terminal, i]));
    for (const tab of tabs) {
      if (!tab.terminal || registry.resolveAlias(daemonHost(tab) ?? "") !== registry.resolveAlias(host)) continue;
      const fields = this.entries.get(tab.id);
      if (!fields) continue;
      const info = byUuid.get(tab.terminal);
      if (!info) continue;
      for (const f of ["sessionId", "title"] as const) {
        const e = fields[f];
        if (!e) continue;
        const v = listedValue(info, f);
        if (v === e.value || e.state === "acked") delete fields[f];
      }
      this.prune(tab.id);
    }
  }

  forget(tabId: string) {
    this.entries.delete(tabId);
  }

  private prune(tabId: string) {
    const f = this.entries.get(tabId);
    if (f && !f.sessionId && !f.title) this.entries.delete(tabId);
  }
}

// Which remote-tab fields changed between two tab lists — the local-edit detector used by
// App's setters (title-sync link/rename, branch switch).
export function localEdits(prev: Tab[], next: Tab[]): { tabId: string; field: MetaField; value: string }[] {
  const before = new Map(prev.map(t => [t.id, t]));
  const out: { tabId: string; field: MetaField; value: string }[] = [];
  for (const t of next) {
    if (!t.terminal) continue;
    const p = before.get(t.id);
    if (!p) continue;
    if (t.sessionId && t.sessionId !== p.sessionId) out.push({ tabId: t.id, field: "sessionId", value: t.sessionId });
    if (t.title !== p.title) out.push({ tabId: t.id, field: "title", value: t.title });
  }
  return out;
}

export const metaSync = new MetaSync();
