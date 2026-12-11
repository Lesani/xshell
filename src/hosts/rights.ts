import { invoke } from "@tauri-apps/api/core";
import type { HostId, RightsChange, TerminalRef, TerminalRights } from "./types";

// Agent access (ADR-0023): change one Terminal's rights through its Host's Daemon. `terminal` is
// the holder for every Link change, the requester for grant/decline. The reply is not shown: the
// `terminals` list is the only authority for what a Terminal holds.
//
// Rejects with `{code, message}`: a Daemon error code (snake_case, e.g. `already_held`), or
// `update-needed`, `unknown-host`, `offline`, `busy`, `timeout`, `indeterminate`, `invalid`,
// `remote`.
export const AGENT_CONTROL_CAPABILITY = "agent.control";
// Rights across Hosts (slice 5): a Daemon that takes `inbound-*` changes and `ring.control`.
export const AGENT_PEER_CAPABILITY = "agent.peer";

export type SendRights = (command: string, args: Record<string, unknown>) => Promise<unknown>;

export function changeRights(host: HostId, terminal: string, change: RightsChange, send: SendRights = invoke): Promise<TerminalRights> {
  return send("host_term_rights", { host, terminal, change }) as Promise<TerminalRights>;
}

// ── Across Hosts (slice 5, Lesani/xshell#177; Rust `xshell_hostlink::cross_host`) ──

// The two ends of a Link whose holder and target are on two Hosts (Host ids).
export interface LinkEnds { holderHost: HostId; holder: string; targetHost: HostId; target: string }

export type LinkChange =
  | { op: "add"; answerPrompts?: boolean; request?: string }
  | { op: "set-answer"; answerPrompts: boolean }
  | { op: "remove" };

// `holderError`: the holder's Host missed its part after the target's Host took the change (it
// catches up). `pending`: a removal waits until the target's Host is back.
export interface LinkDone { holderError?: { code: string; message: string }; pending?: boolean }

export type HostControlState = "done" | "pending" | "stale";
export interface HostControl { key: string; host?: HostId; name: string; state: HostControlState }
export interface ControlReport { on: boolean; generation: number; hosts: HostControl[] }

// What waits for Hosts (durable in the Desktop): Control changes not confirmed everywhere (only
// the Hosts not done are listed) and Link removals.
export interface CrossView {
  control: { holder: TerminalRef; on: boolean; hosts: HostControl[] }[];
  removals: { holder: TerminalRef; target: TerminalRef; targetName: string; atMs: number }[];
}
export const NO_CROSS: CrossView = { control: [], removals: [] };
export const CROSS_HOST_EVENT = "cross-host:changed";

// The target's Host first, then the holder's; rejects like `changeRights`, plus `half-linked`
// (the target's Host has the Link, the holder's does not, and it could not be removed).
export function changeLinkAcross(ends: LinkEnds, change: LinkChange, send: SendRights = invoke): Promise<LinkDone> {
  return send("host_link_across", { ends, change }) as Promise<LinkDone>;
}

// Control on the Terminal's Host and on every other Host of the Ring.
export function changeControlAcross(host: HostId, terminal: string, on: boolean, send: SendRights = invoke): Promise<ControlReport> {
  return send("host_control_across", { host, terminal, on }) as Promise<ControlReport>;
}

export function crossHostPending(send: SendRights = invoke): Promise<CrossView> {
  return send("cross_host_pending", {}) as Promise<CrossView>;
}
