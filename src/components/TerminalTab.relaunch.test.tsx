// @vitest-environment happy-dom
// Both Relaunch actions of a mounted TerminalTab: one synchronous guard (B10) and the binding
// revision (B9).
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Tab } from "../types";
import type { HostStatus, TerminalInfo } from "../hosts/types";

const H = "h_ab12cd34", H2 = "h_cd34ef56";
const calls = vi.hoisted(() => ({ relaunch: [] as { args: unknown; settle: { resolve: (v: unknown) => void; reject: (e: unknown) => void } }[] }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((cmd: string, args: unknown) => {
    if (cmd !== "host_term_relaunch") return Promise.resolve(null);
    return new Promise((resolve, reject) => { calls.relaunch.push({ args, settle: { resolve, reject } }); });
  }),
  Channel: class {},
}));
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => null, set: async () => {} }) }));
const status = (host: string): HostStatus => ({
  host, status: "connected", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0",
  protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, daemonCapabilities: ["call", "term", "term.relaunch"],
});
const live: TerminalInfo[] = [{ terminal: "u1", spec: { cwd: "/p", agent: "claude", sessionId: "s1" }, meta: {}, createdAtMs: 1, pid: 2, exitCode: null }];
vi.mock("../hosts/useHosts", () => ({
  useHostsSnapshot: () => ({ configs: [], available: [], status: {}, live: {}, agents: {}, epochs: {} }),
  useHostLive: () => live,
  useHostStatus: (h: string | undefined) => (h ? status(h) : undefined),
}));
vi.mock("../hosts/terminalTransport", async original => ({
  ...await original<typeof import("../hosts/terminalTransport")>(),
  mountTerminal: () => ({ start: async () => {}, reattach: async () => {}, end() {} }),
}));
vi.mock("../lib/fonts", () => ({ detectMonoFontFamily: () => "monospace", ensureMonoFontsLoaded: async () => {} }));
vi.mock("@xterm/xterm", async original => {
  const actual = await original<typeof import("@xterm/xterm")>();
  return { ...actual, Terminal: class extends actual.Terminal { open() {} } };
});
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { activate() {} dispose() {} fit() {} } }));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: class { activate() {} dispose() {} } }));

const { TerminalTab } = await import("./TerminalTab");
const { offeredParameters } = await import("../tabs/offeredParameters");
const { fmt } = await import("../hosts/strings");

let root: Root, container: HTMLDivElement;
beforeEach(() => {
  calls.relaunch.length = 0;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });
  vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount()); container.remove();
  document.body.innerHTML = "";
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

const tabOn = (host: string): Tab => ({ id: "remote-u1", type: "terminal", title: "T", host, terminal: "u1", agent: "claude", projectPath: "/p", shellMode: "claude" });
async function render(tab: Tab) {
  await act(async () => root.render(<TerminalTab tab={tab} isActive gitLazyPolling gitChangesTree={false} rightPanel="closed" onRightPanelChange={vi.fn()} terminalBgColor="#141413" defaultFontSize={14} defaultShellId="bash" fullscreenRendering={false} forceSyncOutput={false} webglRendering={false} terminalFontWeight={400} eagerInit={false} theme="dark" projectEncodedName="" showTerminalHeaderStats={false} onBranchSwitch={vi.fn()} onSkipPermissionsChange={vi.fn()} />));
}
const $ = <T extends Element = HTMLElement>(sel: string) => document.body.querySelector<T>(sel);
async function openWithTypedEntry(entry: string) {
  await act(async () => { $("[data-params-button]")!.click(); });
  const input = $<HTMLInputElement>("[data-params-input]")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, entry);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => { input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })); });
}
const skipRail = () => $<HTMLButtonElement>(`button[aria-label="${fmt("tab.skipPerms.button.enable")}"]`)!;

describe("TerminalTab: both Relaunch actions", () => {
  it("two Applies before React renders start one Relaunch", async () => {
    await render(tabOn(H));
    await openWithTypedEntry("--model opus");
    await act(async () => { $("[data-params-apply]")!.click(); $("[data-params-apply]")!.click(); });
    expect(calls.relaunch).toHaveLength(1);
    expect(calls.relaunch[0].args).toEqual({ host: H, terminal: "u1", startupParameters: ["--model opus"] });
  });

  it("parameters and skip-permissions submitted through both handlers start one Relaunch", async () => {
    await render(tabOn(H));
    await openWithTypedEntry("--model opus");
    // In one batch, before React renders the busy state: the skip button (still enabled)
    // and the popover's Apply.
    await act(async () => { skipRail().click(); $("[data-params-apply]")!.click(); });
    expect(calls.relaunch).toHaveLength(1);
    // The skip confirmation is open and enabled; only the guard refuses its submit.
    const confirm = [...document.querySelectorAll<HTMLButtonElement>(".skip-perms-confirm button")].find(b => b.textContent === fmt("tab.skipPerms.confirmEnable.confirm"))!;
    expect(confirm.disabled).toBe(false);
    await act(async () => { confirm.click(); });
    expect(calls.relaunch).toHaveLength(1);
    await act(async () => { calls.relaunch[0].settle.resolve({ pid: 3 }); });
  });

  it("a parameters result after a retarget A -> B -> A is ignored and the draft is gone (B9)", async () => {
    const added = vi.spyOn(offeredParameters, "added");
    await render(tabOn(H));
    await openWithTypedEntry("--retarget-a");
    await act(async () => { $("[data-params-apply]")!.click(); });
    expect(calls.relaunch).toHaveLength(1);
    await render(tabOn(H2));
    expect($("[data-params-popover]")).toBeNull();
    await render(tabOn(H));
    await act(async () => { calls.relaunch[0].settle.reject({ code: "remote", message: 'startup parameter refused: "--retarget-a": managed: x' }); });
    expect($("[data-params-popover]")).toBeNull();
    expect(document.body.textContent).not.toContain("Not applied");
    // A success that arrives late adds nothing either.
    await openWithTypedEntry("--verbose");
    expect($("[data-params-entry=\"--retarget-a\"]")).toBeNull(); // the old draft is gone
    await act(async () => { $("[data-params-apply]")!.click(); });
    await render(tabOn(H2));
    await render(tabOn(H));
    await act(async () => { calls.relaunch[1].settle.resolve({ pid: 4 }); });
    expect(added).not.toHaveBeenCalled();
  });

  it("a skip-permissions failure after a retarget A -> B -> A is not shown (B9)", async () => {
    await render(tabOn(H));
    await act(async () => { skipRail().click(); });
    const confirm = [...document.querySelectorAll<HTMLButtonElement>(".skip-perms-confirm button")].find(b => b.textContent === fmt("tab.skipPerms.confirmEnable.confirm"))!;
    await act(async () => { confirm.click(); });
    expect(calls.relaunch).toHaveLength(1);
    await render(tabOn(H2));
    await render(tabOn(H));
    await act(async () => { calls.relaunch[0].settle.reject({ code: "remote", message: "boom" }); });
    expect(document.body.textContent).not.toContain("boom");
  });
});
