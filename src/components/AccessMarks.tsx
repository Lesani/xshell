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
export function AccessIcons({ marks, size = 10 }: { marks: AccessMarks; size?: number }) {
  if (!marks.control && !marks.links) return null;
  return <span className="access-marks">
    {marks.control && <span className="access-mark access-mark-control" data-testid="access-mark-control" title={accessFmt("access.mark.control")} aria-label={accessFmt("access.mark.control")} role="img"><ShieldCheck size={size} /></span>}
    {marks.links > 0 && <span className="access-mark access-mark-links" data-testid="access-mark-links" title={accessFmt("access.mark.links", { n: marks.links })} aria-label={accessFmt("access.mark.links", { n: marks.links })} role="img"><Link2 size={size} /></span>}
  </span>;
}
