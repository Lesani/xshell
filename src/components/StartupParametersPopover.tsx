import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useModal } from "./useModal";
import { X as XIcon, Plus } from "lucide-react";
import type { AgentId } from "../agents";
import { fmt } from "../hosts/strings";
import {
  addTyped, applyList, displayList, followSpec, initDraft, isDirty, toggle, typedSent,
  type ApplyFailure, type DraftResult, type EntryError, type ParamsDraft,
} from "../tabs/startupParameters";

// The Startup Parameters popover of an agent Tab (#141, P-14 to P-16). It holds only the draft
// and the text field; everything else comes from the TerminalTab. Closing discards the draft;
// an X removes an offered entry at once (not part of the draft). A modal in a portal: Tab and
// Shift+Tab stay inside, the app behind is inert, Escape closes and focus returns to what had
// it before (the rail button); refusals and outcomes are announced.

export interface StartupParametersPopoverProps {
  anchor: DOMRect;              // the rail button
  agent: AgentId;
  agentLabel: string;
  spec: string[];               // the Terminal's list from the live spec
  offered: string[];            // this agent's offered list
  held: ReadonlySet<string>;    // entries some known Terminal of this agent holds
  blocked: string | null;       // why a Relaunch is impossible now (Host away, busy, ...)
  working: boolean;             // the agent is working (Agent Status, not stale)
  applying: boolean;            // this popover's Apply is in flight
  error: ApplyFailure | null;
  onApply: (list: string[], typed: string[]) => void;
  onRemove: (entry: string) => void;
  onClose: () => void;
}

const WIDTH = 320;
const INVALID: Record<EntryError | "tooMany", Parameters<typeof fmt>[0] | null> = {
  empty: null,
  tooLong: "tab.params.invalid.tooLong",
  control: "tab.params.invalid.control",
  tooMany: "tab.params.invalid.tooMany",
};

