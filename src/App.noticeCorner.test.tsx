// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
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

const host: HostConfig = { id: "h_aaaaaaaa", name: "Fixture Host", sshTarget: "fixture" };
const otherHost: HostConfig = { id: "h_bbbbbbbb", name: "Other Host", sshTarget: "fixture-other" };
const terminal = (id: string): TerminalInfo => ({ terminal: id, spec: { agent: "claude", cwd: "/projects/same", sessionId: `${id}-session`, shellMode: "claude" }, meta: { title: id, projectName: "Same" }, createdAtMs: 1, pid: 100, exitCode: null });
const panelKey = (id: string, h = host.id) => JSON.stringify(["daemon", h, id]);
const status = (h: string, state: "connected" | "offline" = "connected"): HostStatus => ({ host: h, status: state, phase: null, lastError: null, errorHint: null, daemonVersion: "1.5.0", desktopVersion: "1.5.0", protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 1, configGeneration: 1 });
let root: Root | undefined, container: HTMLDivElement;
let registry: typeof import("./hosts/registry").registry;
let cache: typeof import("./hosts/cache").cache;
let settings: Map<string, unknown>;
let stores: Map<string, Map<string, unknown>>;
let unexpected: unknown[];
let panelWrites: number;
// The title-sync poll answers with a renamed session for every Terminal: same session id, new title.
const sessionsFor = (_: unknown) => ["files", "missing", "other"].map(id => ({ id: `${id}-session`, title: `${id} renamed`, timestamp: "2026-12-07T00:00:00Z", message_count: 1, project_name: "Same", project_path: "/projects/same", git_branch: "", claude_version: "", tool_use_count: 0, duration_ms: 0, model: "", context_tokens: 0, context_limit: 200000, cost_usd: 0, agent: "claude" }));

beforeEach(() => {
  vi.resetModules();
  xterms.length = 0;
  unexpected = []; panelWrites = 0;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, json: async () => [] })));
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  // Do not spawn processes in a DOM fixture. The real TerminalTab still constructs xterm,
  // mounts its real transport and runs all panel/explorer effects.
  vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
  Element.prototype.scrollIntoView = vi.fn();
  document.elementFromPoint = vi.fn(); document.elementsFromPoint = vi.fn();
});
afterEach(async () => {
  vi.useRealTimers();
  await act(async () => { root?.unmount(); }); root = undefined;
  registry?._dispose(); cache?._reset(); container?.remove();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

async function setup(panels: Record<string, unknown>, cachedIds = ["files", "git", "closed", "missing"], savedTabs: unknown[] = [], defaultOn = true) {
  ({ registry } = await import("./hosts/registry"));
  const cacheModule = await import("./hosts/cache"); cache = cacheModule.cache;
  let cached = cacheModule.putTerminals(cacheModule.emptyCache(), host.id, cachedIds.map(terminal), 1);
  cached = cacheModule.putTerminals(cached, otherHost.id, [terminal("other")], 1);
  settings = new Map<string, unknown>([
    ["hosts", [host, otherHost]], ["open_tabs", savedTabs], ["terminal_right_panels", { version: 1, entries: panels }],
    ["file_explorer_on_start", defaultOn], ["webgl_rendering_enabled", false], ["rate_limit_in_sidebar", false],
    ["rate_limit_in_sidebar_codex", false], ["context_tree_enabled", false], ["terminal_header_stats", false],
  ]);
  stores = new Map([["settings.json", settings], ["hosts-cache.json", new Map<string, unknown>([["cache", cached]])]]);
  vi.mocked(load).mockImplementation(async file => {
    const data = stores.get(file) ?? new Map<string, unknown>(); stores.set(file, data);
    return { get: async (key: string) => data.get(key) ?? null, set: async (key: string, value: unknown) => { if (key === "terminal_right_panels") panelWrites++; data.set(key, value); }, save: async () => {} } as unknown as Awaited<ReturnType<typeof load>>;
  });
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    const a = args as Record<string, unknown> | undefined;
    const method = command === "host_call" ? a?.method : command;
    switch (method) {
      case "local_host_info": return { mode: "in-process", reason: null };
      // The Ring start view and the quit prompt: no Ring status here (no setup screen).
      case "ring_status": case "ring_join_overview": case "local_quit_prompt_ready": return null;
      case "hosts_available": return { sequence: 0, hosts: [] };
      case "hosts_configure": return;
      case "hosts_status": return [host, otherHost].map(h => ({ status: status(h.id, "offline"), terminals: null }));
      case "get_sessions": return sessionsFor((a?.args as { projectPath?: string } | undefined) ?? a);
      case "list_claude_projects": case "list_pi_projects": case "get_all_recent_sessions": case "open_copies_pending": case "get_git_log": case "list_dir": case "list_project_session_ids": return [];
      case "get_global_rate_limits": return { five_hour_pct: null, seven_day_pct: null, five_hour_resets_at: null, seven_day_resets_at: null };
      case "get_codex_usage": return { present: false, primary: null, secondary: null, daily_sessions: [] };
      case "detect_agent_binary": return { installed: false };
      case "get_git_status": return { is_repo: true, branch: "main", files: [], ahead: 0, behind: 0 };
      case "close_terminal": case "host_term_detach": case "host_term_close": return;
      case "detect_session_branch": return null;
      case "probe_statusline_setup": return { stats_dir_present: false, stats_session_count: 0 };
      case "app_build": return { version: "1.5.0", build: { commit: null, dirty: null, time: null } };
      case "desktop_update_state": return null; // no Desktop update on offer (as on an older backend)
      default: unexpected.push(method); throw new Error(`Unexpected panel fixture IPC: ${String(method)}`);
    }
  });
}
async function mount() {
  const { default: App } = await import("./App");
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  await act(async () => { root!.render(<App />); });
}
const panels = () => (settings.get("terminal_right_panels") as { entries: RightPanels }).entries;
const terminalHost = (id: string) => container.querySelector<HTMLElement>(`[data-terminal-slot="remote-${id}"] .terminal-host`) ?? [...container.querySelectorAll<HTMLElement>(".terminal-host")].find(el => el.querySelector(".terminal-header-label")?.textContent === `Same·${id}`)!;
const panelButton = (id: string, panel: "files" | "git") => terminalHost(id).querySelector<HTMLButtonElement>(`[aria-label="Toggle ${panel === "files" ? "file explorer" : "git panel"}"]`)!;
function expectPanel(id: string, panel: RightPanel) {
  expect(panelButton(id, "files").classList.contains("active")).toBe(panel === "files");
  expect(panelButton(id, "git").classList.contains("active")).toBe(panel === "git");
}
async function click(el: HTMLElement | null) { expect(el).toBeTruthy(); await act(async () => { el!.click(); }); }
async function select(id: string) { await click(container.querySelector(`[data-drag-id="remote-${id}"]`)); }

