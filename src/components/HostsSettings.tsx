import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Plus, RefreshCw, Pencil, Trash2, X, ChevronRight, PlugZap, CircleDot } from "lucide-react";
import { AGENT_IDS, AGENTS, AgentIcon } from "../agents";
import { ColorPicker } from "./ColorPicker";
import { HostBadge } from "./HostBadge";
import { HostUpdateAction } from "./HostUpdateAction";
import { ConfirmDialog } from "./ConfirmDialog";
import { LocalDaemonSettings } from "./LocalDaemonSettings";
import { fmt } from "../hosts/strings";
import { hintText, toHostConfig, validateHostForm, type HostFormErrors, type HostFormValues } from "../hosts/hostForm";
import { isUsableStatus } from "../hosts/registry";
import { buildText } from "../buildId";
import { phaseLabel, statusLabel, useHostsSnapshot } from "../hosts/useHosts";
import type { HostConfig, HostStatus, HostTestResult } from "../hosts/types";
import { useRingStatus } from "../ring/useRingStatus";
import type { ApprovedComputer, RingStatus } from "../ring/types";
import { addToRingErrorCode, addToRingErrorKey, sshRingView, RING_STAY_KEYS, type RingStayReason } from "../hosts/sshRing";

// Settings → Hosts: this computer's Daemon, and SSH Hosts (add, edit, test, reconnect, upgrade,
// remove, Add to Ring). The Ring's machines are in Settings → Ring; a Host added to the Ring
// moves there (#119) unless it has to stay an SSH Host (`ringMoveTarget`).
// Saving persists the `hosts` key in settings.json and reconfigures the registry (App).

interface Props {
  onSave: (hosts: HostConfig[]) => Promise<void>;
  onRemove: (id: string) => Promise<void>;
  // Add to Ring succeeded on this Host (#119): App moves it to the Ring list when it can.
  onAddedToRing?: (id: string) => Promise<void>;
  // Why Hosts added to the Ring in this session are still SSH Hosts.
  ringStays?: Record<string, RingStayReason>;
}

type TestState = { busy: boolean; text: string | null; ok: boolean };

function testText(r: HostTestResult, target: string): { text: string; ok: boolean } {
  if (!r.ok) {
    const hint = hintText(r.errorHint, target);
    return { text: fmt("hosts.test.failed", { error: r.error ?? "" }) + (hint ? ` ${hint}` : ""), ok: false };
  }
  if (r.installedVersion) return { text: fmt("hosts.test.ok", { os: r.os ?? "", arch: r.arch ?? "", version: r.installedVersion }), ok: true };
  return { text: fmt("hosts.test.okNotInstalled"), ok: true };
}

async function runTest(config: HostConfig): Promise<{ text: string; ok: boolean }> {
  try {
    return testText(await invoke<HostTestResult>("host_test", { config }), config.sshTarget);
  } catch (e) {
    return { text: fmt("hosts.test.failed", { error: typeof e === "string" ? e : (e as { message?: string })?.message ?? String(e) }), ok: false };
  }
}

// Re-render every second while a retry countdown is visible.
function useNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(t);
  }, [active]);
  return now;
}

function StatusChip({ status, now }: { status: HostStatus | undefined; now: number }) {
  const phase = phaseLabel(status);
  const retry = status?.nextRetryAt && status.nextRetryAt > now ? fmt("hosts.status.retryIn", { s: Math.ceil((status.nextRetryAt - now) / 1000) }) : null;
  const kind = status?.status ?? "reconnecting";
  return (
    <span className={`host-chip host-chip-${kind}`}>
      <span className="host-chip-dot" />
      {statusLabel(status)}{phase ? ` · ${phase}` : ""}{retry ? ` · ${retry}` : ""}
    </span>
  );
}

