import { useEffect, useState, useSyncExternalStore, type MouseEvent } from "react";
import { hostUpdates, updateSource, type AllResult, type AllRun } from "../hosts/hostUpdate";
import { LOCAL_HOST } from "../hosts/localHost";
import { skippedVersions } from "../hosts/skippedVersions";
import { desktopErrorText, desktopConsequenceText, desktopManualNeedsCommand, desktopManualText, desktopNotice, desktopRunningText, desktopUpdate, useDesktopUpdate, type DesktopUpdateState } from "../hosts/desktopUpdate";
import { fmt } from "../hosts/strings";
import { dismissPlan, fromVersion, hostsNotice, localSwitching, progressKey, pruneAcks, type Acks, type HostsNotice, type NoticeMachine } from "../hosts/updateNotice";
import { remoteHosts, useHostsSnapshot } from "../hosts/useHosts";
import { resultLine, updateErrorText, useInstallCommand } from "./HostUpdateAction";
import { CodeCopy } from "./CodeCopy";

// The Update Notices (CONTEXT.md): bottom-right, over the content, never above the work area,
// so they never change the size of a Terminal. A column: the Desktop slot (this Desktop's own
// update, and the Local Host's switching line) above the Hosts notice for all connected Remote Hosts together. Nothing here takes keyboard focus: no
// autoFocus, no `.focus()`, not an alertdialog; the confirmations are the existing dialogs.

// A click on any notice button leaves focus where it was (the Terminal); a confirmation it
// opens takes focus itself and gives it back when it closes.
const keepFocus = (e: MouseEvent) => e.preventDefault();

/// Mounted once in App. Fold state and acknowledged errors live per window and are never saved.
export function UpdateNotices() {
  const snap = useHostsSnapshot();
  const updates = useSyncExternalStore(hostUpdates.subscribe, hostUpdates.getSnapshot, hostUpdates.getSnapshot);
  const skips = useSyncExternalStore(skippedVersions.subscribe, skippedVersions.getSnapshot, skippedVersions.getSnapshot);
  const [folded, setFolded] = useState(true);
  const [acks, setAcks] = useState<Acks>({});
  const desktop = useDesktopUpdate();
  const notice = hostsNotice({ hosts: remoteHosts(snap), status: snap.status, updates, skips, acks });
  const pruned = pruneAcks(acks, notice);
  useEffect(() => { if (pruned !== acks) setAcks(pruned); }, [pruned, acks]);
  const switching = localSwitching(snap.status[LOCAL_HOST]);
  if (!notice && !switching && !desktopNotice(desktop)) return null;
  return <div className="update-notices" data-update-notices role="region" aria-label={fmt("update.notice.label")}>
    <DesktopNoticeSlot switching={switching} desktop={desktop} />
    {notice && <HostsUpdateNotice notice={notice} updates={updates} folded={folded} onFold={setFolded}
      onDismiss={() => {
        const plan = dismissPlan(notice);
        for (const { id, status } of plan.skip) skippedVersions.skip(id, status);
        setAcks(a => ({ ...a, ...plan.ack }));
        if (plan.closeRun) hostUpdates.dismissAll();
      }} />}
  </div>;
}

/// This Desktop's own slot, above the Hosts notice: this Desktop's update (offer, progress,
/// failure, or the manual text) and, while the Local Host switches its Daemon, the progress
/// line only (no versions, no controls). On every view.
export function DesktopNoticeSlot({ switching, desktop }: { switching: ReturnType<typeof localSwitching>; desktop: DesktopUpdateState | null }) {
  const notice = desktopNotice(desktop);
  return <>
    {notice && desktop && <DesktopUpdateNotice notice={notice} state={desktop} />}
    {switching && <div className="update-notice update-notice-local" data-local-switching role="status">{fmt(switching)}</div>}
  </>;
}

