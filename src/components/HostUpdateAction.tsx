import { useEffect, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { hostUpdates, skipReason, updateAction, updateRunning, updateSource, type AllResult, type UpdateHost } from "../hosts/hostUpdate";
import { progressKey, updateError } from "../hosts/updateNotice";
import { useHostsSnapshot } from "../hosts/useHosts";
import { fmt } from "../hosts/strings";
import type { HostStatus } from "../hosts/types";
import { ConfirmDialog } from "./ConfirmDialog";
import { CodeCopy } from "./CodeCopy";

// The PowerShell command that updates xshell on a Windows machine whose xshell manages its
// terminals (`host_install_command`), fetched once per window.
let installCommand: Promise<string> | null = null;
let installResolved: string | null = null;
export function fetchInstallCommand(call: typeof invoke = invoke): Promise<string> {
  return installCommand ??= call<string>("host_install_command", { os: "windows" })
    .then(c => { installResolved = c; return c; }, e => { installCommand = null; throw e; });
}

export function useInstallCommand(wanted: boolean): string | null {
  const [fetched, setFetched] = useState<string | null>(null);
  const command = fetched ?? installResolved;
  useEffect(() => {
    if (!wanted || command) return;
    let live = true;
    fetchInstallCommand().then(c => { if (live) setFetched(c); }, () => {});
    return () => { live = false; };
  }, [wanted, command]);
  return wanted ? command : null;
}

/// A machine whose xshell manages its terminals and cannot take this update over the Ring:
/// update xshell there. A Windows one from before Ring updates (rjw.9 D5) also gets the
/// PowerShell command in the same copy box.
function DesktopOwned({ name, os }: { name: string; os?: string | null }) {
  const command = useInstallCommand(os === "windows");
  return <span className="host-update-unsupported">
    <span>{fmt("hosts.update.desktopOwned", { host: name })}</span>
    {command && <CodeCopy text={command} />}
  </span>;
}

// A failed update in approved words only: never the backend's text, a Host id or a build.
// COPY-GAP: no text for a generic update failure; "hasn't reconnected" is the nearest.
// The backend may report an outcome already in approved words (update.rolledBack, …): kept.
const APPROVED_KEYS = ["update.rolledBack", "update.offline", "update.busy", "update.notBack", "update.noBuild", "update.downloadFailed", "update.verifyFailed", "update.alreadyCurrent"] as const;
const APPROVED = APPROVED_KEYS.map(k => ({ key: k, re: new RegExp(`^${fmt(k).replace(/[.*+?^$()|[\]\\]/g, "\\$&").replace(/\\?\{\w+\\?\}/g, ".+")}$`) }));

/// A line in approved words, and whether its template names the machine (`{name}`/`{host}`):
/// decided by the template, never by searching the text for the name.
export type UpdateLine = { text: string; named: boolean };
const names = (key: Parameters<typeof fmt>[0]) => /\{(name|host)\}/.test(fmt(key));

// "This updates 1 machine…" / "This updates {n} machines…".
export function updateAllBody(n: number): string {
  return n === 1 ? fmt("update.all.body.one") : fmt("update.all.body", { n });
}

// Confirmation body of one machine / the Windows note of Update all: Windows terminals end.
const isWindows = (s: HostStatus | undefined) => s?.os === "windows";
export function updateAllText(n: number, statuses: (HostStatus | undefined)[]): string {
  return updateAllBody(n) + (statuses.some(isWindows) ? ` ${fmt("update.all.body.windowsNote")}` : "");
}

export function updateErrorText(name: string, error: string): string {
  return updateErrorLine(name, error).text;
}

export function updateErrorLine(name: string, error: string): UpdateLine {
  const approved = /r_[0-9a-f]{8}/.test(error) ? undefined : APPROVED.find(a => a.re.test(error.trim()));
  if (approved) return { text: error.trim(), named: names(approved.key) };
  console.debug("update failed:", error.split(":")[0]);
  // The Daemon's failure codes when it fetches a release itself.
  if (error.includes("update-download-failed")) return { text: fmt("update.downloadFailed", { name }), named: true };
  if (error.includes("update-verify-failed")) return { text: fmt("update.verifyFailed", { name }), named: true };
  if (error.includes("update-owner-unavailable")) return { text: fmt("update.ownerUnavailable", { name }), named: true };
  if (error.includes("update-desktop-changed")) return { text: fmt("update.desktopChanged", { name }), named: true };
  if (error.includes("update-desktop-bad")) return { text: fmt("update.desktopBad", { name }), named: true };
  if (error.includes("update-desktop-busy")) return { text: fmt("update.desktopBusy", { name }), named: true };
  if (error.includes("update-desktop-no-room")) return { text: fmt("update.desktopNoRoom", { name }), named: true };
  if (/offline|unreachable|not connected/i.test(error)) return { text: fmt("update.offline", { name }), named: true };
  if (/\bbusy\b/i.test(error)) return { text: fmt("update.busy", { name }), named: true };
  return { text: fmt("update.notBack", { name }), named: true };
}

// What a machine's update row is made of; `visible`: it has anything to show. A machine whose
// xshell is too old for an update over the Ring (`ring-update-unsupported`) simply offers
// nothing (plan D8); only an identity-bound alias explains itself.
function updateRow(id: string, status: HostStatus | undefined, state: ReturnType<typeof hostUpdates.getSnapshot>) {
  const action = status?.host === id ? updateAction(status) : null;
  const busy = updateRunning(status, state.invoking[id]);
  const error = updateError(id, status, state);
  const unavailable = status?.updateUnavailable && (!!status.updateAction || !!status.routeUpdateUnavailable) ? status.updateUnavailable : null;
  const alias = status?.routeUpdateUnavailable === "identity-bound-alias";
  return { action, busy, error, unavailable, alias, visible: !!(action || busy || unavailable || alias || error) };
}

/// `HostUpdateAction` renders something for this machine.
export function hasUpdateRow(id: string, status: HostStatus | undefined, state: ReturnType<typeof hostUpdates.getSnapshot>): boolean {
  return updateRow(id, status, state).visible;
}

export function HostUpdateAction({ host, status, description = false }: { host: UpdateHost; status: HostStatus | undefined; description?: boolean }) {
  const state = useSyncExternalStore(hostUpdates.subscribe, hostUpdates.getSnapshot, hostUpdates.getSnapshot);
  const { action, busy, error, unavailable, alias, visible } = updateRow(host.id, status, state);
  const blocked = !!state.confirmation || !!(state.all && !state.all.done);
  // A running update may no longer offer itself; then its source is the one confirmed.
  const source = updateSource(status) ?? (busy ? state.sources[host.id] : null);
  if (!visible) return null;
  return <div className="host-update-action">
    {description && !busy && status && (action || unavailable) && <span>{source === "release" ? fmt("update.release.older", { host: host.name, daemonVersion: status.daemonVersion ?? "", version: status.updateVersion ?? "" })
      : fmt("hosts.update.older", { host: host.name, daemonVersion: status.daemonVersion ?? "", desktopVersion: status.desktopVersion })}</span>}
    {alias && <span>This identity-bound alias cannot update the Daemon. Use its configured SSH route.</span>}
    {unavailable ? unavailable === "desktop-owned" ? <DesktopOwned name={host.name} os={status?.os} /> : <span>{fmt("hosts.update.oldOwner", { host: host.name })}</span> : <>
      {/* With a description (Hosts settings) the progress line names its machine. */}
      {busy ? <span role="status">{description && `${host.name}: `}{fmt(progressKey(status, source))}</span>
        : action && <button className="btn btn-ghost settings-action-btn" disabled={blocked} onClick={() => status && hostUpdates.ask(host, status)}>{fmt(error ? "update.retry" : "update.action")}</button>}
    </>}
    {error && <span className="host-row-error" role="alert">{updateErrorText(host.name, error)}</span>}
  </div>;
}

/// One line of an "Update all" result (Settings and the Update Notice).
export function resultText(r: AllResult): string {
  return resultLine(r).text;
}

/// The same with whether it names its machine (the notice prefixes the name when it does not).
export function resultLine(r: AllResult): UpdateLine {
  switch (r.outcome) {
    case "ok": return { text: `${r.host.name}: ${fmt("update.done", { new: r.version })}`, named: true };
    case "failed": return updateErrorLine(r.host.name, r.error ?? "");
    case "skipped":
      switch (r.reason) {
        case "current": return { text: `${r.host.name}: ${fmt("update.current")}`, named: true };
        case "offline": return { text: fmt("update.offline", { name: r.host.name }), named: true };
        case "unsupported": return { text: fmt("update.all.leftOut", { name: r.host.name }), named: true };
        case "desktop": return { text: fmt("hosts.update.desktopOwned", { host: r.host.name }), named: true };
        case "busy": return { text: fmt("update.busy", { name: r.host.name }), named: true };
      }
  }
}

const count = (n: number) => n === 1 ? fmt("update.count.one") : fmt("update.count.other", { n });

/// "Update all": updates every machine in `hosts` that has an update offered, one after
/// another, after one confirmation. Self-contained: statuses come from the Host registry.
export function HostUpdateAll({ hosts }: { hosts: UpdateHost[] }) {
  const snap = useHostsSnapshot();
  const state = useSyncExternalStore(hostUpdates.subscribe, hostUpdates.getSnapshot, hostUpdates.getSnapshot);
  const statusOf = (id: string) => snap.status[id];
  const eligible = hosts.filter(h => statusOf(h.id)?.host === h.id && !skipReason(statusOf(h.id)));
  const run = state.all;
  if (run && run.confirmed) {
    return <div className="host-update-all" role="status">
      {run.current && <span>{run.current.name}: {fmt(state.sources[run.current.id] === "release" ? "update.downloading" : "update.sending")}</span>}
      {[...run.results, ...(run.done ? run.skipped : [])].map(r => <span key={r.host.id} className={r.outcome === "failed" ? "host-row-error" : undefined}>{resultText(r)}</span>)}
    </div>;
  }
  if (eligible.length < 1) return null;
  return <div className="host-update-all">
    <span>{count(eligible.length)}</span>
    <button className="btn btn-ghost settings-action-btn" disabled={!!state.confirmation || !!run}
      onClick={() => hostUpdates.askAll(hosts.map(h => ({ host: h, status: statusOf(h.id) })))}>{fmt("update.all", { n: eligible.length })}</button>
  </div>;
}

// Mounted once in App, not inside a Tab or settings row: an open confirmation never
// changes its Host when focus/navigation changes, and cannot appear twice.
export function HostUpdateConfirmation() {
  const { confirmation, all } = useSyncExternalStore(hostUpdates.subscribe, hostUpdates.getSnapshot, hostUpdates.getSnapshot);
  const snap = useHostsSnapshot();
  if (all && !all.confirmed) {
    // The list of machines stays visible beside the approved body.
    const names = all.queue.map(c => c.host.name).join(", ");
    return <ConfirmDialog title={fmt("update.all.title")}
      body={`${updateAllText(all.queue.length, all.queue.map(c => snap.status[c.host.id]))} ${names}`}
      confirm={fmt("update.all.confirm")} cancel={fmt("update.all.cancel")} onConfirm={hostUpdates.confirmAll} onCancel={hostUpdates.cancelAll} />;
  }
  if (!confirmation) return null;
  const { host } = confirmation;
  const n = snap.live[host.id]?.length;
  return <ConfirmDialog title={fmt("hosts.update.confirmTitle", { host: host.name })}
    body={fmt(isWindows(snap.status[host.id]) ? "hosts.update.confirmBody.windows" : "hosts.update.confirmBody", { host: host.name }) + (n === undefined ? "" : ` ${fmt("hosts.row.terminals", { n })}`)}
    confirm={fmt("update.action")} onConfirm={hostUpdates.confirm} onCancel={hostUpdates.cancel} />;
}
