import { useEffect, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { Tab, Group } from "../types";
import type { HostId, HostStatus } from "../hosts/types";
import { daemonHost } from "../hosts/localHost";
import { isUsableStatus } from "../hosts/registry";
import { visibleTerminalIds } from "./attention";
import { ATTENDED_CAPABILITY, AttendanceReporter, type AttendanceDeps, type VisibleTerminal } from "./attended";

/** Activity is recorded at most this often; nothing renders on it. */
export const ACTIVITY_THROTTLE_MS = 1000;
const ACTIVITY_EVENTS = ["keydown", "pointerdown", "pointermove", "wheel"] as const;

export interface AttendedView {
  /** The native window has focus (and is neither minimized nor hidden). */
  focused: boolean;
  /** The work area shows Terminals (not Settings, the start view or Ring setup). */
  showing: boolean;
  tabs: readonly Tab[];
  groups: readonly Group[];
  activeTabId: string;
  closing: ReadonlySet<string>;
  status: Readonly<Record<HostId, HostStatus | undefined>>;
  resolveAlias(host: HostId): HostId;
}

/** The visible Terminals whose Daemon is usable and takes `term.attended`, by canonical Host
 *  (two names of one Daemon share one connection, hence one set). */
export function visibleAttendable(view: Omit<AttendedView, "focused">): VisibleTerminal[] {
  if (!view.showing) return [];
  const ids = visibleTerminalIds(view.tabs, view.groups, view.activeTabId);
  const out: VisibleTerminal[] = [];
  for (const tab of view.tabs) {
    if (!ids.has(tab.id) || view.closing.has(tab.id) || !tab.terminal) continue;
    const wire = daemonHost(tab);
    if (!wire) continue;
    const host = view.resolveAlias(wire);
    const status = view.status[host];
    if (!isUsableStatus(status) || !status?.daemonCapabilities?.includes(ATTENDED_CAPABILITY)) continue;
    out.push({ host, terminal: tab.terminal, link: status.linkGeneration ?? 0 });
  }
  return out;
}

const realDeps: AttendanceDeps = {
  now: () => Date.now(),
  send: (host, terminals, ttlMs) => invoke("host_term_attended", { host, terminals, ttlMs }),
  setTimeout: (callback, delay) => window.setTimeout(callback, delay),
  clearTimeout: handle => window.clearTimeout(handle as number),
};

/** Reports the attended Terminals to their Daemons (#125). One reporter and one timer for the
 *  app; activity only writes a timestamp. */
export function useAttendedTerminals(view: AttendedView, deps: AttendanceDeps = realDeps) {
  const reporter = useRef<AttendanceReporter | null>(null);
  const visible = visibleAttendable(view);
  const signature = visible.map(v => `${v.host}\u0000${v.terminal}\u0000${v.link}`).join("\u0001");
  // Stable while nothing changed, so the effect below runs only on a real change.
  const stable = useMemo(() => visible, [signature]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    const r = new AttendanceReporter(deps);
    reporter.current = r;
    let last = Number.NEGATIVE_INFINITY;
    const active = () => {
      const now = deps.now();
      if (now >= last && now - last < ACTIVITY_THROTTLE_MS) return;
      last = now;
      r.activity();
    };
    for (const e of ACTIVITY_EVENTS) window.addEventListener(e, active, { capture: true, passive: true });
    return () => {
      for (const e of ACTIVITY_EVENTS) window.removeEventListener(e, active, { capture: true });
      reporter.current = null;
      r.dispose();
    };
  }, [deps]);

  useEffect(() => { reporter.current?.update(view.focused, stable); }, [view.focused, stable]);
}
