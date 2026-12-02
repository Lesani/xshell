// @vitest-environment happy-dom
// Size handling of TerminalTab against the installed xterm (#127, #128 and their review):
// parser grid, claims, emulator replies, the bootstrap resize and the local first fit.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Terminal as XtermTerminal } from "@xterm/xterm";
import type { TerminalSinks } from "../hosts/terminalTransport";
import type { Tab } from "../types";

const mounted = vi.hoisted(() => ({
  terminals: [] as XtermTerminal[], sinks: [] as TerminalSinks[], layouts: [] as (() => void)[],
  start: { result: undefined as unknown },
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => []), Channel: class {} }));
import { invoke } from "@tauri-apps/api/core";
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => null }) }));
vi.mock("../hosts/useHosts", () => ({ useHostsSnapshot: () => ({ configs: [], available: [], status: {}, live: {}, agents: {}, epochs: {} }), useHostLive: () => null, useHostStatus: () => undefined }));
vi.mock("../hosts/terminalTransport", async original => ({
  ...await original<typeof import("../hosts/terminalTransport")>(),
  mountTerminal: (_tab: unknown, sinks: TerminalSinks) => {
    mounted.sinks.push(sinks);
    return { start: async () => mounted.start.result, reattach: async () => {}, end() {} };
  },
}));
vi.mock("../lib/fonts", () => ({ detectMonoFontFamily: () => "monospace", ensureMonoFontsLoaded: async () => {} }));
vi.mock("@xterm/xterm", async original => {
  const actual = await original<typeof import("@xterm/xterm")>();
  return { ...actual, Terminal: class extends actual.Terminal {
    constructor(options: ConstructorParameters<typeof actual.Terminal>[0]) { super(options); mounted.terminals.push(this); }
    // The installed parser and buffer with a fixed 8x16 cell, no rendering.
    open(parent: HTMLElement) {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      const core = (this as any)._core;
      core.element = document.createElement("div"); parent.appendChild(core.element);
      core._renderService = { dimensions: { css: { cell: { width: 8, height: 16 } } }, clear() {}, refreshRows() {} };
      core.viewport = { scrollBarWidth: 15, syncScrollArea() {} };
    }
  } };
});
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { activate() {} dispose() {} fit() {} } }));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: class { activate() {} dispose() {} } }));

import { TerminalTab } from "./TerminalTab";
import { registry } from "../hosts/registry";

