// @vitest-environment happy-dom
// A Tab's font size and Ctrl+wheel (#139): xterm asks TerminalTab's wheel handler first, so a
// Ctrl+wheel never scrolls, never becomes arrow keys and never reaches the program as a mouse
// report; a pinch-like Ctrl+wheel changes nothing.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Terminal as XtermTerminal } from "@xterm/xterm";
import type { Tab } from "../types";

const mounted = vi.hoisted(() => ({ terminals: [] as XtermTerminal[] }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => []), Channel: class {} }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => null, set: async () => {} }) }));
vi.mock("../hosts/useHosts", () => ({ useHostsSnapshot: () => ({ configs: [], available: [], status: {}, live: {}, agents: {}, epochs: {} }), useHostLive: () => null, useHostStatus: () => undefined }));
vi.mock("../hosts/terminalTransport", async original => ({
  ...await original<typeof import("../hosts/terminalTransport")>(),
  mountTerminal: () => ({ start: async () => undefined, reattach: async () => {}, end() {} }),
}));
vi.mock("../lib/fonts", () => ({ detectMonoFontFamily: () => "monospace", ensureMonoFontsLoaded: async () => {} }));
vi.mock("@xterm/xterm", async original => {
  const actual = await original<typeof import("@xterm/xterm")>();
  return { ...actual, Terminal: class extends actual.Terminal {
    constructor(options: ConstructorParameters<typeof actual.Terminal>[0]) { super(options); mounted.terminals.push(this); }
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
import { ctrlKeyState } from "../tabs/pageZoom";

let root: Root | undefined, container: HTMLDivElement;
beforeEach(() => {
  mounted.terminals.length = 0;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("requestAnimationFrame", vi.fn((cb: () => void) => window.setTimeout(cb, 0)));
  vi.spyOn(registry, "waitUsable").mockResolvedValue(undefined);
  vi.spyOn(registry, "isUsable").mockReturnValue(true);
  vi.spyOn(registry, "resolveAlias").mockImplementation((h: string) => h);
  vi.spyOn(registry, "onReattach").mockReturnValue(() => {});
  vi.spyOn(registry, "onUsable").mockReturnValue(() => {});
});
afterEach(async () => {
  await act(async () => root?.unmount()); root = undefined; container?.remove();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

async function mount() {
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  const tab: Tab = { id: "zoom", type: "terminal", title: "T", shellMode: "raw" };
  await act(async () => root!.render(<TerminalTab tab={tab} isActive windowForeground gitLazyPolling gitChangesTree={false} rightPanel="closed" onRightPanelChange={vi.fn()} terminalBgColor="#141413" defaultFontSize={14} defaultShellId="bash" fullscreenRendering={false} forceSyncOutput={false} webglRendering={false} terminalFontWeight={400} eagerInit theme="dark" projectEncodedName="" showTerminalHeaderStats={false} onBranchSwitch={vi.fn()} onSkipPermissionsChange={vi.fn()} />));
  await act(async () => { await new Promise(r => setTimeout(r, 50)); });
  const term = mounted.terminals[mounted.terminals.length - 1];
  // The handler xterm consults before it scrolls, sends arrow keys or a mouse report.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const handler = (term as any)._core._customWheelEventHandler as ((ev: WheelEvent) => boolean) | undefined;
  return { term, handler: handler! };
}

function wheel(ctrlKey: boolean, deltaY: number) {
  const ev = new WheelEvent("wheel", { deltaY, bubbles: true, cancelable: true });
  Object.defineProperty(ev, "ctrlKey", { value: ctrlKey }); // happy-dom's WheelEvent has no modifiers
  return ev;
}
const ctrl = (type: "keydown" | "keyup") => ctrlKeyState.key(type, { key: "Control", code: "ControlLeft", ctrlKey: type === "keydown" });

it("a real Ctrl+wheel changes the font size and xterm does not process it", async () => {
  const { term, handler } = await mount();
  expect(handler).toBeTypeOf("function");
  const start = term.options.fontSize!;
  ctrl("keydown");
  const up = wheel(true, -100);
  expect(handler(up)).toBe(false);
  expect(up.defaultPrevented).toBe(true);
  expect(term.options.fontSize).toBe(start + 1);
  expect(handler(wheel(true, 100))).toBe(false);
  expect(term.options.fontSize).toBe(start);
  ctrl("keyup");
});

it("a pinch-like Ctrl+wheel (no Ctrl key down) changes nothing and xterm does not process it", async () => {
  const { term, handler } = await mount();
  const start = term.options.fontSize!;
  ctrl("keyup");
  const pinch = wheel(true, -100);
  expect(handler(pinch)).toBe(false);
  expect(pinch.defaultPrevented).toBe(true);
  expect(term.options.fontSize).toBe(start);
});

it("a plain wheel is left to xterm", async () => {
  const { term, handler } = await mount();
  const start = term.options.fontSize!;
  const plain = wheel(false, -100);
  expect(handler(plain)).toBe(true);
  expect(plain.defaultPrevented).toBe(false);
  expect(term.options.fontSize).toBe(start);
});

it("a Ctrl+wheel on the bands around the grid (the container, outside xterm) zooms once", async () => {
  const { term, handler } = await mount();
  const pane = container.querySelector(".terminal-container") as HTMLElement;
  expect(pane).toBeTruthy();
  const start = term.options.fontSize!;
  ctrl("keydown");
  const band = wheel(true, -100);
  pane.dispatchEvent(band);
  expect(band.defaultPrevented).toBe(true);
  expect(term.options.fontSize).toBe(start + 1);
  // Inside xterm the container leaves it to xterm's handler: one step, not two.
  const inside = wheel(true, -100);
  term.element!.dispatchEvent(inside);
  expect(term.options.fontSize).toBe(start + 1);
  expect(handler(inside)).toBe(false);
  expect(term.options.fontSize).toBe(start + 2);
  ctrl("keyup");
  // A pinch-like Ctrl+wheel on the band is cancelled and changes nothing.
  const pinch = wheel(true, -100);
  pane.dispatchEvent(pinch);
  expect(pinch.defaultPrevented).toBe(true);
  expect(term.options.fontSize).toBe(start + 2);
  // A plain wheel on the band is left alone.
  const plain = wheel(false, -100);
  pane.dispatchEvent(plain);
  expect(plain.defaultPrevented).toBe(false);
  expect(term.options.fontSize).toBe(start + 2);
});
