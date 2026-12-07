// @vitest-environment happy-dom
// The notice corner (#146): rename, branch and skip-permissions-error notices of a Terminal
// stand bottom-right in ONE column with the Update Notices, only while their Tab is on screen,
// and no longer sit as rows above the Terminal.
import { act, createElement, Fragment } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Tab } from "../types";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async (command: string) => {
  if (command === "detect_session_branch") return { new_session_id: "s2", title: "Forked" };
  if (command === "list_project_session_ids") return [];
  return null;
}), Channel: class {} }));
import { invoke } from "@tauri-apps/api/core";
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => null }) }));
vi.mock("../hosts/useHosts", () => ({ useHostsSnapshot: () => ({ configs: [], available: [], status: {}, live: {}, agents: {}, epochs: {} }), useHostLive: () => null, useHostStatus: () => undefined }));
vi.mock("../hosts/terminalTransport", async original => ({
  ...await original<typeof import("../hosts/terminalTransport")>(),
  mountTerminal: () => ({ start: async () => undefined, reattach: async () => {}, end() {} }),
}));
vi.mock("../lib/fonts", () => ({ detectMonoFontFamily: () => "monospace", ensureMonoFontsLoaded: async () => {} }));
vi.mock("@xterm/xterm", async original => {
  const actual = await original<typeof import("@xterm/xterm")>();
  return { ...actual, Terminal: class extends actual.Terminal {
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
import { NoticeCorner, TabNotice } from "./TabNotices";
import { registry } from "../hosts/registry";

let root: Root, container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("requestAnimationFrame", vi.fn((cb: () => void) => window.setTimeout(cb, 0)));
  vi.spyOn(registry, "waitUsable").mockResolvedValue(undefined);
  vi.spyOn(registry, "isUsable").mockReturnValue(true);
  vi.spyOn(registry, "resolveAlias").mockImplementation((h: string) => h);
  vi.spyOn(registry, "onReattach").mockReturnValue(() => {});
  vi.spyOn(registry, "onUsable").mockReturnValue(() => {});
  vi.mocked(invoke).mockClear();
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  vi.useRealTimers();
  await act(async () => root.unmount()); container.remove();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

const q = (s: string) => container.querySelector<HTMLElement>(s);
const all = (s: string) => [...container.querySelectorAll<HTMLElement>(s)];
const flush = () => act(async () => { await new Promise(r => setTimeout(r, 20)); });

const tabOf = (id: string, title: string): Tab => ({ id, type: "terminal", title, shellMode: "raw", sessionId: "s1", projectPath: "/p" } as Tab);
const term = (tab: Tab, isActive: boolean) => createElement(TerminalTab, {
  tab, isActive, windowForeground: isActive, gitLazyPolling: true, gitChangesTree: false, rightPanel: "closed", onRightPanelChange: vi.fn(),
  terminalBgColor: "#141413", defaultFontSize: 14, defaultShellId: "bash", fullscreenRendering: false, forceSyncOutput: false,
  webglRendering: false, terminalFontWeight: 400, eagerInit: false, theme: "dark", projectEncodedName: "", showTerminalHeaderStats: false,
  onBranchSwitch: vi.fn(), onSkipPermissionsChange: vi.fn(),
});
// As in App: the Terminals are siblings of the corner, not inside it.
const page = (...tabs: [Tab, boolean][]) => createElement(Fragment, null,
  createElement(NoticeCorner, null,
    createElement("div", { className: "update-notices", "data-update-notices": true }, createElement("div", { "data-hosts-notice": true }, "update"))),
  ...tabs.map(([t, a]) => createElement("div", { key: t.id }, term(t, a))));
const render = async (el: ReturnType<typeof page>) => { await act(async () => root.render(el)); await flush(); };

describe("Terminal notices in the corner", () => {
  it("a rename shows in the corner stack next to an Update Notice, not above the Terminal", async () => {
    await render(page([tabOf("a", "Old name"), true]));
    expect(q("[data-tab-notice]")).toBeNull();
    await render(page([tabOf("a", "New name"), true]));
    const notice = q("[data-tab-notice=rename]")!;
    expect(notice.textContent).toBe("Rename detected — renamed from" + "Old name" + "to" + "New name");
    expect(notice.getAttribute("data-tab-notice-tab")).toBe("a");
    const corner = q("[data-notice-corner]")!;
    expect(corner.contains(notice)).toBe(true);
    expect(corner.contains(q("[data-update-notices]"))).toBe(true);
    // The same column: the Update Notices first, then the Terminal notices slot.
    expect([...corner.children].map(c => c.hasAttribute("data-update-notices") ? "update" : c.hasAttribute("data-terminal-notices") ? "terminal" : "?")).toEqual(["update", "terminal"]);
    // Nothing of it in the Terminal's own layout.
    expect(q(".terminal-container")!.closest("[data-notice-corner]")).toBeNull();
    expect(q(".terminal-container")!.parentElement!.querySelector("[data-tab-notice]")).toBeNull();
    expect(q(".branch-banner")).toBeNull();
    expect(q(".branch-error-banner")).toBeNull();
    expect(notice.querySelector("[autofocus]")).toBeNull();
  });

  it("hides after 6 s", async () => {
    await render(page([tabOf("a", "Old"), true]));
    // Timers faked from here: the notice's 6 s timer is created under them.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    await act(async () => root.render(page([tabOf("a", "New"), true])));
    expect(q("[data-tab-notice=rename]")).not.toBeNull();
    await act(async () => { vi.advanceTimersByTime(5900); });
    expect(q("[data-tab-notice=rename]")).not.toBeNull();
    await act(async () => { vi.advanceTimersByTime(200); });
    expect(q("[data-tab-notice=rename]")).toBeNull();
  });

  it("dismiss removes it; a press on the card or the button leaves focus and is not a tab stop", async () => {
    await render(page([tabOf("a", "Old"), true]));
    // Stands in for the Terminal's input.
    const terminal = document.createElement("textarea"); document.body.append(terminal); terminal.focus();
    expect(document.activeElement).toBe(terminal);
    await render(page([tabOf("a", "New"), true]));
    expect(document.activeElement).toBe(terminal);
    const card = q("[data-tab-notice]")!, button = q("[data-tab-notice-dismiss]")!;
    expect(button.getAttribute("tabindex")).toBe("-1");
    for (const target of [card, button, card.querySelector(".tab-notice-text")!]) {
      const down = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
      target.dispatchEvent(down);
      expect(down.defaultPrevented).toBe(true);
      expect(document.activeElement).toBe(terminal);
    }
    await act(async () => { button.click(); });
    expect(q("[data-tab-notice]")).toBeNull();
    expect(document.activeElement).toBe(terminal);
    terminal.remove();
  });

  it("shows only for the Tab that is on screen and appears when its Tab comes back", async () => {
    await render(page([tabOf("a", "A old"), true], [tabOf("b", "B old"), false]));
    await render(page([tabOf("a", "A new"), true], [tabOf("b", "B new"), false]));
    expect(all("[data-tab-notice]").map(n => n.getAttribute("data-tab-notice-tab"))).toEqual(["a"]);
    await render(page([tabOf("a", "A new"), false], [tabOf("b", "B new"), true]));
    expect(all("[data-tab-notice]").map(n => n.getAttribute("data-tab-notice-tab"))).toEqual(["b"]);
  });

  it("two visible leaves each show their own notice", async () => {
    await render(page([tabOf("a", "A old"), true], [tabOf("b", "B old"), true]));
    await render(page([tabOf("a", "A new"), true], [tabOf("b", "B new"), true]));
    expect(all("[data-tab-notice=rename]").map(n => n.getAttribute("data-tab-notice-tab")).sort()).toEqual(["a", "b"]);
  });

  it("a branch notice shows with its text and its own Tab", async () => {
    const parent = { ...tabOf("a", "Parent"), shellMode: "claude" } as Tab;
    await render(page([parent, false]));   // seeds the known sessions; no detection while in the background
    await render(page([parent, true]));    // comes on screen: detection runs
    await flush();
    const notice = q("[data-tab-notice=branch]");
    expect(notice?.textContent).toBe("Branch detected — switched from" + "Parent" + "to" + "Forked");
  });
});

describe("TabNotice", () => {
  const stack = (onScreen: boolean, kind: "skip-error" | "branch", onDismiss = vi.fn()) => createElement(NoticeCorner, null,
    createElement(TabNotice, { kind, tabId: "t", onScreen, text: "boom", oldTitle: "x", newTitle: "y", onDismiss }));

  it("the skip-permissions error keeps its text and an alert role; it is dismissable", async () => {
    const onDismiss = vi.fn();
    await act(async () => root.render(stack(true, "skip-error", onDismiss)));
    const n = q("[data-tab-notice=skip-error]")!;
    expect(n.textContent).toBe("boom");
    expect(n.getAttribute("role")).toBe("alert");
    await act(async () => { q("[data-tab-notice-dismiss]")!.click(); });
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("renders nothing for a Tab in the background", async () => {
    await act(async () => root.render(stack(false, "skip-error")));
    expect(q("[data-tab-notice]")).toBeNull();
  });
});
