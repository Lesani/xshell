// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HostStatus } from "../hosts/types";

// The Hosts Update Notice with the real registry, the real `hostUpdates` store (so "Update all"
// is a real AllRun that calls `host_upgrade` and waits for the status) and the real skipped
// versions store. settings.json is one map that outlives the modules: `mount()` loads
// everything anew, as a Desktop restart does.
const disk = vi.hoisted(() => ({ settings: new Map<string, unknown>() }));
const native = vi.hoisted(() => ({ upgrade: null as null | ((host: string) => Promise<unknown>), desktop: null as unknown }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async (command: string, args?: { host?: string }) => {
  switch (command) {
    case "desktop_update_state": return native.desktop;
    case "hosts_available": return { sequence: 0, hosts: [] };
    case "hosts_status": return [];
    case "host_upgrade": return native.upgrade ? native.upgrade(args!.host!) : null;
    default: return null;
  }
}) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({
  get: async (key: string) => disk.settings.get(key) ?? null,
  set: async (key: string, value: unknown) => { disk.settings.set(key, JSON.parse(JSON.stringify(value))); },
}) }));

const A = { id: "h_aaaaaaaa", name: "box-a", sshTarget: "a" }, B = { id: "h_bbbbbbbb", name: "box-b", sshTarget: "b" }, C = { id: "h_cccccccc", name: "box-c", sshTarget: "c" };
const offered = (host: string, version = "1.7.0", patch: Partial<HostStatus> = {}): HostStatus => ({ host, status: "upgrade-pending", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0", protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 1, configGeneration: 0, linkGeneration: 1, updateAction: "update", updateSource: "release", updateVersion: version, ...patch });
const healthy = (host: string, version = "1.7.0", linkGeneration = 2): HostStatus => ({ ...offered(host), status: "connected", updateAction: null, updateSource: null, updateVersion: null, daemonVersion: version, linkGeneration });

let mounted: { unmount: () => void }[] = [];
async function mount(status: HostStatus[], { settings = false, local = false } = {}) {
  vi.resetModules();
  const { act, createElement, Fragment } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { registry } = await import("../hosts/registry");
  const { hostUpdates } = await import("../hosts/hostUpdate");
  const { UpdateNotices } = await import("./UpdateNotices");
  const { HostUpdateAll, HostUpdateConfirmation } = await import("./HostUpdateAction");
  const { invoke } = await import("@tauri-apps/api/core");
  vi.mocked(invoke).mockClear();
  await registry.init([A, B, C]);
  if (local) await registry.setLocal(true);
  const container = document.createElement("div"); document.body.append(container);
  const root = createRoot(container);
  const settle = () => new Promise(r => setTimeout(r, 0));
  const m = {
    container, registry, hostUpdates, invoke: vi.mocked(invoke), act,
    q: <T extends Element = HTMLElement>(selector: string) => container.querySelector<T>(selector),
    text: (selector: string) => container.querySelector(selector)?.textContent ?? null,
    rows: () => [...container.querySelectorAll("[data-update-row]")].map(r => r.getAttribute("data-update-row")),
    push: async (...next: HostStatus[]) => { await act(async () => { for (const s of next) registry.applyStatus(s); await settle(); }); },
    click: async (selector: string) => {
      const el = container.querySelector<HTMLElement>(selector);
      expect(el, selector).not.toBeNull();
      await act(async () => { el!.click(); await settle(); });
    },
    unmount: () => { act(() => root.unmount()); container.remove(); registry._dispose(); },
  };
  await act(async () => {
    root.render(createElement(Fragment, null,
      createElement(HostUpdateConfirmation),
      settings ? createElement("div", { "data-settings": true }, createElement(HostUpdateAll, { hosts: [A, B, C] })) : null,
      createElement(UpdateNotices)));
    await settle();
  });
  await m.push(...status);
  mounted.push(m);
  return m;
}

beforeEach(() => { vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true); disk.settings.clear(); native.upgrade = null; native.desktop = null; });
afterEach(() => { for (const m of mounted) m.unmount(); mounted = []; vi.unstubAllGlobals(); });

describe("the Hosts Update Notice", () => {
  it("is collapsed with a count for several machines, and names a single machine", async () => {
    const m = await mount([offered(A.id), offered(B.id), healthy(C.id)]);
    expect(m.q("[data-update-notices]")?.getAttribute("role")).toBe("region");
    expect(m.q("[data-update-notices]")?.getAttribute("aria-label")).toBe("Machine updates");
    expect(m.text("[data-hosts-notice-count]")).toBe("2 machines have an update");
    expect(m.text("[data-update-all]")).toBe("Update all (2)");
    expect(m.q("[data-update-fold]")?.getAttribute("aria-expanded")).toBe("false");
    expect(m.rows()).toEqual([]);
    await m.click("[data-update-fold]");
    expect(m.rows()).toEqual([A.id, B.id]);
    expect(m.text(`[data-update-row="${A.id}"]`)).toContain("From 1.6.0 to 1.7.0");
    // A machine whose xshell app is older than its Daemon is updated from the app's version.
    await m.push(offered(A.id, "1.7.0", { installedDesktopVersion: "1.5.0", updateIncludesDesktop: true }));
    expect(m.text(`[data-update-row="${A.id}"]`)).toContain("From 1.5.0 to 1.7.0");
    await m.push(offered(A.id));

    await m.push(healthy(B.id));
    expect(m.rows()).toEqual([A.id]);
    expect(m.q("[data-update-fold]")).toBeNull();
    expect(m.q("[data-update-all]")).toBeNull();
    expect(m.text(`[data-update-row="${A.id}"]`)).toBe("box-aFrom 1.6.0 to 1.7.0Update");
    const dismiss = m.q<HTMLButtonElement>("[data-update-dismiss]")!;
    expect(dismiss.title).toMatch(/^Hides these versions/);
    expect(dismiss.getAttribute("aria-description")).toBe(dismiss.title);
  });

  it("keeps its fold state across re-renders", async () => {
    const m = await mount([offered(A.id), offered(B.id)]);
    await m.click("[data-update-fold]");
    await m.push(offered(A.id, "1.7.1"), offered(C.id));
    expect(m.rows()).toEqual([A.id, B.id, C.id]);
    expect(m.q("[data-update-fold]")?.getAttribute("aria-expanded")).toBe("true");
    await m.click("[data-update-fold]");
    await m.push(offered(B.id, "1.7.1"));
    expect(m.rows()).toEqual([]);
  });

  it("Dismiss skips every listed target, persisted, and returns only for something new", async () => {
    const first = await mount([offered(A.id), offered(B.id)]);
    await first.click("[data-update-dismiss]");
    expect(first.q("[data-update-notices]")).toBeNull();
    expect(disk.settings.get("update_skipped_versions")).toEqual({ [A.id]: "release:1.7.0", [B.id]: "release:1.7.0" });
    first.unmount(); mounted = [];
    const second = await mount([offered(A.id), offered(B.id)]);
    expect(second.q("[data-update-notices]")).toBeNull();
    await second.push(offered(C.id));
    expect(second.rows()).toEqual([C.id]);
    await second.push(offered(B.id, "1.8.0"));
    expect(second.text("[data-hosts-notice-count]")).toBe("2 machines have an update");
  });

  it("Update all asks to confirm exactly the listed machines", async () => {
    // A skipped target, a Desktop-owned machine: not listed, not in the confirmation.
    disk.settings.set("update_skipped_versions", { [C.id]: "release:1.7.0" });
    const m = await mount([offered(A.id), offered(B.id), offered(C.id)]);
    await m.push({ ...offered("h_dddddddd"), updateUnavailable: "desktop-owned" });
    await m.click("[data-update-all]");
    expect(m.text(".host-confirm-panel .host-confirm-body")).toMatch(/This updates 2 machines.* box-a, box-b$/);
    expect(m.q<HTMLButtonElement>("[data-update-dismiss]")!.disabled).toBe(true);
    await m.click(".host-confirm-panel .btn-ghost");
    expect(m.q<HTMLButtonElement>("[data-update-dismiss]")!.disabled).toBe(false);
    expect(m.invoke.mock.calls.some(([c]) => c === "host_upgrade")).toBe(false);
  });

  it("runs Update all: pending, running, results, then Close; a failure stays as a row with Retry", async () => {
    const m = await mount([offered(A.id), offered(B.id)]);
    const answers = new Map<string, () => void>();
    native.upgrade = host => new Promise<void>((resolve, reject) => answers.set(host, host === B.id ? () => reject({ message: "offline: deadline reached" }) : resolve));
    await m.click("[data-update-all]");
    await m.click(".host-confirm-panel .btn-primary");
    await m.click("[data-update-fold]");
    expect(m.text("[data-hosts-notice-count]")).toBe("Updating machines · 0 of 2 done");
    expect([...m.container.querySelectorAll("[data-update-run] span")].map(s => s.textContent)).toEqual(["box-a: Downloading update…", "box-b: Waiting to update…"]);
    expect(m.q<HTMLButtonElement>("[data-update-dismiss]")!.disabled).toBe(true);
    expect(m.q("[data-update-run-close]")).toBeNull();
    expect(m.invoke.mock.calls.filter(([c]) => c === "host_upgrade").map(([, a]) => (a as { host: string }).host)).toEqual([A.id]);
    // box-a comes back on the release.
    await m.act(async () => { answers.get(A.id)!(); });
    await m.push(healthy(A.id));
    expect(m.text("[data-hosts-notice-count]")).toBe("Updating machines · 1 of 2 done");
    expect(m.text("[data-update-run]")).toContain("box-a: Updated to 1.7.0.");
    expect(m.invoke.mock.calls.filter(([c]) => c === "host_upgrade").map(([, a]) => (a as { host: string }).host)).toEqual([A.id, B.id]);
    await m.act(async () => { answers.get(B.id)!(); await new Promise(r => setTimeout(r, 0)); });
    expect(m.text("[data-hosts-notice-count]")).toBe("Updating machines · 2 of 2 done");
    expect(m.text("[data-update-run]")).toContain("box-b is offline.");
    expect([...m.container.querySelectorAll("[data-update-run] span")].every(s => /box-[ab]/.test(s.textContent ?? ""))).toBe(true);
    await m.click("[data-update-run-close]");
    expect(m.hostUpdates.getSnapshot().all).toBeNull();
    // After Close: box-b is an ordinary failed row with Retry.
    expect(m.rows()).toEqual([B.id]);
    expect(m.text(`[data-update-row="${B.id}"] [role=alert]`)).toContain("box-b is offline.");
    expect(m.text(`[data-update-row="${B.id}"] [data-update-action]`)).toBe("Retry");
    await m.click("[data-update-action]");
    expect(m.hostUpdates.getSnapshot().confirmation?.host.id).toBe(B.id);
  });

  it("prefixes a run line whose sentence does not name its machine, also for a machine called xshell", async () => {
    const m = await mount([offered(A.id), offered(B.id)]);
    const noBuild = "This xshell cannot update this type of machine. Update xshell directly on that machine.";
    native.upgrade = () => Promise.reject({ message: noBuild });
    // The run names its machines as they were queued: box-a's row is called "xshell" here.
    m.act(() => m.hostUpdates.askAll([{ host: { id: A.id, name: "xshell" }, status: m.registry.getStatus(A.id) }, { host: { id: "h_gone", name: "box-z" }, status: undefined }]));
    await m.act(async () => { await m.hostUpdates.confirmAll(); });
    await m.click("[data-update-fold]");
    expect([...m.container.querySelectorAll("[data-update-run] span")].map(s => s.textContent)).toEqual([`xshell: ${noBuild}`, "box-z is offline. Try updating it when it is online."]);
  });

  it("shows a run started in Settings", async () => {
    const m = await mount([offered(A.id), healthy(B.id), healthy(C.id)], { settings: true });
    native.upgrade = () => new Promise(() => {});
    await m.click("[data-settings] button");
    await m.click(".host-confirm-panel .btn-primary");
    expect(m.text("[data-hosts-notice-count]")).toBe("Updating machines · 0 of 1 done");
    expect(m.text("[data-update-run]")).toBe("box-a: Downloading update…");
    expect(m.q("[data-update-all]")).toBeNull();
    expect(m.invoke.mock.calls.filter(([c]) => c === "host_upgrade")).toHaveLength(1);
  });

  it("Retry asks to confirm the failed machine's update", async () => {
    const m = await mount([offered(A.id, "1.7.0", { lastError: "stage failed", errorHint: "update-failed" })]);
    expect(m.text("[role=alert]")).toContain("box-a hasn't reconnected after the update.");
    expect(m.text("[role=alert]")).not.toContain("stage failed");
    await m.click("[data-update-action]");
    expect(m.q(".host-confirm-panel")).not.toBeNull();
    // Dismiss acknowledges the failure for this window and skips its target.
    await m.click(".host-confirm-panel .btn-ghost");
    await m.click("[data-update-dismiss]");
    expect(m.q("[data-update-notices]")).toBeNull();
  });

  it("takes no focus on mount, and its buttons keep focus where it was", async () => {
    const terminal = document.createElement("textarea"); document.body.append(terminal); terminal.focus();
    expect(document.activeElement).toBe(terminal);
    const m = await mount([offered(A.id), offered(B.id)]);
    expect(document.activeElement).toBe(terminal);
    await m.click("[data-update-fold]");
    for (const selector of ["[data-update-fold]", "[data-update-dismiss]", "[data-update-all]", "[data-update-action]"]) {
      const event = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
      m.q(selector)!.dispatchEvent(event);
      expect(event.defaultPrevented, selector).toBe(true);
    }
    expect(m.q("[role=alertdialog]")).toBeNull();
    expect(m.q("[autofocus]")).toBeNull();
    expect(document.activeElement).toBe(terminal);
    terminal.remove();
  });

  it("shows the Local Host's switching line, with no controls", async () => {
    const m = await mount([], { local: true });
    expect(m.q("[data-update-notices]")).toBeNull();
    await m.push(offered("local", "1.7.0", { phase: "preparing" }));
    expect(m.text("[data-local-switching]")).toBe("Sending update…");
    await m.push(offered("local", "1.7.0", { phase: "upgrading" }));
    expect(m.text("[data-local-switching]")).toBe("Restarting…");
    expect(m.q("[data-update-notices] button")).toBeNull();
    // The Local Host is never in the Hosts notice.
    await m.push(offered("local"));
    expect(m.q("[data-update-notices]")).toBeNull();
  });
});

describe("the Desktop notice in the column", () => {
  const desktop = { current: "1.6.0", channel: "stable", available: { version: "1.7.0", notes: null, date: null }, dismissed: false, canSelfUpdate: true, reason: null, phase: "idle", progress: null, error: null, checking: false, lastCheckFailed: false };
  it("sits above the Hosts notice; Update calls the backend and nothing takes focus", async () => {
    native.desktop = desktop;
    const m = await mount([offered(A.id)]);
    const children = [...m.q("[data-update-notices]")!.children].map(c => c.hasAttribute("data-desktop-update-notice") ? "desktop" : c.hasAttribute("data-hosts-notice") ? "hosts" : "other");
    expect(children).toEqual(["desktop", "hosts"]);
    const before = document.activeElement;
    m.invoke.mockClear();
    await m.click("[data-desktop-update-action]");
    expect(m.invoke.mock.calls.map(c => c[0])).toEqual(["desktop_update_install"]);
    expect(document.activeElement).toBe(before);
  });
  it("a failure has Retry (one backend call, also after offline) and Dismiss beside it; nothing takes focus", async () => {
    native.desktop = { ...desktop, error: { kind: "offline", detail: "x" } };
    const m = await mount([]);
    expect(m.q("[data-desktop-update-notice=failed]")).not.toBeNull();
    const before = document.activeElement;
    m.invoke.mockClear();
    await m.click("[data-desktop-update-retry]");
    expect(m.invoke.mock.calls.map(c => c[0])).toEqual(["desktop_update_install"]);
    m.invoke.mockClear();
    await m.click("[data-desktop-update-dismiss]");
    expect(m.invoke.mock.calls).toEqual([["desktop_update_dismiss", { version: "1.7.0" }]]);
    expect(document.activeElement).toBe(before);
    // With nothing on offer the failure is still dismissable (by the running version).
    native.desktop = { ...desktop, available: null, error: { kind: "failed", detail: "x" } };
    const none = await mount([]);
    none.invoke.mockClear();
    await none.click("[data-desktop-update-dismiss]");
    expect(none.invoke.mock.calls).toEqual([["desktop_update_dismiss", { version: "1.6.0" }]]);
  });
  it("a running update has no Dismiss", async () => {
    native.desktop = { ...desktop, phase: "downloading", progress: 0.5 };
    const m = await mount([]);
    expect(m.q("[data-desktop-update-notice=running]")).not.toBeNull();
    expect(m.q("[data-desktop-update-dismiss]")).toBeNull();
  });
  it("is the only notice when no machine has an update; with nothing on offer there is no column", async () => {
    native.desktop = desktop;
    const m = await mount([]);
    expect(m.q("[data-desktop-update-notice]")).not.toBeNull();
    expect(m.q("[data-hosts-notice]")).toBeNull();
    const none = await mount([healthy(B.id)]);
    expect(none.q("[data-update-notices]")).not.toBeNull();
    native.desktop = { ...desktop, available: null };
    const empty = await mount([]);
    expect(empty.q("[data-update-notices]")).toBeNull();
  });
});
