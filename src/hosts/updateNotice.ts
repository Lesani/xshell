import { exactUpdateConnected, updateAction, updateRunning, type AllRun, type HostUpdates, type UpdateAction, type UpdateHost, type UpdateSource } from "./hostUpdate";
import { compareVersions } from "./semver";
import { isVersionSkipped, type SkippedVersions } from "./skippedVersions";
import type { HostId, HostStatus } from "./types";

// The rules of the Hosts Update Notice (Lesani/xshell#133, plan D3-D8, D12): which machines it
// lists, what it counts, what Dismiss does and when the notice comes back. Pure: the component
// (`UpdateNotices`) only renders what these functions decide.

type UpdatesSnapshot = ReturnType<HostUpdates["getSnapshot"]>;
type SkipsSnapshot = ReturnType<SkippedVersions["getSnapshot"]>;

/// A failed update of this machine, in the backend's or the request's words (shown only through
/// `updateErrorText`); `null` once the machine is healthy. Settings and the notice agree on it.
export function updateError(id: HostId, status: HostStatus | undefined, updates: Pick<UpdatesSnapshot, "errors">): string | null {
  if (exactUpdateConnected(status)) return null;
  return updates.errors[id] || (status?.errorHint === "update-failed" ? status.lastError : null) || null;
}

/// The machine can take an update over its Ring or route. Machines that cannot (their xshell
/// manages its terminals, an old owner, a too-old Daemon, an identity-bound alias) stay in
/// Settings → Hosts only.
export function updatable(status: HostStatus | undefined): boolean {
  return !!status && !status.updateUnavailable && !status.routeUpdateUnavailable;
}

/// What a running update shows: the approved progress line Settings uses.
export function progressKey(status: HostStatus | undefined, source: UpdateSource | null | undefined): "update.restarting" | "update.downloading" | "update.sending" {
  return status?.phase === "upgrading" ? "update.restarting" : source === "release" && status?.phase !== "installing" ? "update.downloading" : "update.sending";
}

/// While the Local Host switches its own Daemon: the status-only line of the Desktop slot.
export function localSwitching(status: HostStatus | undefined): "update.restarting" | "update.sending" | null {
  if (status?.phase === "upgrading") return "update.restarting";
  if (status?.phase === "preparing" || status?.phase === "installing") return "update.sending";
  return null;
}

/// One machine in the Hosts notice. `offer`: what its Update button does (`null`: no button).
export type NoticeMachine = { host: UpdateHost; status: HostStatus; offer: UpdateAction | null; running: boolean; error: string | null };

/// `offered`: the machines Update all would update (an offer, not running).
/// `single`: one machine, shown by name with its own button.
/// `run`: the shared store's confirmed "Update all", wherever it was started.
export type HostsNotice = { machines: NoticeMachine[]; offered: NoticeMachine[]; single: boolean; run: AllRun | null; dismissable: boolean };

/// By machine row id: the error the user dismissed in this window (never saved).
export type Acks = Record<HostId, string>;

export function hostsNotice({ hosts, status, updates, skips, acks }: {
  /// The Remote Hosts in their configured order (`remoteHosts(snap)`).
  hosts: readonly UpdateHost[];
  status: Record<HostId, HostStatus | undefined>;
  updates: UpdatesSnapshot;
  skips: SkipsSnapshot;
  acks: Acks;
}): HostsNotice | null {
  const machines: NoticeMachine[] = [];
  for (const h of hosts) {
    const s = status[h.id];
    // A status reported for another id (an alias row) never names the update target.
    if (!s || s.host !== h.id || !updatable(s)) continue;
    const running = updateRunning(s, updates.invoking[h.id]);
    const error = running ? null : updateError(h.id, s, updates);
    const failed = error !== null && error !== acks[h.id];
    const offer = updateAction(s);
    const offered = !!offer && !isVersionSkipped(skips, h.id, s);
    if (!running && !failed && !offered) continue;
    machines.push({ host: { id: h.id, name: h.name }, status: s, offer, running, error: failed ? error : null });
  }
  const run = updates.all?.confirmed ? updates.all : null;
  if (!machines.length && !run) return null;
  const offered = machines.filter(m => m.offer && !m.running);
  const dismissable = !machines.some(m => m.running) && !(updates.all && !updates.all.done) && !updates.confirmation;
  return { machines, offered, single: machines.length === 1, run, dismissable };
}

/// What Dismiss does: skip each listed offer's current target (persisted), acknowledge each
/// listed error (this window only), and close a finished "Update all".
export function dismissPlan(notice: HostsNotice): { skip: { id: HostId; status: HostStatus }[]; ack: Acks; closeRun: boolean } {
  return {
    skip: notice.machines.filter(m => m.offer).map(m => ({ id: m.host.id, status: m.status })),
    ack: Object.fromEntries(notice.machines.filter(m => m.error !== null).map(m => [m.host.id, m.error!])),
    closeRun: !!notice.run?.done,
  };
}

/// A machine whose update runs again loses its acknowledgement: a failure of that new attempt
/// shows even with the same words. Returns `acks` itself when nothing changes.
export function pruneAcks(acks: Acks, notice: HostsNotice | null): Acks {
  const running = new Set(notice?.machines.filter(m => m.running).map(m => m.host.id) ?? []);
  if (!Object.keys(acks).some(id => running.has(id))) return acks;
  return Object.fromEntries(Object.entries(acks).filter(([id]) => !running.has(id)));
}

/// What a machine runs now, for "from X to Y": the older of its Daemon and its xshell app.
export function fromVersion(status: HostStatus): string | null {
  const d = status.daemonVersion, a = status.installedDesktopVersion;
  if (d && a) return compareVersions(a, d) < 0 ? a : d;
  return d || a || null;
}
