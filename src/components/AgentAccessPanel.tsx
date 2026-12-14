import { useEffect, useId, useMemo, useRef, useState, useSyncExternalStore, type SyntheticEvent } from "react";
import { createPortal } from "react-dom";
import { KeyRound } from "lucide-react";
import type { Tab } from "../types";
import type { RegistrySnapshot } from "../hosts/registry";
import type { AnsweredRequest, RightRequest, TerminalRef } from "../hosts/types";
import { NO_CROSS, type CrossView } from "../hosts/rights";
import { AccessBindings, accessBindingKey, type AccessBindingDeps } from "../rights/bindings";
import { AgentAccessController, ringRemoveOutcome, type AccessDialogState, type AccessNote } from "../rights/controller";
import { useCrossView } from "../rights/crossView";
import { accessUnavailable, controlPending, grantorLabel, hostKeyOf, hostLabel, hostNameOfKey, inboundLinks, infoOf, linkCandidates, nameOfRef, outboundLinks, removalsPending, requestView, ringRemoveView, survivingControl, timeLeft, type AccessTerminal, type LinkCandidate, type RequestView } from "../rights/model";
import { fmt } from "../rights/strings";
import { timeAgo } from "../utils";
import { ConfirmDialog } from "./ConfirmDialog";
import { LinkTargetPicker } from "./LinkTargetPicker";

// "Agent access" for one Terminal (ADR-0023), in the Terminal's side panel below Startup
// Parameters: Control, its Links, who may use it, and its pending requests. Everything shown
// comes from the `terminals` list; a change shows as pending until the list reflects it. What the
// Desktop still owes other Hosts (removals of Links and of Control) shows in its own section,
// whether or not a row for it is on screen, and Control that another Host still reports shows
// from that Host's own report. A request is never answered with Permission Prompt options: only
// Give access (after a confirmation that names holder, target and permission) or Decline.
// Confirmations and the Link picker stay modal; the settings themselves are inline.

function Switch({ checked, disabled, label, testId, onChange }: { checked: boolean; disabled: boolean; label: string; testId: string; onChange: (v: boolean) => void }) {
  return <label className={`settings-toggle ${disabled ? "settings-toggle-disabled" : ""}`}>
    <input type="checkbox" role="switch" aria-label={label} checked={checked} disabled={disabled} data-testid={testId} onChange={e => onChange(e.target.checked)} />
    <span className="settings-toggle-slider" />
  </label>;
}

type Picker = { mode: "add" } | { mode: "grant"; request: string };

type RingRemoveView = Extract<RequestView, { kind: "ring-remove" }>;

// The device a Ring removal names: name, role and the start of its key.
const deviceLine = (v: RingRemoveView) => fmt("access.ask.ringRemove.device", { name: v.device, role: v.role, key: v.shortKey });

// The clock for Ring removal countdowns: ticks each second while one is pending.
function useNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [active]);
  return now;
}

// What a Link grant's confirmation says: a new Link, or what it does to the Link the holder
// already has (it adds Answer prompts, or leaves the Link as it is).
function grantBody(answerPrompts: boolean, existing: { answerPrompts: boolean } | undefined) {
  if (!existing) return answerPrompts ? "access.grant.confirm.body.linkAnswer" : "access.grant.confirm.body.link";
  return answerPrompts && !existing.answerPrompts ? "access.grant.confirm.body.existingAnswer" : "access.grant.confirm.body.existing";
}

// The panel's header: "Agent access for {tab}", ellipsis with the full text as its tooltip. It
// takes focus when a mark opens the panel.
function PanelHeader({ id, name }: { id: string; name: string }) {
  const text = fmt("access.panel.title", { tab: name });
  return <div className="git-panel-header access-panel-header">
    <KeyRound size={12} aria-hidden="true" />
    <h2 id={id} className="access-panel-title" title={text} tabIndex={-1} data-testid="access-panel-title">{text}</h2>
  </div>;
}

