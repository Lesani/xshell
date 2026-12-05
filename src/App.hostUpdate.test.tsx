// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { load } from "@tauri-apps/plugin-store";
import App from "./App";
import { registry } from "./hosts/registry";
import { cache } from "./hosts/cache";
import { hostUpdates } from "./hosts/hostUpdate";
import { keyOf } from "./hosts/projectKey";
import type { ProjectInfo, Tab } from "./types";
import type { HostConfig, HostSnapshot, HostStatus, TerminalInfo } from "./hosts/types";

// Keep App, navigation components, Host registry, the Update Notice and Action real.
// Only the native boundary and xterm/PTY rendering are replaced.
vi.mock("@tauri-apps/api/core", async importOriginal => ({
  ...await importOriginal<typeof import("@tauri-apps/api/core")>(),
  invoke: vi.fn(),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ setAlwaysOnTop: async () => {} }),
}));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.5.0" }));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: async () => null }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: vi.fn() }));
vi.mock("./components/TerminalTab", () => ({
  TerminalTab: () => null,
  DARK_TERM_BG: "#1c1c1b",
  LIGHT_TERM_BG: "#faf9f5",
}));

const hostA: HostConfig = { id: "h_aaaaaaaa", name: "Project A Host", sshTarget: "fixture-a" };
const hostB: HostConfig = { id: "h_bbbbbbbb", name: "Project B Host", sshTarget: "fixture-b" };
const projectA: ProjectInfo = { name: "ProjectA", path: "/projects/a", encoded_name: "-projects-a", session_count: 0, last_active: "", host: hostA.id };
const projectB: ProjectInfo = { name: "ProjectB", path: "/projects/b", encoded_name: "-projects-b", session_count: 0, last_active: "", host: hostB.id };
const localProject: ProjectInfo = { name: "LocalProject", path: "/projects/local", encoded_name: "-projects-local", session_count: 0, last_active: "" };
const localTab: Tab = { id: "local-tab", type: "terminal", title: "Local Terminal", sessionId: "local-session", projectPath: localProject.path, projectName: localProject.name };
const eligibleStatus = (host: string): HostStatus => ({
  host, status: "build-differs", phase: null, lastError: null, errorHint: null,
  daemonVersion: "1.5.0", desktopVersion: "1.5.0", protocol: 1,
  os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 1,
  configGeneration: 2, linkGeneration: 3, updateAction: "replace", updateUnavailable: null,
  daemonBuild: { commit: "3b9c9a89c10e", dirty: null, time: 1 },
  desktopBuild: { commit: "7ab4537a9baf", dirty: null, time: 2 },
});
const terminal = (project: ProjectInfo, id: string): TerminalInfo => ({
  terminal: id, spec: { agent: "claude", cwd: project.path, sessionId: `${id}-session` },
  meta: { title: `${project.name} Terminal`, projectName: project.name },
  createdAtMs: 1, pid: 100, exitCode: null,
});

let root: Root | undefined;
let container: HTMLDivElement;
afterEach(async () => {
  await act(async () => { root?.unmount(); });
  root = undefined;
  container?.remove();
  registry._dispose();
  cache._reset();
  hostUpdates.cancel();
  vi.unstubAllGlobals();
});

