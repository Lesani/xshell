// TS mirror of the Desktop ↔ Remote Host contract (Rust serde camelCase; enum values
// kebab-case). The Rust side lives in src-tauri/crates/hostlink and src-tauri/src/hosts.

import type { BuildId } from "../buildId";

// Saved SSH: h_[a-z0-9]{8}; Ring: r_[0-9a-f]{64}. "local" (`LOCAL_HOST`) names the Local Host on the wire
// only (its Terminals through the Daemon this Desktop runs); it is never configured and never a
// Tab's or Project's `host`.
export type HostId = string;

// Display projection from Manager; never an authorization capability or saved SSH config.
export type RouteKind = "local" | "ssh" | "relay";
export type Reachability = { kind: "unknown" | "online" | "never-connected" }
  | { kind: "closed"; reason: string; at: number | null }
  | { kind: "unreachable"; at: number | null };
export interface AvailableHost {
  id: HostId;
  aliases: HostId[];
  name: string;
  color: string | null;
  daemonKey: string | null; // Rust SignKey's base64 serialization, not a route token
  routes: RouteKind[];
  activeRoute: RouteKind;
  reachability: Reachability;
}
export interface AvailableSnapshot { sequence: number; hosts: AvailableHost[] }

export interface HostConfig {
  id: HostId;
  name: string;
  sshTarget: string;
  color?: string;
  daemonCommand?: string;
  // Per agent id: a command the agent starts under on this host (shell words; the agent and
  // its arguments are appended). Mirrors `HostConfig::launch_prefixes` in hostlink.
  launchPrefixes?: Partial<Record<string, string>>;
}

// A build of the same version is no state of its own (D21): the Host is "connected". An older
// backend process may still send "build-differs"; `normalizeStatus` reads it as "connected".
export type HostStatusKind = "reconnecting" | "connected" | "upgrade-pending" | "offline" | "incompatible";

export type HostErrorHint =
  | "host-key"
  | "permission-denied"
  | "unresolved"
  | "unreachable"
  | "ssh-missing"
  | "unsupported-platform"
  | "binary-unavailable"
  | "daemon-command-failed"
  // The Host's xshell is closed, and its terminals run only while it is open.
  | "xshell-not-running"
  | "update-failed";

export interface HostStatus {
  host: HostId;
  status: HostStatusKind;
  phase: "probing" | "installing" | "upgrading" | "preparing" | null;
  lastError: string | null;
  errorHint: HostErrorHint | null;
  daemonVersion: string | null;
  desktopVersion: string;
  protocol: number | null;
  os: "linux" | "macos" | "windows" | null;
  linkGeneration?: number;
  updateAction?: "update" | null;
  // The version the offered update leads to, and who supplies it: "release" = the Host
  // downloads the latest release itself, "desktop" = this Desktop sends its own build (only the
  // Local Host and saved SSH routes with an older version). Absent when nothing is offered;
  // an older Rust side sends neither (read as "desktop").
  updateVersion?: string | null;
  updateSource?: "release" | "desktop" | null;
  // The version the running (or last) update actually resolved to: the offered one at the
  // start, then what the Host installed or this Desktop sent (a dev offer can resolve to the
  // stable release). Absent from an older Rust side.
  updateResolvedVersion?: string | null;
  // The xshell app installed on that machine (absent from an older backend, or when the
  // machine has none), and whether the offered update also replaces it. `updateVersion` is
  // the version the machine will be on afterwards.
  installedDesktopVersion?: string | null;
  updateIncludesDesktop?: boolean;
  updateUnavailable?: "windows-owner" | "desktop-owned" | null;
  // "ring-update-unsupported": a Ring Host whose xshell cannot take an update over the Ring
  // (no `daemon.stage`, or no common protocol); it is updated with the install command there.
  routeUpdateUnavailable?: "ring-update-unsupported" | "identity-bound-alias" | null;
  arch: string | null;
  incompatibleReason: "daemon-older" | "daemon-newer" | null;
  nextRetryAt: number | null; // ms epoch
  sinceMs: number; // when this status began
  // Amendment 20: bumped when `hosts_configure` replaces this host's connection. Mounted
  // remote Tabs re-run their attach once usable when it changes. Optional so a Rust side
  // that does not send it yet is still accepted.
  configGeneration?: number;
  // The connected Daemon's hello capabilities; empty while not connected. Optional so an
  // older Rust side is still accepted.
  daemonCapabilities?: string[];
  // The Daemon's and this Desktop's builds (#49); null when unknown. Optional so an older
  // Rust side is still accepted.
  daemonBuild?: BuildId | null;
  desktopBuild?: BuildId | null;
}