export function AgentAccessView({ dialog, tab, tabs, snap, controller, cross = NO_CROSS, titleId, onScreen = true, left = 0 }: {
  dialog: AccessDialogState; tab: Tab; tabs: Tab[]; snap: RegistrySnapshot; controller: AgentAccessController;
  // What waits for Hosts (slice 5): Control changes and Link removals not yet confirmed, and
  // the other Hosts' own reports of this Terminal's Control.
  cross?: CrossView;
  titleId?: string;
  // Off screen (another Tab shows): no countdown ticks. `left` counts up each time its Terminal
  // stops being the active one or leaves the screen: an open picker closes (the side panel
  // cancels the controller's confirmation).
  onScreen?: boolean;
  left?: number;
}) {
  const id = useId();
  const panel = useRef<HTMLDivElement>(null);
  const [picker, setPicker] = useState<Picker | null>(null);
  // The person's own Answer prompts choice per Link request; off unless they turn it on (D3).
  const [answerChoice, setAnswerChoice] = useState<Record<string, boolean>>({});
  useEffect(() => { if (left) setPicker(null); }, [left]);
  // The control in the panel that opened a confirmation or the picker (focused or clicked there;
  // focus inside the portaled modal never counts). It is disabled while the change is pending,
  // so it gets focus back once the modal is closed and nothing is pending, unless focus went
  // elsewhere meanwhile. A control that is gone by then (the row of a given request) leaves it
  // to the title.
  const lastFocus = useRef<HTMLElement | null>(null);
  const held = !!dialog.pending || !!dialog.confirm || !!picker;
  const wasHeld = useRef(held);
  useEffect(() => {
    const released = wasHeld.current && !held;
    wasHeld.current = held;
    if (!released) return;
    const el = lastFocus.current;
    const at = document.activeElement;
    if (at && at !== document.body && !panel.current?.contains(at)) return;
    if (el && el.isConnected && !(el as HTMLButtonElement).disabled) el.focus();
    else if (titleId) document.getElementById(titleId)?.focus();
  }, [held, titleId]);
  const remember = (e: SyntheticEvent) => {
    const t = e.target;
    if (t instanceof HTMLElement && t !== e.currentTarget && (e.currentTarget as HTMLElement).contains(t)) lastFocus.current = (t.closest("button, input") ?? t.closest("label")?.querySelector("input") ?? t) as HTMLElement;
  };

  const holder: AccessTerminal = { host: dialog.host, wire: dialog.wire, terminal: dialog.terminal };
  const rights = infoOf(snap, dialog.wire, dialog.terminal)?.rights ?? {};
  const unavailable = accessUnavailable(tab, snap);
  const busy = !!dialog.pending || !!unavailable;
  const holderName = tab.customTitle || tab.title;
  const links = outboundLinks(holder, snap);
  const inbound = inboundLinks(holder, snap);
  const groups = linkCandidates(holder, tabs, snap);
  // A grant may pick a Terminal the holder already has a Link to (it can add Answer prompts).
  const grantGroups = linkCandidates(holder, tabs, snap, "grant");
  const name = (ref: Parameters<typeof nameOfRef>[0]) => nameOfRef(ref, dialog.wire, tabs, snap);
  const by = (g: Parameters<typeof grantorLabel>[0]) => grantorLabel(g, dialog.wire, tabs, snap);
  const thisHost = hostLabel(snap, dialog.wire);
  const control = controlPending(holder, snap, cross);
  const removals = removalsPending(holder, snap, cross);
  // A note of a Link removal still owed holds while the Desktop's record has that removal: a read
  // after the note was first shown that no longer has it (the Host came back) takes it away.
  const noteRead = useRef<{ note: AccessNote; seq: number } | null>(null);
  useEffect(() => {
    const n = dialog.note;
    const owed = n?.removal;
    if (!n || !owed || !onScreen || cross.seq === undefined || cross.error) return;
    if (noteRead.current?.note !== n) { noteRead.current = { note: n, seq: cross.seq }; return; }
    if (cross.seq > noteRead.current.seq && !cross.removals.some(r => r.holder.terminal === owed.holder && r.target.terminal === owed.target)) controller.dropNote(n);
  }, [dialog.note, cross, onScreen, controller]);
  const removalOf = (t: TerminalRef) => removals.find(r => r.target.terminal === t.terminal && r.target.host === (t.host ?? hostKeyOf(snap, dialog.wire)));
  const surviving = survivingControl(!!rights.control, cross);
  // Control removals its Host still owes (whoever turned Control off), also while it is on again.
  const controlDebt = control?.owed ?? [];
  const showDebt = removals.length > 0 || controlDebt.length > 0;
  const now = useNow(onScreen && !!rights.requests?.some(q => q.right.kind === "ring-remove"));
  // Ended Ring removals stay readable (the agent's answered list): removed, declined or expired.
  const answeredRemovals = (rights.answered ?? []).filter((a): a is AnsweredRequest & { right: { kind: "ring-remove" } } => a.right.kind === "ring-remove");

  const grantLink = (req: RightRequest, c: LinkCandidate) => controller.requestGrant(req.id, { target: c.ref, holderName, targetName: c.name, answerPrompts: !!answerChoice[req.id], ...(c.existing ? { existing: c.existing } : {}) });
  const onPick = (c: LinkCandidate) => {
    const p = picker;
    setPicker(null);
    if (!p || c.disabled) return;
    // A Link to another Host asks first (the controller); one on this Host is added at once.
    if (p.mode === "add") { controller.change({ op: "link-add", target: c.ref }); return; }
    const req = rights.requests?.find(q => q.id === p.request);
    if (req) grantLink(req, c);
  };

  const c = dialog.confirm;
  const confirm = !c ? null
    : c.kind === "ring-remove"
      ? { title: fmt("access.ask.ringRemove.confirm.title", { device: c.device }), body: fmt("access.ask.ringRemove.warning"), ok: fmt("access.ask.ringRemove.approve"), testId: "access-confirm-ring-remove" }
    : c.kind === "control" || c.kind === "grant-control"
      ? { title: fmt("access.control.confirm.title"), body: fmt("access.control.confirm.body"), ok: fmt("access.control.confirm.ok"), testId: c.kind === "control" ? "access-confirm-control" : "access-confirm-grant" }
      : c.kind === "link-answer"
        ? { title: fmt("access.link.answer.confirm.title"), body: fmt("access.link.answer.confirm.body", { holder: c.holderName, target: c.targetName }), ok: fmt("access.link.answer.confirm.ok"), testId: "access-confirm-answer" }
      : c.kind === "link-add"
        ? { title: fmt("access.addAcross.confirm.title"), body: fmt("access.addAcross.confirm.body", { holder: c.holderName, holderHost: c.holderHost, target: c.targetName, targetHost: c.targetHost }), ok: fmt("access.addAcross.confirm.ok"), testId: "access-confirm-add" }
        : { title: fmt("access.grant.confirm.title"), body: fmt(grantBody(c.answerPrompts, c.existing), { holder: c.holderName, target: c.targetName }), ok: fmt("access.grant.confirm.ok"), testId: "access-confirm-grant" };

  return <div ref={panel} className="access-panel" role="region" aria-labelledby={titleId} data-testid="access-panel" data-terminal={dialog.terminal}
    onFocus={remember} onClickCapture={remember}>
    {unavailable && <p className="access-note" role="status">{unavailable}</p>}

    <section className="access-section" aria-labelledby={`${id}-control`}>
      <div className="settings-row">
        <div className="settings-row-text">
          <div className="settings-row-title" id={`${id}-control`}>{fmt("access.control.label")}</div>
          <div className="settings-row-desc">{fmt("access.control.desc")}</div>
        </div>
        <div className="settings-row-control">
          <Switch checked={!!rights.control} disabled={busy} label={fmt("access.control.label")} testId="access-control-switch"
            onChange={on => controller.change({ op: "control", on })} />
        </div>
      </div>
      {((control?.on && control.hosts.length > 0) || surviving.length > 0) && <ul className="access-control-hosts" data-testid="access-control-hosts">
        {control?.on && control.hosts.map(h => <li key={h.key} className="access-row-reason" data-testid="access-control-host" data-state={h.state} data-host={h.key}>
          {fmt(h.state === "stale" ? "access.control.hostStale" : "access.control.hostPending", { host: hostNameOfKey(snap, h.key, h.name) })}
        </li>)}
        {surviving.map(r => <li key={`remote-${r.key}`} className="access-row-reason" data-testid="access-control-remote" data-host={r.key}>
          {fmt("access.control.remote", { host: hostNameOfKey(snap, r.key, r.name) })}
        </li>)}
      </ul>}
    </section>

    <section className="access-section" aria-labelledby={`${id}-links`} data-testid="access-links">
      <h3 id={`${id}-links`} className="access-heading" title={fmt("access.links.heading", { terminal: holderName })}>{fmt("access.links.heading", { terminal: holderName })}</h3>
      <p className="settings-row-desc">{fmt("access.links.desc")}</p>
      {!links.length && <p className="access-empty">{fmt("access.links.empty")}</p>}
      {links.map(l => {
        const remote = l.wire !== dialog.wire;
        const removal = remote ? removalOf(l.target) : undefined;
        const targetHost = l.wire ? hostLabel(snap, l.wire) : "";
        // A queued removal whose Link changed since (last review, E) is shown as a conflict;
        // the person reviews it and may remove the Link as it is now.
        const conflict = removal?.state === "conflict";
        const reason = conflict ? fmt("access.err.conflict")
          : removal ? fmt("access.link.removalPending", { host: hostNameOfKey(snap, removal.target.host ?? "", removal.targetName) })
          : l.health === "halfLinked" ? fmt("access.link.halfLinked", { target: targetHost, holder: thisHost })
          : l.health === "notConfirmed" ? fmt("access.link.notConfirmed", { target: targetHost }) : null;
        return <div key={`${l.target.host ?? ""}:${l.target.terminal}`} className="access-row" data-testid="access-link-row" data-terminal={l.target.terminal} data-health={removal ? "removal" : l.health}>
          <span className="access-row-text">
            <span className="access-row-title" title={name(l.target)}>{name(l.target)}</span>
            <span className="access-row-detail">{[remote && targetHost ? fmt("access.link.onHost", { host: targetHost }) : "", l.by ? by(l.by) : ""].filter(Boolean).join(" · ")}</span>
            {reason && <span className="access-row-reason" data-testid="access-link-reason">{reason}</span>}
          </span>
          <span className="access-row-controls">
            <label className="access-answer">
              <span>{fmt("access.link.answer.label")}</span>
              <Switch checked={l.answerPrompts} disabled={busy || l.health !== "ok" || !!removal} label={fmt("access.link.answer.label")} testId="access-link-answer"
                onChange={v => controller.change({ op: "link-set-answer", target: l.target, answerPrompts: v })} />
            </label>
            <button className="btn btn-ghost" disabled={busy || (!!removal && !conflict)} data-testid="access-link-remove" onClick={() => controller.change({ op: "link-remove", target: l.target })}>{fmt("access.link.remove")}</button>
          </span>
        </div>;
      })}
      <button className="btn btn-ghost access-add" disabled={busy} data-testid="access-link-add" onClick={() => setPicker({ mode: "add" })}>{fmt("access.links.add")}</button>
    </section>

    <section className="access-section" aria-labelledby={`${id}-inbound`} data-testid="access-inbound">
      <h3 id={`${id}-inbound`} className="access-heading" title={fmt("access.inbound.heading", { terminal: holderName })}>{fmt("access.inbound.heading", { terminal: holderName })}</h3>
      <p className="settings-row-desc">{fmt("access.inbound.desc")}</p>
      {!inbound.length && <p className="access-empty">{fmt("access.inbound.empty")}</p>}
      {inbound.map(({ link: l, wire, health }) => {
        // A holder on this Host: edits go to its Daemon (D4). On another Host: to this
        // Terminal's Host first (its record decides), then the holder's copy.
        const remote = wire !== dialog.wire;
        const off = busy || !wire;
        const whyId = `${id}-in-${l.holder.terminal}`;
        const target = { terminal: dialog.terminal };
        const holderHost = wire ? hostLabel(snap, wire) : "";
        const reason = !wire ? fmt("access.inbound.unknownHost")
          : health === "halfLinked" ? fmt("access.link.halfLinked", { target: thisHost, holder: holderHost }) : null;
        return <div key={`${l.holder.host ?? ""}:${l.holder.terminal}`} className="access-row" data-testid="access-inbound-row" data-terminal={l.holder.terminal} data-health={health}
          aria-describedby={reason ? whyId : undefined}>
          <span className="access-row-text">
            <span className="access-row-title" title={name(l.holder)}>{name(l.holder)}</span>
            <span className="access-row-detail">{[remote && holderHost ? fmt("access.link.onHost", { host: holderHost }) : "", by(l.by)].filter(Boolean).join(" · ")}</span>
            {reason && <span className="access-row-reason" id={whyId} data-testid="access-inbound-reason">{reason}</span>}
          </span>
          <span className="access-row-controls">
            <label className="access-answer">
              <span>{fmt("access.link.answer.label")}</span>
              <Switch checked={l.answerPrompts} disabled={off} label={fmt("access.link.answer.label")} testId="access-inbound-answer"
                onChange={v => controller.change({ op: "link-set-answer", target, answerPrompts: v }, l.holder.terminal, wire ?? undefined)} />
            </label>
            <button className="btn btn-ghost" disabled={off} data-testid="access-inbound-remove" onClick={() => controller.change({ op: "link-remove", target }, l.holder.terminal, wire ?? undefined)}>{fmt("access.link.remove")}</button>
          </span>
        </div>;
      })}
    </section>

    {showDebt && <section className="access-section" aria-labelledby={`${id}-debt`} data-testid="access-debt">
      <h3 id={`${id}-debt`}>{fmt("access.debt.heading")}</h3>
      {removals.map(r => {
        const host = hostNameOfKey(snap, r.target.host ?? "", r.targetName);
        return <div key={`link-${r.target.host ?? ""}:${r.target.terminal}`} className="access-row" data-testid="access-debt-link" data-terminal={r.target.terminal} data-state={r.state}>
          <span className="access-row-text">
            <span className="access-row-title">{fmt("access.debt.link", { target: name(r.target) })}</span>
            <span className="access-row-detail">{fmt("access.link.onHost", { host })}</span>
            <span className="access-row-reason">{r.state === "conflict" ? fmt("access.err.conflict") : fmt("access.link.removalPending", { host })}</span>
          </span>
        </div>;
      })}
      {controlDebt.map(h => {
        const host = hostNameOfKey(snap, h.key, h.name);
        return <div key={`control-${h.key}`} className="access-row" data-testid="access-debt-control" data-host={h.key} data-state={h.state}>
          <span className="access-row-text">
            <span className="access-row-title">{fmt("access.debt.control", { host })}</span>
            <span className="access-row-reason">{fmt("access.control.removalPending", { host })}</span>
          </span>
        </div>;
      })}
    </section>}

    <section className="access-section" aria-labelledby={`${id}-requests`} data-testid="access-requests">
      <h3 id={`${id}-requests`}>{fmt("access.requests.heading")}</h3>
      {!rights.requests?.length && !answeredRemovals.length && <p className="access-empty">{fmt("access.requests.empty")}</p>}
      {rights.requests?.map(req => {
        const view = requestView(req, holder, grantGroups, snap, now);
        if (view.kind === "ring-remove") {
          const removing = dialog.pending?.change.op === "grant" && dialog.pending.change.request === req.id;
          return <div key={req.id} className="access-request" data-testid="access-request-row" data-request={req.id} data-kind="ring-remove">
            <div className="access-row-title">{fmt("access.ask.ringRemove.title", { tab: holderName, device: view.device })}</div>
            <div className="access-row-detail" data-testid="access-ring-remove-device">{deviceLine(view)}</div>
            {req.reason && <div className="access-row-detail access-reason">{fmt("access.ask.ringRemove.reason", { reason: req.reason })}</div>}
            {view.expired
              ? <div className="access-row-reason" data-testid="access-ring-remove-expired">{fmt("access.ask.ringRemove.expired")}</div>
              : <div className="access-row-detail" data-testid="access-ring-remove-expires">{fmt("access.ask.ringRemove.expiresIn", { time: timeLeft(view.expiresAtMs, now) })}</div>}
            {removing && <div className="access-row-detail" role="status" data-testid="access-ring-remove-busy">{fmt("access.ask.ringRemove.removing")}</div>}
            <div className="access-actions">
              {!view.expired && <button className="btn btn-primary" disabled={busy} data-testid="access-request-grant" onClick={() => controller.grantRingRemove(req.id)}>{fmt("access.ask.ringRemove.approve")}</button>}
              <button className="btn btn-ghost" disabled={busy} data-testid="access-request-decline" onClick={() => controller.change({ op: "decline", request: req.id })}>{fmt("access.ask.ringRemove.decline")}</button>
            </div>
          </div>;
        }
        if (view.kind === "unknown") {
          return <div key={req.id} className="access-request" data-testid="access-request-row" data-request={req.id} data-kind="unknown">
            <div className="access-row-title">{fmt("access.request.unknown")}</div>
            {req.reason && <div className="access-row-detail access-reason">{fmt("access.request.reason", { reason: req.reason })}</div>}
            <div className="access-actions">
              <button className="btn btn-ghost" disabled={busy} data-testid="access-request-decline" onClick={() => controller.change({ op: "decline", request: req.id })}>{fmt("access.request.decline")}</button>
            </div>
          </div>;
        }
        const what = view.kind === "control" ? fmt("access.request.control")
          : view.kind === "link-hint" ? fmt("access.request.linkHint", { hint: view.hint })
          : fmt("access.request.link", { target: view.candidate?.name ?? (req.right.kind === "link" && req.right.target ? name(req.right.target) : "") });
        const canGrantNamed = view.kind === "link-named" && !!view.candidate && !view.unavailable;
        const mustPick = view.kind === "link-hint" || (view.kind === "link-named" && !canGrantNamed);
        return <div key={req.id} className="access-request" data-testid="access-request-row" data-request={req.id}>
          <div className="access-row-title">{what}</div>
          {view.kind !== "control" && view.asksAnswer && <div className="access-row-detail">{fmt("access.request.answerPrompts")}</div>}
          {req.reason && <div className="access-row-detail access-reason">{fmt("access.request.reason", { reason: req.reason })}</div>}
          <div className="access-row-detail">{fmt("access.request.at", { time: timeAgo(new Date(req.atMs).toISOString()) })}</div>
          {view.kind === "link-named" && view.missing && <div className="access-row-reason">{fmt("access.request.targetMissing")}</div>}
          {view.kind === "link-named" && view.unavailable && <div className="access-row-reason">{fmt(`access.picker.disabled.${view.unavailable}`)}</div>}
          {view.kind !== "control" && <label className="access-answer">
            <span>{fmt("access.link.answer.label")}</span>
            <Switch checked={!!answerChoice[req.id]} disabled={busy} label={fmt("access.link.answer.label")} testId="access-request-answer"
              onChange={v => setAnswerChoice(prev => ({ ...prev, [req.id]: v }))} />
          </label>}
          <div className="access-actions">
            {mustPick
              ? <button className="btn btn-primary" disabled={busy} data-testid="access-request-pick" onClick={() => setPicker({ mode: "grant", request: req.id })}>{fmt("access.request.pickTarget")}</button>
              : <button className="btn btn-primary" disabled={busy} data-testid="access-request-grant"
                onClick={() => view.kind === "link-named" && view.candidate ? grantLink(req, view.candidate) : controller.requestGrant(req.id)}>{fmt("access.request.grant")}</button>}
            <button className="btn btn-ghost" disabled={busy} data-testid="access-request-decline" onClick={() => controller.change({ op: "decline", request: req.id })}>{fmt("access.request.decline")}</button>
          </div>
        </div>;
      })}
      {answeredRemovals.map(a => {
        const view = ringRemoveView(a.right, now);
        const outcome = ringRemoveOutcome(a.state, a.outcome);
        return <div key={a.id} className="access-request access-answered" data-testid="access-answered-row" data-request={a.id} data-state={a.state} data-outcome={a.outcome?.state}>
          <div className="access-row-title">{fmt("access.ask.ringRemove.title", { tab: holderName, device: view.device })}</div>
          <div className="access-row-detail">{deviceLine(view)}</div>
          <div className="access-row-detail" data-testid="access-answered-outcome">{outcome}</div>
        </div>;
      })}
    </section>

    {cross.error && <p className="access-error" role="alert" data-testid="access-store-error">{fmt("access.store.error", { error: cross.error })}</p>}
    {dialog.error && <p className="access-error" role="alert" data-testid="access-error">{dialog.error}</p>}
    {dialog.note && !dialog.error && <p className="access-note" role="status" data-testid="access-note">{dialog.note.text}</p>}
    {dialog.pending && <p className="access-note" role="status" data-testid="access-pending">{fmt("access.pending")}</p>}

    {/* Modal on top of the app (useModal needs them in document.body). */}
    {picker && createPortal(<LinkTargetPicker mode={picker.mode} groups={picker.mode === "grant" ? grantGroups : groups} onPick={onPick} onCancel={() => setPicker(null)} />, document.body)}
    {confirm && createPortal(<ConfirmDialog title={confirm.title} body={confirm.body} confirm={confirm.ok} testId={confirm.testId}
      onConfirm={() => { void controller.confirm(c?.token); }} onCancel={controller.cancelConfirm} />, document.body)}
  </div>;
}

