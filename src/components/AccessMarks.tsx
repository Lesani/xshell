import { ShieldCheck, Link2 } from "lucide-react";
import type { AccessMarks } from "../rights/model";
import { fmt as accessFmt } from "../rights/strings";

// Agent access marks (ADR-0023): the tooltip lines, and small icons for Control and Links.
// Pending requests show as the Tab's ring, not an icon.
export function accessLines(marks: AccessMarks): string[] {
  return [
    ...(marks.control ? [accessFmt("access.mark.control")] : []),
    ...(marks.links ? [accessFmt("access.mark.links", { n: marks.links })] : []),
    ...(marks.asks ? [accessFmt("access.mark.asks", { n: marks.asks })] : []),
  ];
}
// The side panel's rail button while the panel is closed: "Agent access", then what the
// Terminal holds and asks for (the mark lines), so the state reads without opening it.
export function accessSummary(marks: AccessMarks): string {
  return [accessFmt("access.panel.button"), ...accessLines(marks)].join(" · ");
}
// The marks. With `onOpen` they are a button of their own (a sibling of the row or Tab, never
// inside it) that shows the Terminal's Agent access panel; its name is the summary. `asks`:
// also show the pending requests as text (a Project row, where no ring shows them).
export function AccessIcons({ marks, size = 10, onOpen, asks }: { marks: AccessMarks; size?: number; onOpen?: () => void; asks?: string }) {
  const showAsks = !!asks && marks.asks > 0;
  if (!marks.control && !marks.links && !showAsks) return null;
  const icons = <>
    {marks.control && <span className="access-mark access-mark-control" data-testid="access-mark-control" title={accessFmt("access.mark.control")} aria-label={onOpen ? undefined : accessFmt("access.mark.control")} role={onOpen ? undefined : "img"}><ShieldCheck size={size} aria-hidden="true" /></span>}
    {marks.links > 0 && <span className="access-mark access-mark-links" data-testid="access-mark-links" title={accessFmt("access.mark.links", { n: marks.links })} aria-label={onOpen ? undefined : accessFmt("access.mark.links", { n: marks.links })} role={onOpen ? undefined : "img"}><Link2 size={size} aria-hidden="true" /></span>}
    {showAsks && <span className="access-marks-asks" data-testid="access-marks-asks">{asks}</span>}
  </>;
  if (!onOpen) return <span className="access-marks">{icons}</span>;
  return <button type="button" className="access-marks access-marks-open" data-testid="access-marks-button" aria-label={accessSummary(marks)}
    onPointerDown={e => e.stopPropagation()}
    onClick={e => { e.stopPropagation(); e.preventDefault(); onOpen(); }}>{icons}</button>;
}