function HostForm({ initial, onSave, onCancel }: { initial: HostConfig | null; onSave: (cfg: HostConfig) => void; onCancel: () => void }) {
  const [values, setValues] = useState<HostFormValues>({ name: initial?.name ?? "", sshTarget: initial?.sshTarget ?? "", color: initial?.color, daemonCommand: initial?.daemonCommand ?? "", launchPrefixes: { ...initial?.launchPrefixes } });
  const [errors, setErrors] = useState<HostFormErrors>({});
  const [advanced, setAdvanced] = useState(!!initial?.daemonCommand || Object.values(initial?.launchPrefixes ?? {}).some(Boolean));
  const [aliases, setAliases] = useState<string[]>([]);
  const [test, setTest] = useState<TestState>({ busy: false, text: null, ok: false });

  useEffect(() => { invoke<string[]>("list_ssh_hosts").then(setAliases).catch(() => {}); }, []);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") onCancel(); };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onCancel]);

  const set = (patch: Partial<HostFormValues>) => { setValues(v => ({ ...v, ...patch })); setErrors({}); };
  const submit = () => {
    const e = validateHostForm(values);
    setErrors(e);
    if (Object.keys(e).length === 0) onSave(toHostConfig(values, initial?.id));
  };
  // Test the unsaved values (probe only: no install, no daemon start).
  const testNow = async () => {
    const e = validateHostForm(values);
    if (e.sshTarget || e.daemonCommand) { setErrors(e); return; }
    setTest({ busy: true, text: null, ok: false });
    const r = await runTest(toHostConfig({ ...values, name: values.name || values.sshTarget }, initial?.id));
    setTest({ busy: false, ...r });
  };

  return (
    <div className="settings-overlay" onClick={(e) => { if (e.target === e.currentTarget) onCancel(); }}>
      <div className="settings-panel host-form-panel">
        <div className="settings-header">
          <span>{initial ? fmt("hosts.form.titleEdit") : fmt("hosts.form.titleAdd")}</span>
          <button className="settings-close" onClick={onCancel} aria-label={fmt("hosts.form.cancel")}><X size={14} /></button>
        </div>
        <div className="settings-body">
          <div className="edit-field">
            <label className="edit-label">{fmt("hosts.form.name.label")}</label>
            <input autoFocus className="edit-input" value={values.name} placeholder={fmt("hosts.form.name.placeholder")} onChange={(e) => set({ name: e.target.value })} onKeyDown={(e) => { if (e.key === "Enter") submit(); }} />
            {errors.name && <div className="host-form-error">{errors.name}</div>}
          </div>
          <div className="edit-field">
            <label className="edit-label">{fmt("hosts.form.sshTarget.label")}</label>
            <input className="edit-input host-form-mono" list="xshell-ssh-aliases" value={values.sshTarget} placeholder={fmt("hosts.form.sshTarget.placeholder")} spellCheck={false} onChange={(e) => set({ sshTarget: e.target.value })} onKeyDown={(e) => { if (e.key === "Enter") submit(); }} />
            <datalist id="xshell-ssh-aliases">{aliases.map(a => <option key={a} value={a} />)}</datalist>
            {errors.sshTarget ? <div className="host-form-error">{errors.sshTarget}</div> : <div className="edit-hint">{fmt("hosts.form.sshTarget.help")}</div>}
          </div>
          <div className="edit-field">
            <ColorPicker label={fmt("hosts.form.color.label")} value={values.color} onChange={(color) => set({ color })} />
          </div>
          <div className="edit-field">
            <button className={`host-form-disclosure ${advanced ? "open" : ""}`} onClick={() => setAdvanced(a => !a)}><ChevronRight size={12} />{fmt("hosts.form.advanced")}</button>
            {advanced && (
              <div className="host-form-advanced">
                <label className="edit-label">{fmt("hosts.form.daemonCommand.label")}</label>
                <input className="edit-input host-form-mono" value={values.daemonCommand} placeholder={fmt("hosts.form.daemonCommand.placeholder")} spellCheck={false} onChange={(e) => set({ daemonCommand: e.target.value })} />
                {errors.daemonCommand ? <div className="host-form-error">{errors.daemonCommand}</div> : <div className="edit-hint">{fmt("hosts.form.daemonCommand.help")}</div>}
                <label className="edit-label host-form-subsection">{fmt("hosts.form.launchPrefix.label")}</label>
                {AGENT_IDS.map(agent => (
                  <div key={agent} className="host-form-prefix">
                    <span className="host-form-prefix-agent">{AGENTS[agent].label}</span>
                    <input className="edit-input host-form-mono" aria-label={`${fmt("hosts.form.launchPrefix.label")}: ${AGENTS[agent].label}`} value={values.launchPrefixes?.[agent] ?? ""} placeholder={fmt("hosts.form.launchPrefix.placeholder")} spellCheck={false} onChange={(e) => set({ launchPrefixes: { ...values.launchPrefixes, [agent]: e.target.value } })} />
                    {errors[`launchPrefix.${agent}`] && <div className="host-form-error">{errors[`launchPrefix.${agent}`]}</div>}
                  </div>
                ))}
                <div className="edit-hint">{fmt("hosts.form.launchPrefix.help")}</div>
              </div>
            )}
          </div>
          {test.text && <div className={`host-test-result ${test.ok ? "ok" : "failed"}`}>{test.text}</div>}
        </div>
        <div className="settings-footer">
          <button className="btn" disabled={test.busy} onClick={testNow}><PlugZap size={11} /> {test.busy ? fmt("hosts.row.testing") : fmt("hosts.row.test")}</button>
          <span style={{ flex: 1 }} />
          <button className="btn btn-ghost" onClick={onCancel}>{fmt("hosts.form.cancel")}</button>
          <button className="btn btn-primary" onClick={submit}>{fmt("hosts.form.save")}</button>
        </div>
      </div>
    </div>
  );
}