const wait = (ms: number) => new Promise(r => setTimeout(r, ms));
const noticeTabs = () => [...container.querySelectorAll("[data-notice-corner] [data-tab-notice]")].map(n => n.getAttribute("data-tab-notice-tab")).sort();

it("Terminal notices follow what is on screen: every leaf of the selected split group, nothing behind Settings or for a Tab outside the group", async () => {
  await setup({}, ["files", "missing"]);
  // The title-sync poll is a setInterval: fake only that, then let one tick pass.
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  await mount();
  await act(async () => { await wait(50); });
  await act(async () => { vi.advanceTimersByTime(5000); await wait(50); });
  // Only the selected Tab is on screen, whatever the poll found for the others.
  await click(container.querySelector(`[data-drag-id="remote-files"]`));
  expect(noticeTabs()).toEqual(["remote-files"]);

  // Split: drag "missing" into the pane of "files" (real pointer handlers; only hit testing is supplied).
  const rect = (x: number, y: number, width: number, height: number) => ({ x, y, left: x, top: y, right: x + width, bottom: y + height, width, height, toJSON() {} });
  vi.spyOn(container.querySelector<HTMLElement>(".work-area")!, "getBoundingClientRect").mockReturnValue(rect(0, 100, 1000, 800));
  const pane = container.querySelector<HTMLElement>('[data-group-leaf="remote-files"]')!;
  vi.spyOn(pane, "getBoundingClientRect").mockReturnValue(rect(0, 100, 1000, 800));
  vi.spyOn(document, "elementsFromPoint").mockReturnValue([pane]);
  vi.spyOn(document, "elementFromPoint").mockReturnValue(pane);
  await act(async () => { container.querySelector('[data-drag-id="remote-missing"]')!.dispatchEvent(new PointerEvent("pointerdown", { button: 0, bubbles: true, clientX: 20, clientY: 20 })); });
  await act(async () => { window.dispatchEvent(new PointerEvent("pointermove", { clientX: 950, clientY: 400 })); });
  await act(async () => { window.dispatchEvent(new PointerEvent("pointerup", { clientX: 950, clientY: 400 })); });
  expect(container.querySelectorAll(".group-pane[data-group-leaf]")).toHaveLength(2);
  // Both leaves are on screen, the focused one and the other. The Tab outside the group ("other") shows none.
  expect(noticeTabs()).toEqual(["remote-files", "remote-missing"]);

  // Settings: no Terminal is on screen, so no notice.
  await click(container.querySelector('[aria-label="Settings"]'));
  expect(noticeTabs()).toEqual([]);
});
