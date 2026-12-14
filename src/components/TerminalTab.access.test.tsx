// @vitest-environment happy-dom
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { Tab } from "../types";
import type { HostStatus, TerminalInfo, TerminalRights } from "../hosts/types";
import type { RightPanel } from "../tabs/rightPanel";

// Agent access lives in the Terminal's side panel, its rail button directly below Startup
// Parameters (ADR-0023; the owner: "in the sidebar below startup parameters").
const H = "h_ab12cd34";
const state: { live: TerminalInfo[]; status: HostStatus } = {
  live: [],
  status: {
    host: H, status: "connected", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0",
    protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, configGeneration: 1,
    daemonCapabilities: ["call", "term", "term.relaunch", "agent.control", "agent.peer", "term.rights.read"],
  },
};
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null), Channel: class {} }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => undefined, set: async () => {} }) }));
vi.mock("../hosts/useHosts", () => ({
  useHostsSnapshot: () => ({ configs: [], available: [], status: { [H]: state.status }, live: { [H]: state.live }, agents: {}, epochs: {} }),
  useHostLive: () => state.live,
  useHostStatus: () => state.status,
}));
const { TerminalTab } = await import("./TerminalTab");
const { fmt } = await import("../rights/strings");

const tab = (over: Partial<Tab> = {}): Tab => ({ id: "remote-u1", type: "terminal", title: "Planner", host: H, terminal: "u1", agent: "claude", projectPath: "/p", shellMode: "claude", ...over });
const info = (rights: TerminalRights | null = null, spec: Partial<TerminalInfo["spec"]> = {}): TerminalInfo => ({ terminal: "u1", spec: { cwd: "/p", agent: "claude", sessionId: "s1", ...spec }, meta: {}, createdAtMs: 1, pid: 2, exitCode: null, rights });

function render(t: Tab, live: TerminalInfo[], rightPanel: RightPanel = "closed") {
  state.live = live;
  const html = renderToStaticMarkup(<TerminalTab tab={t} isActive={false} gitLazyPolling gitChangesTree={false} rightPanel={rightPanel} onRightPanelChange={vi.fn()} terminalBgColor="#141413" defaultFontSize={14} defaultShellId="bash" fullscreenRendering={false} forceSyncOutput={false} webglRendering={false} terminalFontWeight={400} eagerInit={false} theme="dark" projectEncodedName="" showTerminalHeaderStats={false} onBranchSwitch={vi.fn()} onSkipPermissionsChange={vi.fn()} />);
  const el = document.createElement("div");
  el.innerHTML = html;
  return el;
}
const link = (terminal: string) => ({ target: { terminal }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 });

describe("TerminalTab: Agent access in the side panel", () => {
  it("the rail button comes directly after the Startup Parameters button", () => {
    const el = render(tab(), [info()]);
    const params = el.querySelector("[data-params-button]")!;
    expect(params.nextElementSibling?.hasAttribute("data-access-button")).toBe(true);
    expect(el.querySelector("[data-access-button]")!.getAttribute("aria-label")).toBe("Agent access");
  });

  it("a shell Terminal has no Agent access button and no panel, as it has no Startup Parameters", () => {
    const el = render(tab({ shellMode: "raw", agent: undefined }), [info(null, { shellMode: "raw", agent: null })], "access");
    expect(el.querySelector("[data-access-button]")).toBeNull();
    expect(el.querySelector("[data-testid=access-side-panel]")).toBeNull();
    expect(el.querySelector("[data-params-button]")).toBeNull();
  });

  it("closed, the button sums up the state: a dot for Control or Links, the count of requests; its name stays, the summary is its description", () => {
    const desc = (b: Element) => { const id = b.getAttribute("aria-describedby")!; return b.ownerDocument.getElementById(id)?.textContent ?? b.querySelector(`[id="${id}"]`)?.textContent; };
    const none = render(tab(), [info()]).querySelector("[data-access-button]")!;
    expect(none.querySelector("[data-access-dot], [data-access-asks]")).toBeNull();
    expect(none.getAttribute("aria-expanded")).toBe("false");
    const held = render(tab(), [info({ control: true, links: [link("u2"), link("u3")] })]).querySelector("[data-access-button]")!;
    expect(held.querySelector("[data-access-dot]")).not.toBeNull();
    expect(held.getAttribute("aria-label")).toBe("Agent access");
    expect(desc(held)).toBe("Agent access · Holds Control · Links: 2");
    const asks = render(tab(), [info({ control: true, requests: [{ id: "00000000-0000-4000-8000-0000000000aa", right: { kind: "control" }, atMs: 1 }] })]).querySelector("[data-access-button]")!;
    expect(asks.querySelector("[data-access-asks]")?.textContent).toBe("1");
    expect(asks.querySelector("[data-access-dot]")).toBeNull();
    expect(asks.getAttribute("aria-label")).toBe("Agent access");
    expect(desc(asks)).toBe("Agent access · Holds Control · Pending requests: 1");
    expect(desc(none)).toBe("Agent access");
  });

  it("open, the panel shows the Terminal's Agent access inline and the button is pressed", () => {
    const el = render(tab(), [info({ control: true })], "access");
    expect(el.querySelector("[data-access-button]")!.classList.contains("active")).toBe(true);
    expect(el.querySelector("[data-access-button]")!.getAttribute("aria-expanded")).toBe("true");
    const panel = el.querySelector("[data-testid=access-side-panel]")!;
    expect(panel.querySelector("[data-testid=access-panel-title]")?.textContent).toBe("Agent access for Planner");
    expect(panel.querySelector<HTMLInputElement>("[data-testid=access-control-switch]")?.hasAttribute("checked")).toBe(true);
    expect(panel.querySelector("[data-testid=access-links]")).not.toBeNull();
    expect(panel.querySelector("[data-testid=access-requests]")).not.toBeNull();
    // The other panels of the slot are closed.
    expect(el.querySelectorAll(".terminal-side-panel:not([style*='display: none'])")).toHaveLength(1);
  });

  it("an agent Terminal on a Host without Agent access: the panel gives the reason, no controls", () => {
    state.status = { ...state.status, daemonCapabilities: ["call", "term", "term.relaunch"] };
    try {
      const el = render(tab(), [info()], "access");
      expect(el.querySelector("[data-testid=access-unavailable]")?.textContent).toBe(fmt("access.menu.unavailable.unsupported"));
      expect(el.querySelector("input[role=switch]")).toBeNull();
    } finally {
      state.status = { ...state.status, daemonCapabilities: ["call", "term", "term.relaunch", "agent.control", "agent.peer", "term.rights.read"] };
    }
  });
});