function DesktopUpdateNotice({ notice, state }: { notice: NonNullable<ReturnType<typeof desktopNotice>>; state: DesktopUpdateState }) {
  const version = state.available?.version ?? "";
  const dismiss = (v: string) => <button className="btn btn-ghost settings-action-btn" data-desktop-update-dismiss
    title={fmt("update.desktop.dismiss.description")} aria-description={fmt("update.desktop.dismiss.description")}
    onMouseDown={keepFocus} onClick={() => void desktopUpdate.dismiss(v)}>{fmt("update.desktop.dismiss")}</button>;
  return <div className="update-notice update-notice-desktop" data-desktop-update-notice={notice.kind} aria-label={fmt("update.desktop.label")}>
    {notice.kind === "running" && <span role="status" data-desktop-update-progress>{desktopRunningText(notice.phase, notice.progress)}</span>}
    {notice.kind === "failed" && <>
      <span className="host-row-error" role="alert">{desktopErrorText(notice.error)}</span>
      <div className="update-notice-actions">
        <button className="btn btn-ghost settings-action-btn update-notice-primary" data-desktop-update-retry
          onMouseDown={keepFocus} onClick={() => void desktopUpdate.retry(state)}>{fmt("update.desktop.retry")}</button>
        {/* An idle failure can be dismissed: that clears it and hides this version (the
            offer stays in Settings → About). With nothing on offer, the running version. */}
        {dismiss(version || state.current)}
      </div>
    </>}
    {(notice.kind === "offer" || notice.kind === "manual") && <>
      <span className="update-notice-headline">{fmt("update.desktop.available", { version: notice.version })}</span>
      <span className="update-notice-versions">{notice.kind === "offer" ? desktopConsequenceText() : desktopManualText(notice.reason)}</span>
      {notice.kind === "manual" && desktopManualNeedsCommand(notice.reason) && <ManualCommand />}
      <div className="update-notice-actions">
        {notice.kind === "offer" && <button className="btn btn-ghost settings-action-btn update-notice-primary" data-desktop-update-action
          onMouseDown={keepFocus} onClick={() => void desktopUpdate.install()}>{fmt("update.desktop.action")}</button>}
        {dismiss(version)}
      </div>
    </>}
  </div>;
}

type Updates = ReturnType<typeof hostUpdates.getSnapshot>;

const count = (n: number) => n === 1 ? fmt("update.notice.count.one") : fmt("update.notice.count.other", { n });

// "From 1.6.0 to 1.7.0"; without both versions just "Update available".
function versions(m: NoticeMachine): string {
  const to = m.status.updateVersion ?? m.status.desktopVersion;
  const from = fromVersion(m.status);
  return from && to ? fmt("update.versions", { old: from, new: to }) : fmt("update.available");
}

/// One machine: its progress while it runs, else its Update / Retry button and its error.
function MachineControls({ m, updates, blocked }: { m: NoticeMachine; updates: Updates; blocked: boolean }) {
  if (m.running) return <span role="status">{fmt(progressKey(m.status, updateSource(m.status) ?? updates.sources[m.host.id]))}</span>;
  return <>
    {m.offer && <button className="btn btn-ghost settings-action-btn update-notice-primary" data-update-action disabled={blocked}
      onMouseDown={keepFocus} onClick={() => hostUpdates.ask(m.host, m.status)}>{fmt(m.error ? "update.retry" : "update.action")}</button>}
    {m.error && <span className="host-row-error" role="alert">{updateErrorText(m.host.name, m.error)}</span>}
  </>;
}

function MachineRow({ m, updates, blocked }: { m: NoticeMachine; updates: Updates; blocked: boolean }) {
  return <div className="update-notice-row" data-update-row={m.host.id}>
    <span className="update-notice-name">{m.host.name}</span>
    {!m.running && <span className="update-notice-versions">{versions(m)}</span>}
    <span className="update-notice-controls"><MachineControls m={m} updates={updates} blocked={blocked} /></span>
  </div>;
}

// A run line always names its machine: some approved sentences (update.noBuild) do not, and
// the template says which (`resultLine`), not a search for the name in the text.
const runLine = (name: string, r: AllResult) => { const l = resultLine(r); return l.named ? l.text : `${name}: ${l.text}`; };

