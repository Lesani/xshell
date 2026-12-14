// What waits for Hosts (slice 5): the Desktop's durable record of Link removals
// (`cross_host_pending`), and the panel Terminal's Control as its
// Host keeps it (the removals it owes, whoever turned Control off) with the other Hosts' own
// reports (`host_control_report`: Control that survives shows even on a Desktop that never gave
// it). Fetched again whenever the backend announces a change
// (`cross-host:changed`: after every change across Hosts and each delivery to a Host that came
// back). A failed read is shown, never taken for "nothing owed".
//
// The removals record is one read for every panel on screen (`sharedPending`); the Control
// report is the panel's own Terminal. A panel that is not on screen passes no target and reads
// nothing.

import { useEffect, useState, useSyncExternalStore } from "react";
import { listen } from "@tauri-apps/api/event";
import { CROSS_HOST_EVENT, controlReport, crossHostPending, NO_CROSS, type ControlStatus, type CrossView, type SendRights } from "../hosts/rights";
import type { HostId } from "../hosts/types";

const messageOf = (e: unknown) => typeof e === "object" && e && typeof (e as { message?: unknown }).message === "string" ? (e as { message: string }).message : String(e);

// The removals record, shared: read when the first reader subscribes and on each
// `cross-host:changed`, while anyone reads it; one read and one listener for all of them.
export class SharedPending {
  private view: CrossView = NO_CROSS;
  private listeners = new Set<() => void>();
  private stop: (() => void) | null = null;
  private generation = 0;
  constructor(private send?: SendRights) {}
  getSnapshot = () => this.view;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    if (this.listeners.size === 1) this.start();
    return () => {
      this.listeners.delete(listener);
      if (this.listeners.size === 0) { this.stop?.(); this.stop = null; }
    };
  };
  private set(view: CrossView) { this.view = view; for (const l of this.listeners) l(); }
  private start() {
    const gen = ++this.generation;
    const live = () => gen === this.generation && this.listeners.size > 0;
    const load = () => {
      crossHostPending(this.send).then(v => { if (live() && v) this.set(v); }).catch(e => { if (live()) this.set({ ...NO_CROSS, error: messageOf(e) }); });
    };
    load();
    let unlisten: (() => void) | undefined;
    let ended = false;
    listen(CROSS_HOST_EVENT, load).then(u => { if (ended) u(); else unlisten = u; }).catch(() => {});
    this.stop = () => { ended = true; this.generation++; unlisten?.(); };
  }
}

export const sharedPending = new SharedPending();

const NO_SUBSCRIBE = () => () => {};
const noView = () => NO_CROSS;

export function useCrossView(target: { host: HostId; terminal: string } | null, send?: SendRights, pending: SharedPending = sharedPending): CrossView {
  const host = target?.host, terminal = target?.terminal;
  const view = useSyncExternalStore(host ? pending.subscribe : NO_SUBSCRIBE, host ? pending.getSnapshot : noView, host ? pending.getSnapshot : noView);
  const [status, setStatus] = useState<ControlStatus>({ hosts: [] });
  useEffect(() => {
    if (!host || !terminal) return;
    let live = true;
    const load = () => {
      controlReport(host, terminal, send).then(r => { if (live && r && Array.isArray(r.hosts)) setStatus(r); }).catch(() => { if (live) setStatus({ hosts: [] }); });
    };
    load();
    let unlisten: (() => void) | undefined;
    listen(CROSS_HOST_EVENT, load).then(u => { if (live) unlisten = u; else u(); }).catch(() => {});
    return () => { live = false; unlisten?.(); };
  }, [host, terminal, send]);
  return host ? { ...view, remote: status.hosts, ...(status.held ? { held: status.held } : {}) } : NO_CROSS;
}
