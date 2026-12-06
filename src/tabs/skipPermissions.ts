import type { Tab } from "../types";
import { AGENTS } from "../agents";
import { fmt } from "../hosts/strings";
import { isUsableStatus } from "../hosts/registry";
import { daemonHost } from "../hosts/localHost";
import type { HostStatus, TerminalInfo } from "../hosts/types";

// Whether a Tab offers "skip permissions" and in what state. Pure: TerminalTab renders the
// result, tests cover every branch.

// The hello capability of Daemons that can restart a Terminal in place.
export const RELAUNCH_CAPABILITY = "term.relaunch";

export type SkipPermsState =
  | { kind: "hidden" }
  | { kind: "disabled"; reason: string }
  | { kind: "available"; on: boolean };

// What decides whether a Tab's agent can be relaunched now. Shared by the skip-permissions
// button and the Startup Parameters button (#141).
export interface RelaunchContext {
  // Daemon Tabs (Remote, and Local ones on "local"): the Host's live `terminals` list and
  // status. Ignored for in-process Tabs.
  live: TerminalInfo[] | null | undefined;
  status: HostStatus | undefined;
  hostName: string;
  // A Local Tab's process has ended (remote Tabs read it from the list).
  localEnded: boolean;
  // A relaunch of this Tab is in flight.
  busy: boolean;
}
export type SkipPermsContext = RelaunchContext;

// Whether the flag is on. A remote Tab reads it from the Daemon's spec (ADR-0001), never
// from its own copy.
export function skipPermsOn(tab: Tab, live: TerminalInfo[] | null | undefined): boolean {
  if (!daemonHost(tab)) return !!tab.skipPermissions;
  return !!live?.find(i => i.terminal === tab.terminal)?.spec.skipPermissions;
}

// Why the Tab's agent cannot be relaunched now, or null when it can. In order: a Daemon Tab
// whose Host is not usable or does not list the Terminal, a Relaunch in flight, an ended
// process (unless `endedOk`: the Daemon starts an ended agent Terminal again, #141 A1), no
// session to resume. Raw shells and agent kinds are the caller's rules.
export function relaunchBlocked(tab: Tab, c: RelaunchContext, opts: { endedOk?: boolean } = {}): string | null {
  let sessionId = tab.sessionId;
  let ended = c.localEnded;
  if (daemonHost(tab)) {
    if (!isUsableStatus(c.status)) return fmt("tab.skipPerms.disabled.hostUnavailable", { host: c.hostName });
    const entry = c.live?.find(i => i.terminal === tab.terminal);
    if (!entry) return fmt("tab.skipPerms.disabled.hostUnavailable", { host: c.hostName });
    sessionId = entry.spec.sessionId ?? undefined;
    ended = entry.exitCode != null;
  }
  if (c.busy) return fmt("tab.skipPerms.button.busy");
  if (ended && !opts.endedOk) return fmt("tab.skipPerms.disabled.ended");
  if (!sessionId) return fmt("tab.skipPerms.disabled.noSession");
  return null;
}

export function skipPermsState(tab: Tab, c: SkipPermsContext): SkipPermsState {
  if ((tab.shellMode || "claude") === "raw") return { kind: "hidden" };
  if (!AGENTS[tab.agent || "claude"].bypassFlag) return { kind: "hidden" };
  // A Daemon that cannot restart Terminals never gets the request.
  if (daemonHost(tab) && isUsableStatus(c.status) && !c.status?.daemonCapabilities?.includes(RELAUNCH_CAPABILITY)) return { kind: "hidden" };
  const reason = relaunchBlocked(tab, c);
  if (reason) return { kind: "disabled", reason };
  return { kind: "available", on: skipPermsOn(tab, c.live) };
}