/// The lines of the shared "Update all": queued, current, then each result; the machines it
/// left out once it is done. A machine that went offline keeps the name it was queued with.
function RunLines({ run, updates }: { run: AllRun; updates: Updates }) {
  return <div className="update-notice-run" data-update-run role="status">
    {run.queue.map(c => {
      const result = run.results.find(r => r.host.id === c.host.id);
      if (result) return <span key={c.host.id} className={result.outcome === "failed" ? "host-row-error" : undefined}>{runLine(c.host.name, result)}</span>;
      if (run.current?.id === c.host.id) return <span key={c.host.id}>{c.host.name}: {fmt(updates.sources[c.host.id] === "release" ? "update.downloading" : "update.sending")}</span>;
      return <span key={c.host.id}>{c.host.name}: {fmt("update.notice.queued")}</span>;
    })}
    {run.done && run.skipped.map(r => <span key={r.host.id}>{runLine(r.host.name, r)}</span>)}
  </div>;
}

/// The Hosts notice. Collapsed: how many machines have an update, Update all, unfold, Dismiss.
/// Unfolded: one row per machine. One machine: its name, versions and own button. During an
/// "Update all": the run's lines, and Close once it is done.
export function HostsUpdateNotice({ notice, updates, folded, onFold, onDismiss }: { notice: HostsNotice; updates: Updates; folded: boolean; onFold: (folded: boolean) => void; onDismiss: () => void }) {
  const { machines, offered, single, run, dismissable } = notice;
  const blocked = !!updates.confirmation || !!(updates.all && !updates.all.done);
  const dismiss = <button className="btn btn-ghost settings-action-btn" data-update-dismiss disabled={!dismissable}
    title={fmt("update.notice.dismiss.description")} aria-description={fmt("update.notice.dismiss.description")} onMouseDown={keepFocus} onClick={onDismiss}>{fmt("update.notice.dismiss")}</button>;
  const fold = <button className="btn btn-ghost settings-action-btn update-notice-fold" data-update-fold aria-expanded={!folded}
    aria-label={fmt(folded ? "update.notice.unfold" : "update.notice.fold")} title={fmt(folded ? "update.notice.unfold" : "update.notice.fold")}
    onMouseDown={keepFocus} onClick={() => onFold(!folded)}>{folded ? "▴" : "▾"}</button>;

  if (run) {
    const lines = run.queue.length + (run.done ? run.skipped.length : 0);
    return <div className="update-notice" data-hosts-notice>
      <div className="update-notice-head">
        <span className="update-notice-headline" data-hosts-notice-count>{fmt("update.notice.running", { done: run.results.length, n: run.queue.length })}</span>
        {lines > 1 && fold}
      </div>
      {(!folded || lines <= 1) && <RunLines run={run} updates={updates} />}
      <div className="update-notice-actions">
        {run.done && <button className="btn btn-ghost settings-action-btn" data-update-run-close onMouseDown={keepFocus} onClick={hostUpdates.dismissAll}>{fmt("update.notice.close")}</button>}
        {dismiss}
      </div>
    </div>;
  }

  if (single) {
    const m = machines[0];
    return <div className="update-notice update-notice-single" data-hosts-notice>
      <MachineRow m={m} updates={updates} blocked={blocked} />
      <div className="update-notice-actions">{dismiss}</div>
    </div>;
  }

  const n = offered.length;
  const headline = n >= 1 ? count(n) : fmt(machines.some(m => m.running) ? "update.notice.inProgress" : "update.notice.failed");
  return <div className="update-notice" data-hosts-notice>
    <div className="update-notice-head">
      <span className="update-notice-headline" data-hosts-notice-count>{headline}</span>
      {fold}
    </div>
    {!folded && <div className="update-notice-rows">{machines.map(m => <MachineRow key={m.host.id} m={m} updates={updates} blocked={blocked} />)}</div>}
    <div className="update-notice-actions">
      {n >= 1 && <button className="btn btn-ghost settings-action-btn update-notice-primary" data-update-all disabled={blocked}
        onMouseDown={keepFocus} onClick={() => hostUpdates.askAll(offered.map(m => ({ host: m.host, status: m.status })))}>{fmt("update.all", { n })}</button>}
      {dismiss}
    </div>
  </div>;
}

function ManualCommand() {
  const command = useInstallCommand(true);
  return command ? <CodeCopy text={command} /> : null;
}
