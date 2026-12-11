// Test fixtures for Agent access: a registry snapshot with Hosts, Terminals and rights.
import type { RegistrySnapshot } from "../hosts/registry";
import type { AvailableHost, HostStatus, TerminalInfo, TerminalRights } from "../hosts/types";
import type { Tab } from "../types";

export const uuid = (n: number) => `${String(n).padStart(8, "0")}-0000-4000-8000-000000000000`;
export const KEY_LOCAL = "a2V5LWxvY2Fs";
export const KEY_REMOTE = "a2V5LXJlbW90ZQ";
export const REMOTE = `r_${"1".repeat(64)}`;

export function hostStatus(host: string, change: Partial<HostStatus> = {}): HostStatus {
  return { host, status: "connected", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0", protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, configGeneration: 1, daemonCapabilities: ["agent.control", "agent.peer", "term.rights.read", "term.control.debt", "term.custom-title"], ...change };
}

export function availableHost(id: string, name: string, daemonKey: string | null, route: AvailableHost["activeRoute"] = "relay"): AvailableHost {
  return { id, aliases: [], name, color: null, daemonKey, routes: [route], activeRoute: route, reachability: { kind: "online" } };
}

export function term(n: number, extra: Partial<TerminalInfo> & { agent?: string; shell?: boolean; name?: string; project?: string; rights?: TerminalRights | null } = {}): TerminalInfo {
  const { agent = "claude", shell, name, project = "/work/p", ...rest } = extra;
  return {
    terminal: uuid(n), spec: { cwd: project, agent, ...(shell ? { shellMode: "raw" } : {}) }, meta: name ? { title: name } : {},
    createdAtMs: 0, pid: 1, exitCode: null, ...rest,
  };
}

export function tabOf(info: TerminalInfo, host?: string, extra: Partial<Tab> = {}): Tab {
  const title = typeof info.meta.title === "string" ? info.meta.title : `T${info.terminal.slice(0, 8)}`;
  return { id: `tab-${info.terminal}`, type: "terminal", title, terminal: info.terminal, host, projectPath: info.spec.cwd, projectName: "p",
    agent: (info.spec.agent ?? "claude") as Tab["agent"], ...(info.spec.shellMode === "raw" ? { shellMode: "raw" as const, shellId: "bash" } : {}), ...extra };
}

export function snapshot(local: TerminalInfo[], remote: TerminalInfo[] | null = null, change: Partial<RegistrySnapshot> = {}): RegistrySnapshot {
  return {
    configs: [],
    available: [availableHost("local", "This computer", KEY_LOCAL, "local"), ...(remote ? [availableHost(REMOTE, "Studio", KEY_REMOTE)] : [])],
    status: { local: hostStatus("local"), ...(remote ? { [REMOTE]: hostStatus(REMOTE) } : {}) },
    live: { local, ...(remote ? { [REMOTE]: remote } : {}) },
    agents: {}, epochs: {}, ...change,
  };
}