export interface LaunchSpec {
  agent?: string | null;
  sessionId?: string | null;
  cwd: string;
  shellMode?: string | null;
  shellCommand?: string | null;
  shellId?: string | null;
  fullscreenRendering?: boolean | null;
  forceSyncOutput?: boolean | null;
  skipPermissions?: boolean | null;
  // Startup Parameters (#141): the texts as the user typed them, trimmed. Absent or empty
  // means none. The Daemon splits them into argv words.
  startupParameters?: string[] | null;
}

// What an agent Terminal is doing, as its agent's hooks report it (Rust `AgentStatus`).
export type AgentStatus = "working" | "needs-you" | "finished" | "ended";

export interface CompletionAttention {
  completionId: string;
  inputHandled: boolean;
}

export interface TerminalInfo {
  terminal: string;
  spec: LaunchSpec;
  meta: Record<string, unknown>;
  createdAtMs: number;
  pid: number | null;
  exitCode: number | null;
  // Absent for shells, hookless agents, before the first report, and from Daemons without
  // the `agent.status` capability. A newer Daemon may send values this side does not know.
  agentStatus?: AgentStatus | null;
  // Unix ms (the Daemon's clock) of the last Agent Status change. Absent with agentStatus
  // and from older Daemons.
  statusAtMs?: number | null;
  completionAttention?: CompletionAttention | null;
  // The newest text message of the agent's session (capability `agent.last-line`).
  lastLine?: LastLine | null;
  // The Terminal's Links, Control and pending requests (capability `agent.control`, ADR-0023).
  // Absent when it holds nothing.
  rights?: TerminalRights | null;
}

// ── Agent access (ADR-0023; Rust `xshell_protocol::agent_control`) ──

// A Terminal as a Daemon names it in rights: `host` (a Ring device sign key) is absent when the
// Terminal is on that Daemon's own Host. Always relative to the Daemon that sent or receives it.
export interface TerminalRef {
  host?: string;
  terminal: string;
}

// Who gave a right.
export type Grantor = { kind: "desktop" } | { kind: "mobile" } | { kind: "user" } | { kind: "terminal"; terminal: TerminalRef };

// A Link this Terminal holds (shown on the holder; the target's record authorizes).
export interface RightsLink {
  target: TerminalRef;
  answerPrompts: boolean;
  by: Grantor;
  atMs: number;
}

// A Link to this Terminal: who may use it.
export interface InboundLink {
  holder: TerminalRef;
  answerPrompts: boolean;
  by: Grantor;
  atMs: number;
  // A holder on another Host (slice 5): the revision of its slot, which every write across Hosts
  // names; the Control generation it was given under by a Terminal.
  rev?: number;
  write?: string;
  control?: number;
}

// The tombstone of an inbound Link from another Host (keeps the slot's revision).
export interface RemovedLink {
  holder: TerminalRef;
  rev: number;
  write?: string;
}

export type RequestedRight =
  | { kind: "link"; target?: TerminalRef; targetHint?: string; answerPrompts?: boolean }
  | { kind: "control" }
  // An agent with Control asks to remove a device from the Ring. Only a person may approve it,
  // once, before `expiresAtMs` (10 minutes after asking). `removal` identifies the removal.
  | { kind: "ring-remove"; member: RingRemoveMember; enrollment: string; ring: string; expiresAtMs: number; removal: string };

// The device a `ring-remove` request names, as the Ring Roster had it when the agent asked.
// `role`: "desktop" | "daemon" | "mobile"; `kind`: "computer" | "daemon" | "mobile".
export interface RingRemoveMember { key: string; name: string; role: string; kind: string }

// A pending request of this Terminal, waiting for a person to grant or decline it.
export interface RightRequest {
  id: string;
  right: RequestedRight;
  reason?: string;
  atMs: number;
}

