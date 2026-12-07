// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { load } from "@tauri-apps/plugin-store";
import type { HostConfig, HostStatus, TerminalInfo } from "./hosts/types";
import type { RightPanel, RightPanels } from "./tabs/rightPanel";

const xterms = vi.hoisted(() => [] as { dispose: ReturnType<typeof vi.fn> }[]);
vi.mock("@tauri-apps/api/core", async original => ({ ...await original<typeof import("@tauri-apps/api/core")>(), invoke: vi.fn(), Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ setAlwaysOnTop: async () => {} }) }));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.5.0" }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: vi.fn() }));
vi.mock("./lib/fonts", () => ({ detectMonoFontFamily: () => "monospace", ensureMonoFontsLoaded: async () => {} }));
vi.mock("@xterm/xterm", () => ({ Terminal: class {
  options = {}; unicode = { activeVersion: "" }; parser = { registerOscHandler: vi.fn() };
  cols = 80; rows = 24; dispose = vi.fn();
  constructor() { xterms.push(this); }
  open() {} loadAddon() {} focus() {} write() {} attachCustomKeyEventHandler() {} attachCustomWheelEventHandler() {}
} }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { fit() {} } }));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: class {} }));
vi.mock("@xterm/addon-unicode11", () => ({ Unicode11Addon: class {} }));


// xshell#124: the Tab bar's order is this Desktop's own and survives a restart.
const host: HostConfig = { id: "h_aaaaaaaa", name: "Fixture Host", sshTarget: "fixture" };
const terminal = (id: string, createdAtMs: number): TerminalInfo => ({ terminal: id, spec: { agent: "claude", cwd: "/projects/same", sessionId: `${id}-session`, shellMode: "claude" }, meta: { title: id, projectName: "Same" }, createdAtMs, pid: 100, exitCode: null } as unknown as TerminalInfo);
const status = (h: string): HostStatus => ({ host: h, status: "offline", phase: null, lastError: null, errorHint: null, daemonVersion: "1.5.0", desktopVersion: "1.5.0", protocol: 1 } as unknown as HostStatus);
let root: Root | undefined, container: HTMLDivElement;
let registry: typeof import("./hosts/registry").registry;
let cache: typeof import("./hosts/cache").cache;
let settings: Map<string, unknown>;
let orderWrites: unknown[];

