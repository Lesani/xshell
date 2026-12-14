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
// The authoritative read every decision across Hosts is taken on (`term.rights.read`).
export const TERM_RIGHTS_READ_CAPABILITY = "term.rights.read";
// The holder's Host keeps Control across Hosts (the generation and the removals it owes).
export const TERM_CONTROL_DEBT_CAPABILITY = "term.control.debt";

export type SendRights = (command: string, args: Record<string, unknown>) => Promise<unknown>;

export function changeRights(host: HostId, terminal: string, change: RightsChange, send: SendRights = invoke): Promise<TerminalRights> {
  return send("host_term_rights", { host, terminal, change }) as Promise<TerminalRights>;
}

// ── Across Hosts (slice 5, Lesani/xshell#177; Rust `xshell_hostlink::cross_host`) ──

// The two ends of a Link whose holder and target are on two Hosts (Host ids).
export interface LinkEnds { holderHost: HostId; holder: string; targetHost: HostId; target: string }

// `rev`: the holder's slot revision on the target's Host that the person saw (G's `inbound[].rev`
// or tombstone `removed[].rev`); the change is refused (`conflict`) when it moved since.
export type LinkChange =
  | { op: "add"; answerPrompts?: boolean; request?: string; rev?: number }
  | { op: "set-answer"; answerPrompts: boolean; rev?: number }
  | { op: "remove"; rev?: number };

// `holderError`: the holder's Host missed its part after the target's Host took the change (it
// catches up). `pending`: the removal is owed to the target's Host (offline, a lost answer or a
// failed save); until it takes it the Link stays valid.
export interface LinkDone { holderError?: { code: string; message: string }; pending?: boolean }

export type HostControlState = "done" | "pending" | "stale";
// `surviving`: the Control generation the Host still reports after a removal.
export interface HostControl { key: string; host?: HostId; name: string; state: HostControlState; surviving?: number }
export interface ControlReport { on: boolean; generation: number; hosts: HostControl[] }

// What waits for Hosts (durable in the Desktop): Link removals. `error`: the file could not be
// read or saved (or there is none), so what is owed may not be kept. Control across Hosts is kept
// by the holder's Host alone (`held`, `remote`).
export type RemovalState = "pending" | "conflict" | "failed";
export interface RemovalView { holder: TerminalRef; target: TerminalRef; targetName: string; atMs: number; state: RemovalState; error?: string }
export interface CrossView {
  removals: RemovalView[];
  error?: string;
  // Frontend only: the dialog Terminal's Control as its Host keeps it, and the other Hosts' own
  // reports of it.
  held?: HeldView;
  remote?: RemoteControl[];
  // Frontend only: which read of the shared record this is (counts up).
  seq?: number;
}
// What the holder's Host keeps of its Terminal's Control across Hosts: `owed` = the Hosts it still
// owes a removal (whoever turned Control off), until a Desktop delivered it there.
export interface HeldView { on: boolean; generation: number; owed: HostControl[] }
// `held` absent: the holder's Host could not be read.
export interface ControlStatus { held?: HeldView; hosts: RemoteControl[] }
export const NO_CROSS: CrossView = { removals: [] };

// One other Host's own report of a Terminal's Control there, whoever gave it. `generation`
// absent: the Host could not be asked; `null`: it holds no Control there. `blocked`: it will not
// take the generation the holder's Host has in force (it removed that one or a newer one, or the
// holder was closed there).
export interface RemoteControl { key: string; host: HostId; name: string; generation?: number | null; blocked?: boolean }
export const CROSS_HOST_EVENT = "cross-host:changed";

// The target's Host first, then the holder's; rejects like `changeRights`, plus `half-linked`
// (the target's Host has the Link, the holder's does not, and it could not be removed).
export function changeLinkAcross(ends: LinkEnds, change: LinkChange, send: SendRights = invoke): Promise<LinkDone> {
  return send("host_link_across", { ends, change }) as Promise<LinkDone>;
}

// Control on the Terminal's Host and on every other Host of the Ring.
// With `request`, turning it on grants that Control request of the Terminal.
export function changeControlAcross(host: HostId, terminal: string, on: boolean, request?: string, send: SendRights = invoke): Promise<ControlReport> {
  return send("host_control_across", { host, terminal, on, request: request ?? null }) as Promise<ControlReport>;
}

export function controlReport(host: HostId, terminal: string, send: SendRights = invoke): Promise<ControlStatus> {
  return send("host_control_report", { host, terminal }) as Promise<ControlStatus>;
}

export function crossHostPending(send: SendRights = invoke): Promise<CrossView> {
  return send("cross_host_pending", {}) as Promise<CrossView>;
}