type RingAddState = { adding: boolean; added: boolean; error: string | null };

// Add to Ring (#115): the button, its progress, the success line, the member label and the
// error sentence. Not shown while this Desktop is in no Ring, or for a Windows Host. Keyed by
// the Host's connection (ssh target, daemon command): an edit starts it afresh, and a result
// that arrives for an earlier configuration, or after unmount, is ignored.
function RingAction({ host, status, ring, onAdded, stays }: { host: HostConfig; status: HostStatus | undefined; ring: RingStatus | null; onAdded?: (id: string) => Promise<void>; stays?: RingStayReason }) {
  const snap = useHostsSnapshot();
  const view = sshRingView(host, status, snap.available, ring);
  const [state, setState] = useState<RingAddState>({ adding: false, added: false, error: null });
  // The current invocation; bumped on unmount so a late result is dropped.
  const operation = useRef(0);
  useEffect(() => () => { operation.current++; }, []);
  if (view === "hidden") return null;
  const add = async () => {
    const mine = ++operation.current;
    setState({ adding: true, added: false, error: null });
    try {
      await invoke<ApprovedComputer>("ring_add_ssh_host", { host: host.id });
      if (operation.current === mine) setState({ adding: false, added: true, error: null });
      // Whether or not this row is still mounted: the Host is a member now.
      void onAdded?.(host.id).catch(() => {});
    } catch (e) {
      if (operation.current === mine) setState({ adding: false, added: false, error: addToRingErrorCode(e) });
    }
  };
  return (
    <div className="host-row-ring" data-ring-action={view}>
      {view === "member" ? (
        <span className="host-row-ring-member" data-ring-host-member><CircleDot size={11} /> {fmt("hosts.ring.member")}</span>
      ) : (
        <button className="btn btn-ghost settings-action-btn" data-ring-add disabled={state.adding || view === "offline"} aria-busy={state.adding || undefined}
          title={view === "offline" ? fmt("hosts.ring.offlineHint", { name: host.name }) : undefined} onClick={add}>
          <CircleDot size={11} /> {state.adding ? fmt("hosts.ring.adding") : fmt("hosts.ring.add")}
        </button>
      )}
      {view === "offline" && !state.adding && <span className="host-row-note" data-ring-offline-hint>{fmt("hosts.ring.offlineHint", { name: host.name })}</span>}
      {view === "member" && stays && <span className="host-row-note" data-ring-stays={stays}>{fmt(RING_STAY_KEYS[stays], { name: host.name })}</span>}
      {state.added && view !== "member" && <span className="host-row-note host-row-ring-added" data-ring-added>{fmt("hosts.ring.added", { name: host.name })}</span>}
      {state.error && !state.adding && view !== "member" && <span className="host-row-note host-row-warn" data-ring-error={state.error}>{fmt(addToRingErrorKey(state.error), { name: host.name })}</span>}
    </div>
  );
}

