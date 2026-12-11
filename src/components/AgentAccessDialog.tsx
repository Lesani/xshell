import { useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { X } from "lucide-react";
import type { Tab } from "../types";
import type { RegistrySnapshot } from "../hosts/registry";
import type { RightRequest } from "../hosts/types";
import type { AccessDialogState, AgentAccessController } from "../rights/controller";
import { accessUnavailable, grantorLabel, infoOf, linkCandidates, nameOfRef, requestView, wireOfRef, type AccessTerminal, type LinkCandidate } from "../rights/model";
import { fmt } from "../rights/strings";
import { timeAgo } from "../utils";
import { ConfirmDialog } from "./ConfirmDialog";
import { LinkTargetPicker } from "./LinkTargetPicker";
import { useModal } from "./useModal";

// "Agent access" for one Terminal (ADR-0023): Control, its Links, who may use it, and its
// pending requests. Everything shown comes from the `terminals` list; a change shows as pending
// until the list reflects it. A request is never answered with Permission Prompt options: only
// Give access (after a confirmation that names holder, target and permission) or Decline.

function Switch({ checked, disabled, label, testId, onChange }: { checked: boolean; disabled: boolean; label: string; testId: string; onChange: (v: boolean) => void }) {
  return <label className={`settings-toggle ${disabled ? "settings-toggle-disabled" : ""}`}>
    <input type="checkbox" role="switch" aria-label={label} checked={checked} disabled={disabled} data-testid={testId} onChange={e => onChange(e.target.checked)} />
    <span className="settings-toggle-slider" />
  </label>;
}

type Picker = { mode: "add" } | { mode: "grant"; request: string };

// What a Link grant's confirmation says: a new Link, or what it does to the Link the holder
// already has (it adds Answer prompts, or leaves the Link as it is).
function grantBody(answerPrompts: boolean, existing: { answerPrompts: boolean } | undefined) {
  if (!existing) return answerPrompts ? "access.grant.confirm.body.linkAnswer" : "access.grant.confirm.body.link";
  return answerPrompts && !existing.answerPrompts ? "access.grant.confirm.body.existingAnswer" : "access.grant.confirm.body.existing";
}

export function AgentAccessDialog({ dialog, tab, tabs, snap, controller, returnFocus }: {
  dialog: AccessDialogState; tab: Tab; tabs: Tab[]; snap: RegistrySnapshot; controller: AgentAccessController;
  // Gets keyboard focus when the dialog closes (the terminal it was opened over), if still there.
  returnFocus?: HTMLElement | null;
}) {
  const id = useId();
  const panel = useRef<HTMLDivElement>(null);
  const [picker, setPicker] = useState<Picker | null>(null);
  // The person's own Answer prompts choice per Link request; off unless they turn it on (D3).
  const [answerChoice, setAnswerChoice] = useState<Record<string, boolean>>({});
  useModal(panel, true);
  // After useModal's own return (a layout cleanup, so this passive one runs later and wins): the
  // element that had focus before the dialog may be a menu item that is gone by now.
  const returnTo = useRef(returnFocus);
  useEffect(() => () => { const el = returnTo.current; if (el && el.isConnected) el.focus(); }, []);

  const holder: AccessTerminal = { host: dialog.host, wire: dialog.wire, terminal: dialog.terminal };
  const rights = infoOf(snap, dialog.wire, dialog.terminal)?.rights ?? {};
  const unavailable = accessUnavailable(tab, snap);
  const busy = !!dialog.pending || !!unavailable;
  const holderName = tab.customTitle || tab.title;
  const groups = linkCandidates(holder, tabs, snap);
  // A grant may pick a Terminal the holder already has a Link to (it can add Answer prompts).
  const grantGroups = linkCandidates(holder, tabs, snap, "grant");
  const name = (ref: Parameters<typeof nameOfRef>[0]) => nameOfRef(ref, dialog.wire, tabs, snap);
  const by = (g: Parameters<typeof grantorLabel>[0]) => grantorLabel(g, dialog.wire, tabs, snap);

  const grantLink = (req: RightRequest, c: LinkCandidate) => controller.requestGrant(req.id, { target: c.ref, holderName, targetName: c.name, answerPrompts: !!answerChoice[req.id], ...(c.existing ? { existing: c.existing } : {}) });
  const onPick = (c: LinkCandidate) => {
    const p = picker;
    setPicker(null);
    if (!p || c.disabled) return;
    if (p.mode === "add") { controller.change({ op: "link-add", target: c.ref }); return; }
    const req = rights.requests?.find(q => q.id === p.request);
    if (req) grantLink(req, c);
  };

  const c = dialog.confirm;
  const confirm = !c ? null
    : c.kind === "control" || c.kind === "grant-control"
      ? { title: fmt("access.control.confirm.title"), body: fmt("access.control.confirm.body"), ok: fmt("access.control.confirm.ok"), testId: c.kind === "control" ? "access-confirm-control" : "access-confirm-grant" }
      : c.kind === "link-answer"
        ? { title: fmt("access.link.answer.confirm.title"), body: fmt("access.link.answer.confirm.body"), ok: fmt("access.link.answer.confirm.ok"), testId: "access-confirm-answer" }
        : { title: fmt("access.grant.confirm.title"), body: fmt(grantBody(c.answerPrompts, c.existing), { holder: c.holderName, target: c.targetName }), ok: fmt("access.grant.confirm.ok"), testId: "access-confirm-grant" };

  return createPortal(<div className="settings-overlay access-overlay" onPointerDown={e => { if (e.target === e.currentTarget && !c && !picker) controller.dismiss(); }}>
    <div ref={panel} className="settings-panel access-dialog" role="dialog" aria-modal="true" aria-labelledby={`${id}-title`} data-testid="access-dialog" data-terminal={dialog.terminal}
      onKeyDown={e => { e.stopPropagation(); if (e.key === "Escape" && !c && !picker) { e.preventDefault(); controller.dismiss(); } }}>
      <div className="settings-header">
        <span id={`${id}-title`}>{fmt("access.dialog.title", { tab: holderName })}</span>
        <button className="settings-close" onClick={controller.dismiss} aria-label={fmt("access.dialog.close")} data-testid="access-dialog-close"><X size={14} /></button>
      </div>
      <div className="settings-body">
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
        </section>

        <section className="access-section" aria-labelledby={`${id}-links`} data-testid="access-links">
          <h3 id={`${id}-links`}>{fmt("access.links.heading")}</h3>
          <p className="settings-row-desc">{fmt("access.links.desc")}</p>
          {!rights.links?.length && <p className="access-empty">{fmt("access.links.empty")}</p>}
          {rights.links?.map(l => <div key={`${l.target.host ?? ""}:${l.target.terminal}`} className="access-row" data-testid="access-link-row" data-terminal={l.target.terminal}>
            <span className="access-row-text">
              <span className="access-row-title">{name(l.target)}</span>
              <span className="access-row-detail">{by(l.by)}</span>
            </span>
            <label className="access-answer">
              <span>{fmt("access.link.answer.label")}</span>
              <Switch checked={l.answerPrompts} disabled={busy} label={fmt("access.link.answer.label")} testId="access-link-answer"
                onChange={v => controller.change({ op: "link-set-answer", target: l.target, answerPrompts: v })} />
            </label>
            <button className="btn btn-ghost" disabled={busy} data-testid="access-link-remove" onClick={() => controller.change({ op: "link-remove", target: l.target })}>{fmt("access.link.remove")}</button>
          </div>)}
          <button className="btn btn-ghost access-add" disabled={busy} data-testid="access-link-add" onClick={() => setPicker({ mode: "add" })}>{fmt("access.links.add")}</button>
        </section>

        <section className="access-section" aria-labelledby={`${id}-inbound`} data-testid="access-inbound">
          <h3 id={`${id}-inbound`}>{fmt("access.inbound.heading")}</h3>
          <p className="settings-row-desc">{fmt("access.inbound.desc")}</p>
          {!rights.inbound?.length && <p className="access-empty">{fmt("access.inbound.empty")}</p>}
          {rights.inbound?.map(l => {
            // Inbound edits go to the holder's Daemon; only a holder on this Host can be reached here (D4).
            const sameHost = wireOfRef(snap, dialog.wire, l.holder) === dialog.wire;
            const off = busy || !sameHost;
            const whyId = `${id}-in-${l.holder.terminal}`;
            const target = { terminal: dialog.terminal };
            return <div key={`${l.holder.host ?? ""}:${l.holder.terminal}`} className="access-row" data-testid="access-inbound-row" data-terminal={l.holder.terminal}
              aria-describedby={sameHost ? undefined : whyId}>
              <span className="access-row-text">
                <span className="access-row-title">{name(l.holder)}</span>
                <span className="access-row-detail">{by(l.by)}</span>
                {!sameHost && <span className="access-row-reason" id={whyId} data-testid="access-inbound-disabled">{fmt("access.inbound.disabled.otherHost")}</span>}
              </span>
              <label className="access-answer">
                <span>{fmt("access.link.answer.label")}</span>
                <Switch checked={l.answerPrompts} disabled={off} label={fmt("access.link.answer.label")} testId="access-inbound-answer"
                  onChange={v => controller.change({ op: "link-set-answer", target, answerPrompts: v }, l.holder.terminal)} />
              </label>
              <button className="btn btn-ghost" disabled={off} data-testid="access-inbound-remove" onClick={() => controller.change({ op: "link-remove", target }, l.holder.terminal)}>{fmt("access.link.remove")}</button>
            </div>;
          })}
        </section>

        <section className="access-section" aria-labelledby={`${id}-requests`} data-testid="access-requests">
          <h3 id={`${id}-requests`}>{fmt("access.requests.heading")}</h3>
          {!rights.requests?.length && <p className="access-empty">{fmt("access.requests.empty")}</p>}
          {rights.requests?.map(req => {
            const view = requestView(req, holder, grantGroups, snap);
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
        </section>

        {dialog.error && <p className="access-error" role="alert" data-testid="access-error">{dialog.error}</p>}
        {dialog.pending && <p className="access-note" role="status" data-testid="access-pending">{fmt("access.pending")}</p>}
      </div>
      <div className="settings-footer">
        <button className="btn btn-ghost" onClick={controller.dismiss}>{fmt("access.dialog.close")}</button>
      </div>
    </div>
    {picker && <LinkTargetPicker mode={picker.mode} groups={picker.mode === "grant" ? grantGroups : groups} onPick={onPick} onCancel={() => setPicker(null)} />}
    {confirm && <ConfirmDialog title={confirm.title} body={confirm.body} confirm={confirm.ok} testId={confirm.testId}
      onConfirm={() => { void controller.confirm(); }} onCancel={controller.cancelConfirm} />}
  </div>, document.body);
}