// A request of this Terminal that has ended, kept for the agent to read (at most 8, for 24 h).
export interface AnsweredRequest {
  id: string;
  right: RequestedRight;
  state: "given" | "declined" | "expired";
  atMs: number;
  answeredAtMs: number;
  // What came of a given request carried out afterwards (a Ring removal); absent while it runs.
  outcome?: AnsweredOutcome;
}

export interface AnsweredOutcome {
  state: "removed" | "failed" | "uncertain";
  code?: string;
}

export interface TerminalRights {
  links?: RightsLink[];
  inbound?: InboundLink[];
  control?: boolean;
  requests?: RightRequest[];
  answered?: AnsweredRequest[];
  removed?: RemovedLink[];
}

// A Desktop's change of a Terminal's rights (`host_term_rights`, sent as `term.rights`). Link
// changes go to the holder. `grant.answerPrompts` is the person's choice and replaces what the
// request asked.
export type RightsChange =
  | { op: "link-add"; target: TerminalRef; answerPrompts?: boolean }
  | { op: "link-set-answer"; target: TerminalRef; answerPrompts: boolean }
  | { op: "link-remove"; target: TerminalRef }
  | { op: "control"; on: boolean }
  | { op: "grant"; request: string; target?: TerminalRef; answerPrompts?: boolean }
  | { op: "decline"; request: string }
  // On the holder's Host (slice 5, E10): a request given with a Link across Hosts.
  | { op: "grant-given"; request: string; target?: TerminalRef };

// Who wrote a Terminal's last line (Rust `Speaker`) and the line itself, whitespace collapsed.
export interface LastLine {
  from: "user" | "agent";
  text: string;
}

export interface HostSnapshot {
  status: HostStatus;
  terminals: TerminalInfo[] | null; // null = never connected this run
}

// "indeterminate": an open may have started, or a custom-name save was installed but
// its durability could not be confirmed. Reconcile observations; never replay intent automatically.
export type HostErrorCode = "unknown-host" | "offline" | "incompatible" | "timeout" | "remote" | "busy" | "invalid" | "indeterminate";

export interface HostError {
  code: HostErrorCode;
  message: string;
}

// `host_term_open`'s answer. `terminal` is the Terminal that runs the spec: the requested one,
// or (`existed`) the one that already ran its agent session (capability `term.open-existing`,
// asked for with `adopt`). An older Daemon answers only `pid`.
export interface OpenResult {
  pid: number | null;
  terminal?: string | null;
  existed?: boolean;
  // Opened and listed, but the Daemon could not confirm the save durable (#141 A13). Not a
  // failure: the Desktop only logs it.
  saveUncertain?: boolean;
}

// The Daemon's refusals of a `term.open` whose agent session another Terminal runs
// (`xshell_protocol::msg::SESSION_OPEN` / `SESSION_CLOSING`). Nothing was started. The first
// may end with `": <uuid>"`, the Terminal that runs it.
export const SESSION_OPEN = "session is open in another terminal";
export const SESSION_CLOSING = "session is still closing; try again";

export interface HostTestResult {
  ok: boolean;
  os: string | null;
  arch: string | null;
  triple: string | null;
  installedVersion: string | null;
  error: string | null;
  errorHint: HostErrorHint | null;
}

// Payload of the `hosts:terminals` event.
export interface HostTerminalsEvent {
  host: HostId;
  list: TerminalInfo[];
}

// Amendment 8: a remote Terminal's exit carries a watermark — the number of bytes the
// attachment delivered on its data channel before the exit. The local `spawn_terminal`
// exit channel still sends a bare number.
export interface RemoteExit {
  code: number;
  bytes: number;
}

// The size channel's payload (#128): the Terminal's PTY size plus the bytes delivered on the
// data channel before it.
export interface RemoteSize {
  cols: number;
  rows: number;
  bytes: number;
}

// Meta keys the Desktop writes on a Terminal (opaque to the Daemon).
export interface TerminalMeta {
  title?: string;
  projectName?: string;
  createdAt?: number;
}

export function isHostError(e: unknown): e is HostError {
  return typeof e === "object" && e !== null && typeof (e as HostError).code === "string" && typeof (e as HostError).message === "string";
}