function HostRow({ host, onEdit, onRemove, now, ring, onAddedToRing, stays }: { host: HostConfig; onEdit: () => void; onRemove: () => void; now: number; ring: RingStatus | null; onAddedToRing?: (id: string) => Promise<void>; stays?: RingStayReason }) {
  const snap = useHostsSnapshot();
  const status = snap.status[host.id];
  const live = snap.live[host.id];
  const agents = snap.agents[host.id];
  const usable = isUsableStatus(status);
  const [test, setTest] = useState<TestState>({ busy: false, text: null, ok: false });
  const [details, setDetails] = useState(false);
  const hint = hintText(status?.errorHint, host.sshTarget);
  // A usable Host still shows why an upgrade did not take (it can be retried).
  const showError = !!status?.lastError && status.errorHint !== "update-failed" && (!usable || status.status === "upgrade-pending");
  const firstLine = status?.lastError?.split("\n").find(l => l.trim()) ?? "";

  const testNow = async () => {
    setTest({ busy: true, text: null, ok: false });
    const r = await runTest(host);
    setTest({ busy: false, ...r });
  };

  return (
    <div className="host-row">
      <div className="host-row-head">
        <HostBadge host={host.id} size="md" />
        <div className="host-row-title">
          <span className="host-row-name">{host.name}</span>
          <span className="host-row-target">{host.sshTarget}</span>
        </div>
        <StatusChip status={status} now={now} />
      </div>

      <HostUpdateAction host={host} status={status} description />
      {status?.status === "incompatible" && !status.updateAction && status.incompatibleReason === "daemon-newer" && <div className="host-row-note host-row-warn">{fmt("hosts.incompatible.newer")}</div>}
      {showError && (
        <div className="host-row-error">
          <span className="host-row-error-label">{fmt("hosts.row.lastError")}</span>
          <span className="host-row-error-text">{firstLine}</span>
          {hint && <div className="host-row-hint">{hint}</div>}
          {status!.lastError!.includes("\n") && <button className="host-row-link" onClick={() => setDetails(d => !d)}>{fmt("hosts.row.showDetails")}</button>}
          {details && <pre className="host-row-details">{status!.lastError}</pre>}
        </div>
      )}

      <div className="host-row-info">
        {status?.daemonVersion && <span>{status.daemonBuild === undefined ? fmt("hosts.row.daemonVersion", { v: status.daemonVersion }) : fmt("hosts.row.daemonVersionBuild", { v: status.daemonVersion, build: buildText(status.daemonBuild) })}</span>}
        {status?.installedDesktopVersion && status.installedDesktopVersion !== status.daemonVersion && <span>{fmt("hosts.row.desktopVersion", { version: status.installedDesktopVersion })}</span>}
        {live && <span>{fmt("hosts.row.terminals", { n: live.length })}</span>}
      </div>

      <div className="host-row-agents">
        <span className="host-row-agents-title">{fmt("hosts.row.agents.title")}</span>
        {usable && agents ? (
          AGENT_IDS.filter(a => agents[a]).map(a => (
            <span key={a} className="host-row-agent"><AgentIcon agent={a} size={12} /> {AGENTS[a].label}</span>
          ))
        ) : <span className="host-row-muted">{fmt("hosts.row.agents.unavailable")}</span>}
      </div>

      {test.text && <div className={`host-test-result ${test.ok ? "ok" : "failed"}`}>{test.text}</div>}

      <RingAction key={`${host.sshTarget}\n${host.daemonCommand ?? ""}`} host={host} status={status} ring={ring} onAdded={onAddedToRing} stays={stays} />

      <div className="host-row-actions">
        <button className="btn btn-ghost settings-action-btn" disabled={test.busy} onClick={testNow}><PlugZap size={11} /> {test.busy ? fmt("hosts.row.testing") : fmt("hosts.row.test")}</button>
        <button className="btn btn-ghost settings-action-btn" onClick={() => invoke("hosts_kick", { host: host.id }).catch(() => {})}><RefreshCw size={11} /> {fmt("hosts.row.reconnect")}</button>
        <span style={{ flex: 1 }} />
        <button className="btn btn-ghost settings-action-btn" onClick={onEdit}><Pencil size={11} /> {fmt("hosts.row.edit")}</button>
        <button className="btn btn-ghost settings-action-btn host-row-remove" onClick={onRemove}><Trash2 size={11} /> {fmt("hosts.row.remove")}</button>
      </div>


    </div>
  );
}