async function click(selector: string) {
  const element = container.querySelector<HTMLElement>(selector);
  expect(element, `navigation target ${selector}`).not.toBeNull();
  await act(async () => { element!.click(); });
}
const notice = () => container.querySelector("[data-update-notices] [data-hosts-notice]");
const rows = () => [...notice()?.querySelectorAll("[data-update-row]") ?? []];
const rowOf = (host: HostConfig) => container.querySelector(`[data-update-notices] [data-update-row="${host.id}"]`);
// The notice's machines in order, by name.
const order = () => rows().map(r => [hostA, hostB].find(h => r.getAttribute("data-update-row") === h.id)?.name);
function expectOffer(host: HostConfig) {
  const row = rowOf(host);
  expect.soft(row?.textContent ?? "", `${host.name} row in the Update Notice`).toContain(host.name);
  expect.soft(row?.querySelector("[data-update-action]")?.textContent ?? "", `${host.name} replacement action`).toBe("Use this Desktop’s build");
}
it("shows one Update Notice for every eligible Remote Host on Home, Settings and every Tab, in configured order, without Desktop-owned machines", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // The updater's optional changelog fetch must not use the network.
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, json: async () => [] })));
  const settings = new Map<string, unknown>([
    ["hosts", [hostA, hostB]],
    ["project_paths", [keyOf(projectA), keyOf(projectB), keyOf(localProject)]],
    ["open_tabs", [localTab]],
    ["rate_limit_in_sidebar", false],
    ["rate_limit_in_sidebar_codex", false],
    ["context_tree_enabled", false],
  ]);
  const stores = new Map<string, Map<string, unknown>>([["settings.json", settings]]);
  vi.mocked(load).mockImplementation(async file => {
    const data = stores.get(file) ?? new Map<string, unknown>();
    stores.set(file, data);
    return {
      get: async (key: string) => data.get(key) ?? null,
      set: async (key: string, value: unknown) => { data.set(key, value); },
      save: async () => {},
    } as unknown as Awaited<ReturnType<typeof load>>;
  });
  const snapshots: HostSnapshot[] = [
    { status: eligibleStatus(hostA.id), terminals: [terminal(projectA, "terminal-a")] },
    { status: eligibleStatus(hostB.id), terminals: [terminal(projectB, "terminal-b")] },
  ];
  const unexpectedNativeCalls: unknown[] = [];
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    const a = args as Record<string, unknown> | undefined;
    const host = command === "host_call" ? a?.host : undefined;
    const method = command === "host_call" ? a?.method : command;
    switch (method) {
      case "local_host_info": return { mode: "in-process", reason: null };
      // The Ring start view and the quit prompt: no Ring status here (no setup screen).
      case "ring_status": case "ring_join_overview": case "local_quit_prompt_ready": return null;
      // Settings → Hosts mounts the Ring section (#87).
      case "ring_status": case "ring_join_overview": return null;
      case "hosts_available": return { sequence: 0, hosts: [] };
      case "hosts_configure": return;
      case "hosts_status": return snapshots;
      case "app_build": return { version: "1.5.0", build: eligibleStatus(hostA.id).desktopBuild };
      case "app_updates_enabled": return true;
      case "list_claude_projects": return [host === hostA.id ? projectA : host === hostB.id ? projectB : localProject];
      case "list_pi_projects":
      case "get_all_recent_sessions":
      case "get_sessions":
      case "open_copies_pending": return [];
      case "get_global_rate_limits": return { five_hour_pct: null, seven_day_pct: null, five_hour_resets_at: null, seven_day_resets_at: null };
      case "get_codex_usage": return { present: false, primary: null, secondary: null, plan_type: null, rate_limits_updated_iso: null, daily_sessions: [] };
      case "detect_agent_binary": return { installed: false };
      case "probe_statusline_setup": return { stats_dir_present: false, stats_session_count: 0 };
      default:
        unexpectedNativeCalls.push(method);
        throw new Error(`Unexpected native call in App notice fixture: ${String(method)}`);
    }
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => { root!.render(<App />); });
  expect(container.querySelector(".app-loading-overlay")).toBeNull();
  expect(registry.getStatus(hostA.id)?.updateAction).toBe("replace");
  expect(registry.getStatus(hostB.id)?.updateAction).toBe("replace");

  // Global Home: no Host context, yet every eligible Remote Host is counted. Collapsed first.
  expect(container.querySelector(".host-update-banner")).toBeNull();
  expect(notice()?.querySelector("[data-hosts-notice-count]")?.textContent).toBe("2 machines have an update");
  expect(notice()?.querySelector("[data-update-all]")?.textContent).toBe("Update all (2)");
  expect(rows()).toEqual([]);
  const fold = notice()!.querySelector<HTMLButtonElement>("[data-update-fold]")!;
  expect(fold.getAttribute("aria-expanded")).toBe("false");
  // Nothing in the notice took focus.
  expect(notice()!.contains(document.activeElement)).toBe(false);
  await click("[data-update-notices] [data-update-fold]");
  expect(order()).toEqual([hostA.name, hostB.name]);
  expectOffer(hostA);
  expectOffer(hostB);
  await click(`[data-drop-path='${keyOf(projectA)}']`);
  expect(container.querySelector(".project-detail-main .sessions-view-title")?.textContent).toContain(projectA.name);
  expect(order()).toEqual([hostA.name, hostB.name]);

  // A real restored Local Tab: both machines stay offered, the fold state is kept.
  await click('[data-drag-id="local-tab"]');
  expect(container.querySelector('[data-drag-id="local-tab"].active')).not.toBeNull();
  expect(order()).toEqual([hostA.name, hostB.name]);
  expect(container.querySelector("[data-local-switching]")).toBeNull();

  // A Terminal of either machine changes nothing: no focus ordering any more.
  await click('[data-drag-id="remote-terminal-a"]');
  expect(order()).toEqual([hostA.name, hostB.name]);
  await click('[data-drag-id="remote-terminal-b"]');
  expect(order()).toEqual([hostA.name, hostB.name]);
  await click(`[data-drop-path='${keyOf(projectB)}']`);
  expect(order()).toEqual([hostA.name, hostB.name]);

  // Settings shows the notice too.
  await click('[aria-label="Settings"]');
  expect(container.querySelector(".tb-settings-btn.active")).not.toBeNull();
  expect(order()).toEqual([hostA.name, hostB.name]);

  await click(".ds-home");
  expect(order()).toEqual([hostA.name, hostB.name]);

  // A Desktop-owned machine has no Update button: it leaves the notice (the other remains,
  // now in the single form) and never opens a confirmation.
  for (const status of ["build-differs", "incompatible", "reconnecting"] as const) {
    await act(async () => { registry.applyStatus({ ...eligibleStatus(hostA.id), status, updateUnavailable: "desktop-owned" }); });
    expect(rowOf(hostA)).toBeNull();
    expect(order()).toEqual([hostB.name]);
    expect(notice()?.querySelector("[data-update-fold]")).toBeNull();
    expect(notice()?.querySelector("[data-update-all]")).toBeNull();
    expectOffer(hostB);
    expect(notice()?.textContent).not.toContain("Windows");
    hostUpdates.ask(hostA, registry.getStatus(hostA.id)!);
    expect(hostUpdates.getSnapshot().confirmation).toBeNull();
  }
  // Also with an error: the notice stays silent about it; Settings keeps the guidance.
  const legacyRefusal = "xshell on this machine runs these terminals; update xshell there instead";
  await act(async () => { registry.applyStatus({ ...eligibleStatus(hostA.id), updateUnavailable: "desktop-owned", errorHint: "update-failed", lastError: legacyRefusal }); });
  expect(rowOf(hostA)).toBeNull();
  expect(container.querySelector("[data-update-notices]")?.textContent).not.toContain(legacyRefusal);
  await click('[aria-label="Settings"]');
  const hostsTab = [...container.querySelectorAll<HTMLElement>(".settings-nav-item")].find(b => b.textContent === "Hosts");
  expect(hostsTab).toBeDefined();
  await act(async () => { hostsTab!.click(); });
  const row = [...container.querySelectorAll(".host-row")].find(r => r.textContent?.includes(hostA.name));
  expect.soft(row?.textContent).toContain(`Update xshell on ${hostA.name}. xshell there manages terminals, so this update must be made on that machine.`);
  expect.soft(row?.textContent).toContain("reconnected after the update");
  expect.soft(row?.textContent).not.toContain(legacyRefusal);
  expect.soft(row?.querySelector(".host-update-action button")).toBeNull();
  await click(".ds-home");
  // A current machine stays out; the other stays.
  const matching = eligibleStatus(hostA.id);
  await act(async () => {
    registry.applyStatus({ ...matching, status: "connected", updateAction: null, daemonBuild: matching.desktopBuild });
  });
  expect(order()).toEqual([hostB.name]);
  // Healthy is "nothing offered", not "this Desktop's version": a release Host is current.
  await act(async () => {
    registry.applyStatus({ ...matching, status: "connected", updateAction: null, daemonVersion: "1.6.0", daemonBuild: null });
  });
  expect(order()).toEqual([hostB.name]);

  // A Host whose config is removed leaves the notice.
  await act(async () => {
    registry.applyStatus(eligibleStatus(hostA.id));
  });
  expect(order()).toEqual([hostA.name, hostB.name]);
  await act(async () => { await registry.configure([hostB]); });
  expect(registry.config(hostA.id)).toBeUndefined();
  expect(order()).toEqual([hostB.name]);
  expect(notice()?.textContent).not.toContain(hostA.name);
  // Nothing offered anywhere: no notice at all.
  await act(async () => {
    registry.applyStatus({ ...eligibleStatus(hostB.id), status: "connected", updateAction: null, daemonBuild: matching.desktopBuild });
  });
  expect(container.querySelector("[data-update-notices]")).toBeNull();
  // No replacement is invoked by navigation or rendering an eligible action.
  expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "host_upgrade")).toBe(false);
  expect(vi.mocked(invoke).mock.calls.some(([command, args]) => command === "host_call" && /prepare|upgrade|update/.test(String((args as { method?: string })?.method)))).toBe(false);
  expect(unexpectedNativeCalls).toEqual([]);
});