let root: Root | undefined, container: HTMLDivElement;
beforeEach(() => {
  mounted.terminals.length = 0; mounted.sinks.length = 0; mounted.layouts.length = 0; mounted.start.result = undefined;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { constructor(cb: () => void) { mounted.layouts.push(cb); } observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("requestAnimationFrame", vi.fn((cb: () => void) => window.setTimeout(cb, 0)));
  vi.spyOn(registry, "waitUsable").mockResolvedValue(undefined);
  vi.spyOn(registry, "isUsable").mockReturnValue(true);
  vi.spyOn(registry, "resolveAlias").mockImplementation((h: string) => h);
  vi.spyOn(registry, "onReattach").mockReturnValue(() => {});
  vi.spyOn(registry, "onUsable").mockReturnValue(() => {});
  vi.mocked(invoke).mockClear();
});
afterEach(async () => {
  await act(async () => root?.unmount()); root = undefined; container?.remove();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

type View = { daemon?: boolean; active?: boolean; foreground?: boolean; eager?: boolean; visible?: boolean };
async function mountView(id: string, v: View) {
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  const tab: Tab = v.daemon ? { id, type: "terminal", title: "T", shellMode: "raw", terminal: `uuid-${id}` } : { id, type: "terminal", title: "T", shellMode: "raw" };
  await act(async () => root!.render(<TerminalTab tab={tab} isActive={!!v.active} windowForeground={!!v.foreground} gitLazyPolling gitChangesTree={false} rightPanel="closed" onRightPanelChange={vi.fn()} terminalBgColor="#141413" defaultFontSize={14} defaultShellId="bash" fullscreenRendering={false} forceSyncOutput={false} webglRendering={false} terminalFontWeight={400} eagerInit={v.eager ?? true} theme="dark" projectEncodedName="" showTerminalHeaderStats={false} onBranchSwitch={vi.fn()} onSkipPermissionsChange={vi.fn()} />));
  if (v.visible) await show();
  return { term: mounted.terminals[mounted.terminals.length - 1], sinks: mounted.sinks[mounted.sinks.length - 1] };
}
// An 800x400 pane: the own fit is 98x25 (8x16 cells, 15px scrollbar).
async function show() {
  const pane = container.querySelector(".terminal-container") as HTMLElement;
  pane.style.width = "800px"; pane.style.height = "400px";
  Object.defineProperty(pane, "offsetWidth", { configurable: true, get: () => 800 });
  Object.defineProperty(pane, "offsetHeight", { configurable: true, get: () => 400 });
  Object.defineProperty(pane, "clientWidth", { configurable: true, get: () => 800 });
  Object.defineProperty(pane, "clientHeight", { configurable: true, get: () => 400 });
  await act(async () => { mounted.layouts.forEach(cb => cb()); await wait(10); });
}
const wait = (ms: number) => new Promise(r => setTimeout(r, ms));
const parsed = (term: XtermTerminal, data = "") => new Promise<void>(r => term.write(data, r));
const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd);
const cellAt = (term: XtermTerminal, row: number, col: number) => term.buffer.active.getLine(row)?.getCell(col)?.getChars();

it("a local PTY started while hidden sends its first real fit when it shows", async () => {
  const { term } = await mountView("local-eager", {});
  await act(async () => { await wait(350); });
  vi.mocked(invoke).mockClear();
  await show();
  await act(async () => { await wait(200); });
  expect([term.cols, term.rows]).toEqual([98, 25]);
  expect(calls("resize_terminal").map(([, a]) => a)).toEqual([{ id: "local-eager", cols: 98, rows: 25 }]);
});

it("a hidden Tab parses output at the reported grid", async () => {
  const { term, sinks } = await mountView("hidden", { daemon: true });
  await act(async () => { await wait(50); });
  sinks.size!(160, 40);
  sinks.data(new TextEncoder().encode("\x1b[1;150HX"));
  await act(async () => { await parsed(term); });
  expect([term.cols, term.rows]).toEqual([160, 40]);
  expect(cellAt(term, 0, 149)).toBe("X");
  expect(calls("host_term_resize")).toEqual([]);
});

it("the claim in flight never holds the parser at the claimed grid", async () => {
  const { term, sinks } = await mountView("claim", { daemon: true, active: true, visible: true });
  await act(async () => { await wait(350); });
  sinks.size!(100, 30);
  await act(async () => { await parsed(term); });
  vi.mocked(invoke).mockClear();
  // A click into the Terminal claims 98x25 ...
  const screen = document.createElement("div");
  screen.className = "xterm-screen";
  term.element!.appendChild(screen);
  await act(async () => { screen.dispatchEvent(new MouseEvent("mousedown", { bubbles: true })); });
  expect(calls("host_term_resize").map(([, a]) => [(a as { cols: number }).cols, (a as { rows: number }).rows])).toEqual([[98, 25]]);
  // ... but another Desktop's 160x40 is what the Daemon applied: output follows at it.
  sinks.size!(160, 40);
  sinks.data(new TextEncoder().encode("\x1b[1;150HX"));
  await act(async () => { await parsed(term); });
  expect([term.cols, term.rows]).toEqual([160, 40]);
  expect(cellAt(term, 0, 149)).toBe("X");
});

it("the emulator's own answers reach the program without taking the size", async () => {
  const { term, sinks } = await mountView("replies", { daemon: true, active: true, visible: true });
  await act(async () => { await wait(350); });
  sinks.size!(160, 40);
  await act(async () => { await parsed(term); });
  vi.mocked(invoke).mockClear();
  for (let i = 0; i < 5; i++) await act(async () => { await parsed(term, "\x1b[6n\x1b[c"); });
  expect(calls("host_term_resize")).toEqual([]);
  const sent = calls("host_term_input").map(([, a]) => a as { data: string; reply?: boolean });
  expect(sent.length).toBe(10);
  expect(sent.every(a => a.reply === true)).toBe(true);
  expect([term.cols, term.rows]).toEqual([160, 40]);
  // Typing does take it: the own size goes first, then the input as input.
  vi.mocked(invoke).mockClear();
  await act(async () => { term.input("x"); });
  expect(calls("host_term_resize").map(([, a]) => (a as { cols: number }).cols)).toEqual([98]);
  expect(calls("host_term_input").map(([, a]) => (a as { reply?: boolean }).reply)).toEqual([undefined]);
});

it("an attach to an existing Terminal never sends the bootstrap resize", async () => {
  mounted.start.result = { kind: "attached", exitCode: null, pid: null };
  await mountView("passive", { daemon: true, active: true, foreground: true, visible: true });
  await act(async () => { await wait(400); });
  expect(calls("host_term_resize")).toEqual([]);
});

it("a Terminal this Tab opened sends it only when nothing sized it meanwhile", async () => {
  mounted.start.result = { kind: "opened", exitCode: null, pid: 1 };
  await mountView("opened", { daemon: true, active: true, foreground: true, visible: true });
  await act(async () => { await wait(400); });
  expect(calls("host_term_resize").length).toBe(1);
  // Unfocused: never.
  await act(async () => root?.unmount()); root = undefined; container.remove();
  vi.mocked(invoke).mockClear();
  await mountView("unfocused", { daemon: true, active: true, foreground: false, visible: true });
  await act(async () => { await wait(400); });
  expect(calls("host_term_resize")).toEqual([]);
  // A size notice before the timer: never.
  await act(async () => root?.unmount()); root = undefined; container.remove();
  vi.mocked(invoke).mockClear();
  const { sinks } = await mountView("noticed", { daemon: true, active: true, foreground: true, visible: true });
  await act(async () => { await wait(60); sinks.size!(160, 40); await wait(400); });
  expect(calls("host_term_resize")).toEqual([]);
});

it("a new link without sizes (0x0) puts the Tab back at its own grid", async () => {
  const { term, sinks } = await mountView("unknown", { daemon: true, visible: true });
  await act(async () => { await wait(350); });
  sinks.size!(160, 40);
  await act(async () => { await parsed(term); });
  expect([term.cols, term.rows]).toEqual([160, 40]);
  sinks.size!(0, 0);
  await act(async () => { await parsed(term); });
  expect([term.cols, term.rows]).toEqual([98, 25]);
  expect(calls("host_term_resize")).toEqual([]);
});

// ---- Second review ------------------------------------------------------------------------

it("an unknown size while hidden puts the parser back at the last own fit", async () => {
  const { term, sinks } = await mountView("hidden-unknown", { daemon: true, visible: true });
  await act(async () => { await wait(350); sinks.size!(160, 40); await parsed(term); });
  const pane = container.querySelector(".terminal-container") as HTMLElement;
  Object.defineProperty(pane, "offsetWidth", { configurable: true, get: () => 0 });
  Object.defineProperty(pane, "offsetHeight", { configurable: true, get: () => 0 });
  await act(async () => { mounted.layouts.forEach(cb => cb()); sinks.size!(0, 0); await parsed(term); });
  expect([term.cols, term.rows]).toEqual([98, 25]);
  // Output after it is parsed at that grid: clamped to its last column, not lost.
  await act(async () => { sinks.data(new TextEncoder().encode("\x1b[1;150HX")); await parsed(term); });
  await show();
  expect(cellAt(term, 0, 97)).toBe("X");
});

it("a key dropped while the Host is not usable never makes a later reply count as input", async () => {
  const { term, sinks } = await mountView("offline-key", { daemon: true, active: true, visible: true });
  await act(async () => { await wait(350); sinks.size!(160, 40); await parsed(term); });
  vi.mocked(registry.isUsable).mockReturnValue(false);
  await act(async () => { term.input("x"); });
  vi.mocked(registry.isUsable).mockReturnValue(true);
  vi.mocked(invoke).mockClear();
  await act(async () => { await parsed(term, "\x1b[6n"); });
  expect(calls("host_term_resize")).toEqual([]);
  expect(calls("host_term_input").map(([, a]) => (a as { reply?: boolean }).reply)).toEqual([true]);
});

it("pressing a scrollbar never takes the size; pressing the Terminal does", async () => {
  const { term, sinks } = await mountView("scrollbar", { daemon: true, active: true, visible: true });
  await act(async () => { await wait(350); sinks.size!(300, 80); await parsed(term); });
  const pane = container.querySelector(".terminal-container") as HTMLElement;
  // The whole-grid fallback scrolls (as at the smallest font in a narrow split).
  pane.classList.add("terminal-size-scroll-x");
  vi.mocked(invoke).mockClear();
  await act(async () => { pane.dispatchEvent(new MouseEvent("mousedown", { bubbles: true })); });
  const viewport = document.createElement("div");
  viewport.className = "xterm-viewport";
  term.element!.appendChild(viewport);
  await act(async () => { viewport.dispatchEvent(new MouseEvent("mousedown", { bubbles: true })); });
  expect(calls("host_term_resize")).toEqual([]);
  const screen = document.createElement("div");
  screen.className = "xterm-screen";
  term.element!.appendChild(screen);
  await act(async () => { screen.dispatchEvent(new MouseEvent("mousedown", { bubbles: true })); });
  expect(calls("host_term_resize").length).toBe(1);
});
