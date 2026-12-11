// What waits for Hosts (slice 5): the Desktop's durable record of Control changes and Link
// removals not yet confirmed everywhere (`cross_host_pending`), fetched again whenever the
// backend announces a change (`cross-host:changed`: after every change across Hosts and each
// delivery to a Host that came back).

import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { CROSS_HOST_EVENT, crossHostPending, NO_CROSS, type CrossView, type SendRights } from "../hosts/rights";

export function useCrossView(active: boolean, send?: SendRights): CrossView {
  const [view, setView] = useState<CrossView>(NO_CROSS);
  useEffect(() => {
    if (!active) return;
    let live = true;
    const load = () => { crossHostPending(send).then(v => { if (live && v) setView(v); }).catch(() => {}); };
    load();
    let unlisten: (() => void) | undefined;
    listen(CROSS_HOST_EVENT, load).then(u => { if (live) unlisten = u; else u(); }).catch(() => {});
    return () => { live = false; unlisten?.(); };
  }, [active, send]);
  return active ? view : NO_CROSS;
}
