import { useSyncExternalStore, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { AlertTriangle, GitFork, Pencil, X as XIcon } from "lucide-react";

// The notice corner: ONE bottom-right column for the whole app, over the content, never in the
// layout. The Update Notices and the Terminal notices (rename, branch, skip-permissions error)
// stand in it together, so they cannot overlap. Nothing here takes keyboard focus.

// The corner's slot element, held outside React: the Terminals are not descendants of the corner.
let slotEl: HTMLElement | null = null;
const listeners = new Set<() => void>();
const subscribe = (l: () => void) => { listeners.add(l); return () => { listeners.delete(l); }; };
const getSlot = () => slotEl;
const setSlot = (el: HTMLElement | null) => { if (slotEl === el) return; slotEl = el; listeners.forEach(l => l()); };

/// Mounted once in App, around the Update Notices. Terminal notices portal into its
/// `[data-terminal-notices]` slot, which sits below the Update Notices in the column.
export function NoticeCorner({ children }: { children?: ReactNode }) {
  return <div className="notice-corner" data-notice-corner>
    {children}
    <div className="terminal-notices" data-terminal-notices ref={setSlot} />
  </div>;
}

export type TabNoticeKind = "branch" | "rename" | "skip-error";

// A click on a notice leaves focus where it was (the Terminal).
const keepFocus = (e: { preventDefault: () => void }) => e.preventDefault();

/// One Terminal notice. Belongs to its Tab: it shows only while `onScreen` (active Tab or a
/// visible leaf of a split group); for a Tab in the background it renders nothing, and the
/// owner's state and timers keep running.
export function TabNotice({ kind, tabId, onScreen, oldTitle, newTitle, text, onDismiss }: {
  kind: TabNoticeKind; tabId: string; onScreen: boolean;
  oldTitle?: string; newTitle?: string; text?: string; onDismiss: () => void;
}) {
  const corner = useSyncExternalStore(subscribe, getSlot, getSlot);
  if (!corner || !onScreen) return null;
  const dismiss = <button className="tab-notice-dismiss" data-tab-notice-dismiss aria-label="Dismiss"
    tabIndex={-1} onClick={onDismiss}><XIcon size={12} /></button>;
  const body = kind === "skip-error"
    ? <>
        <AlertTriangle size={11} className="tab-notice-icon" />
        <span className="tab-notice-error-text">{text}</span>
      </>
    : <>
        {kind === "branch" ? <GitFork size={13} className="tab-notice-icon" /> : <Pencil size={13} className="tab-notice-icon" />}
        <span className="tab-notice-text">
          <span className="tab-notice-lead">{kind === "branch" ? "Branch detected — switched from" : "Rename detected — renamed from"}</span>
          <span className="tab-notice-title">{oldTitle}</span>
          <span className="tab-notice-lead">to</span>
          <span className="tab-notice-title">{newTitle}</span>
        </span>
      </>;
  return createPortal(
    <div className={`tab-notice tab-notice-${kind}`} data-tab-notice={kind} data-tab-notice-tab={tabId}
      role={kind === "skip-error" ? "alert" : "status"} onMouseDown={keepFocus}>
      {body}{dismiss}
    </div>, corner);
}
