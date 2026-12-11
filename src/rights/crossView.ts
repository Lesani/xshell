// What waits for Hosts (slice 5): the Desktop's durable record of Control changes and Link
// removals not yet confirmed everywhere (`cross_host_pending`), and the other Hosts' own reports
// of the dialog Terminal's Control (`host_control_report`: Control that survives shows even on a
// Desktop that never gave it). Fetched again whenever the backend announces a change
// (`cross-host:changed`: after every change across Hosts and each delivery to a Host that came
// back). A failed read is shown, never taken for "nothing owed".

import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { CROSS_HOST_EVENT, controlReport, crossHostPending, NO_CROSS, type CrossView, type RemoteControl, type SendRights } from "../hosts/rights";
import type { HostId } from "../hosts/types";

const messageOf = (e: unknown) => typeof e === "object" && e && typeof (e as { message?: unknown }).message === "string" ? (e as { message: string }).message : String(e);

export function useCrossView(target: { host: HostId; terminal: string } | null, send?: SendRights): CrossView {
  const [view, setView] = useState<CrossView>(NO_CROSS);
  const [remote, setRemote] = useState<RemoteControl[]>([]);
  const host = target?.host, terminal = target?.terminal;
  useEffect(() => {
    if (!host || !terminal) return;
    let live = true;
    const load = () => {
      crossHostPending(send).then(v => { if (live && v) setView(v); }).catch(e => { if (live) setView({ ...NO_CROSS, error: messageOf(e) }); });
      controlReport(host, terminal, send).then(r => { if (live && Array.isArray(r)) setRemote(r); }).catch(() => { if (live) setRemote([]); });
    };
    load();
    let unlisten: (() => void) | undefined;
    listen(CROSS_HOST_EVENT, load).then(u => { if (live) unlisten = u; else u(); }).catch(() => {});
    return () => { live = false; unlisten?.(); };
  }, [host, terminal, send]);
  return host ? { ...view, remote } : NO_CROSS;
}