// The saved Hosts' rows. Only rendered when there is at least one: the Ring is asked whether
// this Desktop is in one (for Add to Ring) only then.
function HostRows({ hosts, now, onEdit, onRemove, onAddedToRing, ringStays }: { hosts: HostConfig[]; now: number; onEdit: (h: HostConfig) => void; onRemove: (h: HostConfig) => void; onAddedToRing?: (id: string) => Promise<void>; ringStays?: Record<string, RingStayReason> }) {
  const { status: ring } = useRingStatus();
  return <>{hosts.map(h => <HostRow key={h.id} host={h} now={now} ring={ring} onAddedToRing={onAddedToRing} stays={ringStays?.[h.id]} onEdit={() => onEdit(h)} onRemove={() => onRemove(h)} />)}</>;
}

export function HostsSettings({ onSave, onRemove, onAddedToRing, ringStays }: Props) {
  const snap = useHostsSnapshot();
  const hosts = snap.configs;
  const [editing, setEditing] = useState<HostConfig | "new" | null>(null);
  const [removing, setRemoving] = useState<HostConfig | null>(null);
  const now = useNow(hosts.some(h => !!snap.status[h.id]?.nextRetryAt));

  const save = async (cfg: HostConfig) => {
    const next = hosts.some(h => h.id === cfg.id) ? hosts.map(h => (h.id === cfg.id ? cfg : h)) : [...hosts, cfg];
    setEditing(null);
    await onSave(next);
  };

  return (
    <>
    <LocalDaemonSettings />
    <div className="settings-section">
      <div className="settings-section-head host-section-head">
        <div>
          <div className="settings-section-title">{fmt("hosts.section.title")}</div>
          <div className="settings-section-desc">{fmt("hosts.section.desc")}</div>
        </div>
        <button className="btn btn-primary settings-action-btn" onClick={() => setEditing("new")}><Plus size={11} /> {fmt("hosts.add")}</button>
      </div>
      <div className="settings-section-body">
        {hosts.length === 0 ? (
          <div className="host-empty">
            <div className="host-empty-title">{fmt("hosts.empty.title")}</div>
            <div className="host-empty-body">{fmt("hosts.empty.body")}</div>
          </div>
        ) : (
          <HostRows hosts={hosts} now={now} onEdit={setEditing} onRemove={setRemoving} onAddedToRing={onAddedToRing} ringStays={ringStays} />
        )}
      </div>
      {editing && <HostForm initial={editing === "new" ? null : editing} onSave={save} onCancel={() => setEditing(null)} />}
      {removing && (
        <ConfirmDialog title={fmt("hosts.remove.confirmTitle")} body={fmt("hosts.remove.confirmBody", { host: removing.name })} confirm={fmt("hosts.remove.confirm")}
          onConfirm={() => { const id = removing.id; setRemoving(null); onRemove(id); }} onCancel={() => setRemoving(null)} />
      )}
    </div>
    </>
  );
}