beforeEach(() => {
  vi.resetModules();
  xterms.length = 0; orderWrites = [];
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, json: async () => [] })));
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
  Element.prototype.scrollIntoView = vi.fn();
  document.elementFromPoint = vi.fn(); document.elementsFromPoint = vi.fn();
});
afterEach(async () => {
  await act(async () => { root?.unmount(); }); root = undefined;
  registry?._dispose(); cache?._reset(); container?.remove();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

async function setup(order: unknown, ids: string[], local: unknown = { mode: "in-process", reason: null }) {
  ({ registry } = await import("./hosts/registry"));
  const cacheModule = await import("./hosts/cache"); cache = cacheModule.cache;
  const cached = cacheModule.putTerminals(cacheModule.emptyCache(), host.id, ids.map((id, i) => terminal(id, i + 1)), 1);
  settings = new Map<string, unknown>([
    ["hosts", [host]], ["open_tabs", []], ["file_explorer_on_start", false], ["webgl_rendering_enabled", false], ["rate_limit_in_sidebar", false],
    ["rate_limit_in_sidebar_codex", false], ["context_tree_enabled", false], ["terminal_header_stats", false],
  ]);
  if (order !== undefined) settings.set("tab_order", order);
  const stores = new Map([["settings.json", settings], ["hosts-cache.json", new Map<string, unknown>([["cache", cached]])]]);
  vi.mocked(load).mockImplementation(async file => {
    const data = stores.get(file) ?? new Map<string, unknown>(); stores.set(file, data);
    return { get: async (key: string) => data.get(key) ?? null, set: async (key: string, value: unknown) => { if (key === "tab_order") orderWrites.push(value); data.set(key, value); }, save: async () => {} } as unknown as Awaited<ReturnType<typeof load>>;
  });
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    const a = args as Record<string, unknown> | undefined;
    const method = command === "host_call" ? a?.method : command;
    switch (method) {
      case "local_host_info": return local;
      case "ring_status": case "ring_join_overview": case "local_quit_prompt_ready": return null;
      case "hosts_available": return { sequence: 0, hosts: [] };
      case "hosts_status": return [{ status: status(host.id), terminals: null }];
      case "list_claude_projects": case "list_pi_projects": case "get_all_recent_sessions": case "get_sessions": case "open_copies_pending": case "get_git_log": case "list_dir": case "list_project_session_ids": return [];
      case "get_global_rate_limits": return { five_hour_pct: null, seven_day_pct: null, five_hour_resets_at: null, seven_day_resets_at: null };
      case "get_codex_usage": return { present: false, primary: null, secondary: null, daily_sessions: [] };
      case "detect_agent_binary": return { installed: false };
      case "get_git_status": return { is_repo: true, branch: "main", files: [], ahead: 0, behind: 0 };
      case "probe_statusline_setup": return { stats_dir_present: false, stats_session_count: 0 };
      case "app_build": return { version: "1.5.0", build: { commit: null, dirty: null, time: null } };
      case "desktop_update_state": return null; // no Desktop update on offer (as on an older backend)
      default: return null;
    }
  });
}
async function mount() {
  const { default: App } = await import("./App");
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  await act(async () => { root!.render(<App />); });
  await act(async () => { await new Promise(r => setTimeout(r, 20)); });
}
const shown = () => [...container.querySelectorAll<HTMLElement>('[data-drag-id^="remote-"]')].map(e => e.getAttribute("data-drag-id")!.replace("remote-", ""));

// The first import of App transforms its whole module graph, seconds under load. A static
// import does that while the file is collected; this file imports App afresh in each test,
// so it is done here, and the test timeout bounds only the test.
beforeAll(async () => { await import("./App"); }, 60_000);

it("restores the Tabs in the saved order, not in creation order", async () => {
  await setup(["remote-c", "remote-gone", "remote-a", "remote-b"], ["a", "b", "c", "d"]);
  await mount();
  // d is not in the saved order (opened elsewhere since): it comes last.
  expect(shown()).toEqual(["c", "a", "b", "d"]);
  expect(settings.get("tab_order")).toEqual(["c", "gone", "a", "b", "d"].map(id => `remote-${id}`));
  // A restart on what was saved gives the same order and writes nothing. The first run's
  // modules go with it: left alone, their debounced cache write fires later (late under load,
  // in the next test) through the mocked store and puts this test's "d" into that test's cache.
  await act(async () => { root!.unmount(); }); root = undefined; container.remove();
  registry._dispose(); cache._reset();
  orderWrites = [];
  vi.resetModules();
  ({ registry } = await import("./hosts/registry")); cache = (await import("./hosts/cache")).cache;
  await mount();
  expect(shown()).toEqual(["c", "a", "b", "d"]);
  expect(orderWrites).toEqual([]);
});

it("without a saved order the Tabs come in creation order, and that order is saved", async () => {
  await setup(undefined, ["a", "b", "c"]);
  await mount();
  expect(shown()).toEqual(["a", "b", "c"]);
  expect(settings.get("tab_order")).toEqual(["remote-a", "remote-b", "remote-c"]);
});

it("a start that failed leaves the saved order alone", async () => {
  await setup(["remote-b", "remote-a"], ["a", "b"], { mode: "failed", reason: "no Daemon" });
  await mount();
  expect(shown()).toEqual([]);
  expect(orderWrites).toEqual([]);
  expect(settings.get("tab_order")).toEqual(["remote-b", "remote-a"]);
});
