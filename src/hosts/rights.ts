import { invoke } from "@tauri-apps/api/core";
import type { HostId, RightsChange, TerminalRights } from "./types";

// Agent access (ADR-0023): change one Terminal's rights through its Host's Daemon. `terminal` is
// the holder for every Link change, the requester for grant/decline. The reply is not shown: the
// `terminals` list is the only authority for what a Terminal holds.
//
// Rejects with `{code, message}`: a Daemon error code (snake_case, e.g. `already_held`), or
// `update-needed`, `unknown-host`, `offline`, `busy`, `timeout`, `indeterminate`, `invalid`,
// `remote`.
export const AGENT_CONTROL_CAPABILITY = "agent.control";

export type SendRights = (command: string, args: Record<string, unknown>) => Promise<unknown>;

export function changeRights(host: HostId, terminal: string, change: RightsChange, send: SendRights = invoke): Promise<TerminalRights> {
  return send("host_term_rights", { host, terminal, change }) as Promise<TerminalRights>;
}
