// @vitest-environment happy-dom
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { Tab } from "../types";
import type { HostStatus, TerminalInfo } from "../hosts/types";

const H = "h_ab12cd34";
const state: { live: TerminalInfo[] } = { live: [] };
const status: HostStatus = {
  host: H, status: "connected", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0",
  protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, daemonCapabilities: ["call", "term", "term.relaunch"],
};
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null), Channel: class {} }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => undefined, set: async () => {} }) }));
vi.mock("../hosts/useHosts", () => ({
  useHostsSnapshot: () => ({ configs: [], available: [], status: { [H]: status }, live: { [H]: state.live }, agents: {}, epochs: {} }),
  useHostLive: () => state.live,
  useHostStatus: () => status,
}));
const { TerminalTab } = await import("./TerminalTab");
const { fmt } = await import("../hosts/strings");

const tab = (over: Partial<Tab> = {}): Tab => ({ id: "remote-u1", type: "terminal", title: "T", host: H, terminal: "u1", agent: "claude", projectPath: "/p", shellMode: "claude", ...over });
const info = (spec: Partial<TerminalInfo["spec"]> = {}): TerminalInfo => ({ terminal: "u1", spec: { cwd: "/p", agent: "claude", sessionId: "s1", ...spec }, meta: {}, createdAtMs: 1, pid: 2, exitCode: null });

function render(t: Tab, live: TerminalInfo[]) {
  state.live = live;
  const html = renderToStaticMarkup(<TerminalTab tab={t} isActive={false} gitLazyPolling gitChangesTree={false} rightPanel="closed" onRightPanelChange={vi.fn()} terminalBgColor="#141413" defaultFontSize={14} defaultShellId="bash" fullscreenRendering={false} forceSyncOutput={false} webglRendering={false} terminalFontWeight={400} eagerInit={false} theme="dark" projectEncodedName="" showTerminalHeaderStats={false} onBranchSwitch={vi.fn()} onSkipPermissionsChange={vi.fn()} />);
  const el = document.createElement("div");
  el.innerHTML = html;
  return el;
}

describe("TerminalTab: Startup Parameters button and chip", () => {
  it("an agent Tab (claude and pi) has the button; a raw shell has none", () => {
    expect(render(tab(), [info()]).querySelector("[data-params-button]")).not.toBeNull();
    const pi = render(tab({ agent: "pi" }), [info({ agent: "pi" })]);
    expect(pi.querySelector("[data-params-button]")).not.toBeNull();
    expect(pi.querySelector("[data-params-button]")!.hasAttribute("disabled")).toBe(false);
    expect(render(tab({ shellMode: "raw", agent: undefined }), [info({ shellMode: "raw", agent: null })]).querySelector("[data-params-button]")).toBeNull();
  });

  it("shows the chip and the dot when the spec has parameters, not when it has none", () => {
    const withParams = render(tab(), [info({ startupParameters: ["--model opus"] })]);
    expect(withParams.querySelector("[data-params-chip]")?.textContent).toBe(fmt("tab.params.chip"));
    expect(withParams.querySelector("[data-params-button] .terminal-activity-dot")).not.toBeNull();
    const without = render(tab(), [info()]);
    expect(without.querySelector("[data-params-chip]")).toBeNull();
    expect(without.querySelector("[data-params-button] .terminal-activity-dot")).toBeNull();
  });

  it("disables the button with the no-session reason when the spec has no session", () => {
    const btn = render(tab(), [info({ sessionId: null })]).querySelector("[data-params-button]")!;
    expect(btn.hasAttribute("disabled")).toBe(true);
    expect(btn.getAttribute("aria-label")).toBe(fmt("tab.skipPerms.disabled.noSession"));
  });

  it("disables the button with the wrapped text for an agent inside a shell (B6)", () => {
    const btn = render(tab(), [info({ shellId: "bash", shellCommand: "bash" })]).querySelector("[data-params-button]")!;
    expect(btn.hasAttribute("disabled")).toBe(true);
    expect(btn.getAttribute("aria-label")).toBe(fmt("tab.params.disabled.wrapped"));
  });
});