export function StartupParametersPopover(p: StartupParametersPopoverProps) {
  const { spec, offered, held, applying, error } = p;
  const [draft, setDraft] = useState<ParamsDraft>(() => initDraft(spec));
  const [text, setText] = useState("");
  const [inputError, setInputError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  useModal(dialogRef, true);
  const specKey = JSON.stringify(spec);
  useEffect(() => { setDraft(d => followSpec(d, spec)); }, [specKey]); // eslint-disable-line react-hooks/exhaustive-deps
  // An Apply whose outcome is unknown (B16): the state comes from the `terminals` list, so the
  // draft starts again from it and follows it.
  useEffect(() => { if (error?.kind === "unknown") setDraft(initDraft(spec)); }, [error]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => { inputRef.current?.focus(); }, []);

  const closeRef = useRef(p.onClose);
  closeRef.current = p.onClose;
  const applyingRef = useRef(applying);
  applyingRef.current = applying;
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || applyingRef.current) return;
      e.preventDefault();
      closeRef.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  const close = () => { if (!applying) p.onClose(); };

  const rows = useMemo(() => displayList(offered, spec, draft.ticked, draft.typed), [offered, spec, draft.ticked, draft.typed]);
  const list = applyList(draft, spec, rows);
  const dirty = isDirty(draft, spec, rows);
  const canApply = dirty && !p.blocked && !applying;

  const result = (r: DraftResult): boolean => {
    if ("error" in r) {
      const key = INVALID[r.error];
      setInputError(key ? fmt(key) : null);
      return false;
    }
    setInputError(null);
    setDraft(r.draft);
    return true;
  };
  const add = () => {
    if (!text.trim() || applying) return;
    if (result(addTyped(draft, text, rows))) setText("");
  };

  const left = Math.max(8, Math.min(p.anchor.left - 4 - WIDTH, window.innerWidth - WIDTH - 8));
  const top = Math.max(8, Math.min(p.anchor.top, window.innerHeight * 0.3 - 8));
  const title = fmt("tab.params.popover.title");
  // The refused entry's row, while it is in the rows; otherwise the refusal shows at the
  // popover level, so it never vanishes while the popover is open.
  const refusedRow = error?.kind === "refused" && error.entry !== null && rows.includes(error.entry) ? error.entry : null;
  const applyLabel = applying ? fmt("tab.params.popover.applying", { agent: p.agentLabel })
    : p.working ? fmt("tab.params.popover.applyInterrupts") : fmt("tab.params.popover.apply", { agent: p.agentLabel });
  const popoverError = !error ? null
    : error.kind === "unknown" ? fmt("tab.params.unknownOutcome")
    : error.kind === "failed" ? fmt("tab.params.failed", { error: error.text })
    : refusedRow === null ? fmt("tab.params.refused", { agent: p.agentLabel, error: error.text })
    : null;
  const rowError = refusedRow !== null && error?.kind === "refused" ? fmt("tab.params.refused", { agent: p.agentLabel, error: error.text }) : null;

  return createPortal(
    <div className="file-ctx-backdrop" onClick={(e) => { if (e.target === e.currentTarget) close(); }} onContextMenu={(e) => { if (e.target === e.currentTarget) { e.preventDefault(); close(); } }}>
      <div ref={dialogRef} className="file-ctx-menu startup-params-popover" role="dialog" aria-modal="true" aria-label={title} data-params-popover style={{ left, top }}>
        <div className="skip-perms-confirm-title">{title}</div>
        <div className="startup-params-note">{fmt("tab.params.popover.body", { agent: p.agentLabel })}</div>
        <div className="startup-params-list">
          {rows.length === 0 && <div className="startup-params-note startup-params-empty">{fmt("tab.params.popover.empty")}</div>}
          {rows.map(entry => {
            const isHeld = held.has(entry);
            const canRemove = !isHeld && offered.includes(entry);
            const refused = refusedRow === entry;
            return (
              <div key={entry} className={`startup-params-row${refused ? " refused" : ""}`} data-params-entry={entry}>
                <label className="startup-params-check" title={isHeld ? `${entry}\n${fmt("tab.params.popover.held")}` : entry}>
                  <input type="checkbox" checked={draft.ticked.includes(entry)} disabled={applying} onChange={() => result(toggle(draft, entry))} />
                  <span className="startup-params-text">{entry}</span>
                </label>
                {canRemove && (
                  <button className="startup-params-remove" data-params-remove disabled={applying} title={fmt("tab.params.popover.remove", { param: entry })}
                    aria-label={fmt("tab.params.popover.remove", { param: entry })} onClick={() => p.onRemove(entry)}>
                    <XIcon size={11} />
                  </button>
                )}
                {refused && rowError && <div className="startup-params-error" data-params-error>{rowError}</div>}
              </div>
            );
          })}
        </div>
        <div className="startup-params-add">
          <input ref={inputRef} type="text" data-params-input value={text} disabled={applying} spellCheck={false} autoCapitalize="off" autoCorrect="off"
            aria-label={fmt("tab.params.popover.inputLabel")} placeholder={fmt("tab.params.popover.inputPlaceholder")}
            onChange={(e) => { setText(e.target.value); setInputError(null); }}
            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); add(); } }} />
          <button className="startup-params-add-btn" data-params-add disabled={applying || !text.trim()} onClick={add}><Plus size={12} /><span>{fmt("tab.params.popover.add")}</span></button>
        </div>
        {inputError && <div className="startup-params-error" data-params-input-error>{inputError}</div>}
        {draft.changedElsewhere && <div className="startup-params-note" data-params-changed>{fmt("tab.params.popover.changedElsewhere")}</div>}
        {p.blocked && <div className="startup-params-note" data-params-blocked>{p.blocked}</div>}
        {popoverError && <div className="startup-params-error" data-params-error>{popoverError}</div>}
        <div className="startup-params-buttons">
          <button className="startup-params-cancel" data-params-cancel disabled={applying} onClick={close}>{fmt("tab.params.popover.cancel")}</button>
          <button className="startup-params-apply" data-params-apply disabled={!canApply} title={!dirty && !applying ? fmt("tab.params.popover.noChanges") : undefined}
            onClick={() => { if (canApply) p.onApply(list, typedSent(draft, list)); }}>
            {applying && <span className="startup-params-spin" aria-hidden="true" />}{applyLabel}
          </button>
        </div>
        <div className="startup-params-live" role="status" aria-live="assertive" aria-atomic="true" data-params-live>{rowError ?? popoverError ?? ""}</div>
      </div>
    </div>,
    document.body,
  );
}
