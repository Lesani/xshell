import { useEffect, useId, useRef, useState } from "react";
import { Search } from "lucide-react";
import { AgentIcon } from "../agents";
import { candidateKind, filterCandidates, type CandidateGroup, type LinkCandidate } from "../rights/model";
import { fmt } from "../rights/strings";
import { ShellIcon } from "./ShellIcon";
import { useModal } from "./useModal";

// Choose the Terminal for a Link ("add") or for a request that names none or one that can't be
// used ("grant"). Every agent Terminal of every listed Host, grouped by Host; rows that can't be
// a target stay visible, disabled, with the reason underneath.
export function LinkTargetPicker({ mode, groups, onPick, onCancel }: {
  mode: "add" | "grant"; groups: CandidateGroup[]; onPick: (c: LinkCandidate) => void; onCancel: () => void;
}) {
  const [query, setQuery] = useState("");
  const panel = useRef<HTMLDivElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const id = useId();
  useModal(panel, true);
  useEffect(() => { input.current?.focus(); }, []);
  const shown = filterCandidates(groups, query);
  return <div className="settings-overlay access-picker-overlay" onPointerDown={e => { if (e.target === e.currentTarget) onCancel(); }}>
    <div ref={panel} className="settings-panel access-picker" role="dialog" aria-modal="true" aria-labelledby={`${id}-title`} data-testid="access-picker"
      onKeyDown={e => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); onCancel(); } }}>
      <div className="settings-header"><span id={`${id}-title`}>{fmt(mode === "add" ? "access.picker.title.add" : "access.picker.title.grant")}</span></div>
      <div className="settings-body">
        <label className="search-bar access-picker-search">
          <Search size={12} className="search-bar-icon" />
          <input ref={input} className="search-bar-input" value={query} placeholder={fmt("access.picker.search")} aria-label={fmt("access.picker.search")}
            data-testid="access-picker-search" onChange={e => setQuery(e.target.value)} />
        </label>
        {shown.length === 0 && <p className="access-empty">{fmt("access.picker.empty")}</p>}
        {shown.map(g => <section key={g.wire} className="access-picker-group" aria-label={g.hostName}>
          <h3>{g.hostName}</h3>
          {g.candidates.map(c => <button key={c.terminal} type="button" className="access-picker-row" disabled={!!c.disabled}
            data-testid="access-picker-row" data-terminal={c.terminal} data-host={g.wire}
            aria-describedby={c.disabled ? `${id}-${c.terminal}-why` : undefined} onClick={() => onPick(c)}>
            {c.agent ? <AgentIcon agent={c.agent} size={14} /> : <ShellIcon id={c.shellId ?? undefined} size={14} />}
            <span className="access-row-text">
              <span className="access-row-title">{c.name}</span>
              <span className="access-row-detail">{[candidateKind(c), c.project].filter(Boolean).join(" · ")}</span>
              {c.disabled && <span className="access-row-reason" id={`${id}-${c.terminal}-why`}>{fmt(`access.picker.disabled.${c.disabled}`)}</span>}
              {!c.disabled && c.existing && <span className="access-row-detail" data-testid="access-picker-existing">{fmt("access.picker.existing")}</span>}
            </span>
          </button>)}
        </section>)}
      </div>
      <div className="settings-footer">
        <button type="button" className="btn btn-ghost" onClick={onCancel} data-testid="access-picker-cancel">{fmt("access.picker.cancel")}</button>
      </div>
    </div>
  </div>;
}
