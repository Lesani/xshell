import { useSyncExternalStore } from "react";
import { load } from "@tauri-apps/plugin-store";
import type { AgentId } from "../agents";
import { cache } from "../hosts/cache";
import type { RegistrySnapshot } from "../hosts/registry";
import type { HostId, TerminalInfo } from "../hosts/types";
import { addOffered, decodeOffered, encodeOffered, mergeSeen, removeOffered, type OfferedLists } from "./startupParameters";

// The offered Startup Parameters of this Desktop, per agent (P-15), kept in settings.json.
// Every parameter seen on any Terminal's spec on any Host is added; typed entries are added
// when an Apply that sent them succeeds; the user removes an entry with its X.
// Written only when something changed: never on open, close or a refused Apply.
// The Desktop has one window, so one module instance writes the key (B13); a change made
// before the stored value has loaded is replayed over it.

export const OFFERED_SETTING = "startup_parameters_offered";

type SettingsStore = { get: <T>(key: string) => Promise<T | undefined>; set: (key: string, value: unknown) => Promise<void> };
type Edit = (o: OfferedLists) => OfferedLists;

export class OfferedParameters {
  private state: OfferedLists = {};
  private loaded = false;
  private pending: Edit[] = [];    // edits made before the load finished (B13)
  private listeners = new Set<() => void>();
  private loading: Promise<void> | null = null;
  // Writes go one after another, each with the lists as they are then: a later change is
  // never overwritten by an earlier, slower write.
  private writing: Promise<void> = Promise.resolve();
  constructor(private open: () => Promise<SettingsStore> = () => load("settings.json", { defaults: {}, autoSave: true })) {}

  getSnapshot = () => this.state;
  subscribe = (listener: () => void) => { this.listeners.add(listener); void this.load(); return () => { this.listeners.delete(listener); }; };
  private emit(next: OfferedLists) { this.state = next; for (const l of this.listeners) l(); }

  load(): Promise<void> {
    return this.loading ??= (async () => {
      let stored: OfferedLists = {};
      try { stored = decodeOffered(await (await this.open()).get<unknown>(OFFERED_SETTING)); } catch { /* unreadable settings: start empty, keep working in memory */ }
      const replayed = this.pending.reduce((o, edit) => edit(o), stored);
      const changed = this.pending.length > 0 && replayed !== stored;
      this.pending = [];
      this.loaded = true;
      this.emit(replayed);
      if (changed) this.write();
    })();
  }

  private apply(edit: Edit) {
    const next = edit(this.state);
    if (!this.loaded) {
      // Shown now, replayed over the stored value once it is read.
      this.pending.push(edit);
      if (next !== this.state) this.emit(next);
      void this.load();
      return;
    }
    if (next === this.state) return;
    this.emit(next);
    this.write();
  }

  private write() {
    this.writing = this.writing
      .then(async () => { await (await this.open()).set(OFFERED_SETTING, encodeOffered(this.state)); })
      .catch(() => { /* kept in memory; written with the next change */ });
  }

  /// Every entry the known Terminals hold joins its agent's list.
  seen(held: ReadonlyMap<AgentId, ReadonlySet<string>>) { this.apply(o => mergeSeen(o, held)); }
  /// After a successful Apply: the typed entries it sent.
  added(agent: AgentId, entries: readonly string[]) { if (entries.length) this.apply(o => addOffered(o, agent, entries)); }
  /// The user's X. The caller has checked `removable` at the click.
  remove(agent: AgentId, entry: string) { this.apply(o => removeOffered(o, agent, entry)); }
  /// Tests only: settles the pending writes.
  flush(): Promise<void> { return this.writing; }
}

export const offeredParameters = new OfferedParameters();

export function useOfferedParameters(): OfferedLists {
  return useSyncExternalStore(offeredParameters.subscribe, offeredParameters.getSnapshot, offeredParameters.getSnapshot);
}

// Every Terminal list this Desktop knows: the live list of each Host that has one this run (an
// empty list is authoritative and supersedes the cache, B12), and for retained Hosts without
// one the cached list the Tab restore uses.
export function knownTerminalLists(
  snap: Pick<RegistrySnapshot, "live">,
  cached: (host: HostId) => TerminalInfo[] | null = h => cache.terminals(h),
  retained: () => HostId[] = () => cache.retainedHosts(),
): TerminalInfo[][] {
  const out: TerminalInfo[][] = [];
  for (const list of Object.values(snap.live)) if (list) out.push(list);
  for (const h of retained()) {
    if (snap.live[h] != null) continue;
    const list = cached(h);
    if (list) out.push(list);
  }
  return out;
}