// What the panel needs from App: the Agent access state of each Terminal binding (it outlives
// the panel), the Tabs, and the registry's current snapshot.
export interface AccessPanelDeps extends AccessBindingDeps {
  bindings: AccessBindings;
}
export function accessPanelDeps(deps: AccessBindingDeps): AccessPanelDeps {
  return { ...deps, bindings: new AccessBindings(deps) };
}

// The reveal each binding has shown already (App counts reveals up), so a panel that mounts
// again later does not take focus for an old one.
const revealed = new WeakMap<AgentAccessController, number>();

// The side panel slot, for one Terminal Tab (a group shows several Terminals, each with its own
// panel); its state is the binding's controller. It follows its Tab: when the Terminal's Host
// becomes usable again, it binds again; while it can't, it shows the reason.
// `reveal`: a mark asked to show the panel (scroll to its top, focus its title), also when that
// mounts it. `onScreen`: off screen it reads nothing and nothing ticks. `active`: its Terminal is
// the active one; when it stops being that, an unsubmitted confirmation or picker is cancelled.
export function AgentAccessSidePanel({ tab, snap, deps, reveal = 0, width, onScreen = true, active = true }: {
  tab: Tab; snap: RegistrySnapshot; deps: AccessPanelDeps; reveal?: number; width?: number; onScreen?: boolean; active?: boolean;
}) {
  const key = accessBindingKey(tab);
  const ctl = useMemo(() => deps.bindings.get(tab), [deps, key]);
  const state = useSyncExternalStore(ctl.subscribe, ctl.getSnapshot, ctl.getSnapshot);
  useEffect(() => {
    ctl.invalidate();
    if (!ctl.getSnapshot().dialog) ctl.open(tab);
  }, [ctl, tab, snap]);
  // Its Terminal stops being the active one, or leaves the screen: no modal stays over another.
  const was = useRef({ active, onScreen });
  const [left, setLeft] = useState(0);
  useEffect(() => {
    const p = was.current;
    was.current = { active, onScreen };
    if (!((p.active && !active) || (p.onScreen && !onScreen))) return;
    if (ctl.getSnapshot().dialog?.confirm) ctl.cancelConfirm();
    setLeft(n => n + 1);
  }, [ctl, active, onScreen]);
  // Closed or off screen, the panel has shown the outcome of a finished change: it goes.
  useEffect(() => { if (onScreen) return () => ctl.acknowledge(); }, [ctl, onScreen]);
  const dialog = state.dialog;
  const current = dialog ? ctl.currentTab() : undefined;
  const cross = useCrossView(dialog && onScreen ? { host: dialog.wire, terminal: dialog.terminal } : null);
  const titleId = useId();
  const scroller = useRef<HTMLDivElement>(null);
  useEffect(() => {
    // Only a reveal this binding has not shown (another Tab's reveal sets this one back to 0).
    if (reveal <= (revealed.get(ctl) ?? 0)) return;
    revealed.set(ctl, reveal);
    scroller.current?.scrollTo?.({ top: 0 });
    scroller.current?.closest(".terminal-side-panel")?.scrollIntoView?.({ block: "nearest" });
    // The terminal of a Tab that becomes visible leaves the focus here (TerminalTab).
    document.getElementById(titleId)?.focus();
  }, [ctl, reveal, titleId]);
  const reason = accessUnavailable(tab, snap) ?? fmt("access.menu.unavailable.gone");
  return <div className="terminal-side-panel access-side-panel" style={{ width }} data-testid="access-side-panel">
    <PanelHeader id={titleId} name={tab.customTitle || tab.title} />
    <div className="access-panel-scroll" ref={scroller}>
      {dialog && current
        ? <AgentAccessView dialog={dialog} tab={current} tabs={deps.tabs()} snap={snap} controller={ctl} cross={cross} titleId={titleId} onScreen={onScreen} left={left} />
        : <p className="access-note" role="status" data-testid="access-unavailable">{reason}</p>}
    </div>
  </div>;
}

// Whether a terminal that becomes visible may take the focus: not from an Agent access panel
// that has it (a mark revealed that panel).
export function terminalMayTakeFocus(active: Element | null = document.activeElement): boolean {
  return !active?.closest?.(".access-side-panel");
}
