// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { DesktopUpdateState } from "../hosts/desktopUpdate";

// The Desktop update store with a mocked backend (`desktop_update_*` and the state event), the
// Desktop notice slot and the About rows.
const backend = vi.hoisted(() => ({ state: null as unknown, emit: null as null | ((s: unknown) => void), calls: [] as [string, unknown][], rejectState: false, command: "" }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async (command: string, args?: unknown) => {
  backend.calls.push([command, args]);
  if (command === "desktop_update_state") { if (backend.rejectState) throw new Error("unknown command"); return backend.state; }
  if (command === "hosts_release_channel") return "stable";
  if (command === "host_install_command") return backend.command;
  return null;
}) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async (_: string, cb: (e: { payload: unknown }) => void) => { backend.emit = s => cb({ payload: s }); return () => {}; }) }));

const base: DesktopUpdateState = {
  current: "1.6.0", channel: "stable", available: { version: "1.7.0", notes: "- faster\n- fixes", date: null }, dismissed: false,
  canSelfUpdate: true, reason: null, phase: "idle", progress: null, error: null, checking: false, lastCheckFailed: false,
};
const cmds = () => backend.calls.map(c => c[0]).filter(c => c !== "desktop_update_state" && c !== "hosts_release_channel");

let root: Root | null = null, container: HTMLElement;
const settle = () => new Promise(r => setTimeout(r, 0));
async function mount(which: "slot" | "about", state: unknown = base) {
  vi.resetModules();
  backend.state = state; backend.emit = null; backend.calls = [];
  const { DesktopNoticeSlot } = await import("./UpdateNotices");
  const { DesktopUpdateRows, ReleaseChannelRow } = await import("./SettingsView");
  const { useDesktopUpdate } = await import("../hosts/desktopUpdate");
  const Slot = () => createElement(DesktopNoticeSlot, { switching: null, desktop: useDesktopUpdate() });
  const About = () => createElement("div", null, createElement(DesktopUpdateRows, { releasePage: "https://example.test/releases" }), createElement(ReleaseChannelRow));
  container = document.createElement("div"); document.body.append(container);
  root = createRoot(container);
  await act(async () => { root!.render(createElement(which === "slot" ? Slot : About)); await settle(); });
}
const push = async (patch: Partial<DesktopUpdateState> | null) => act(async () => { backend.emit!(patch === null ? null : { ...base, ...patch }); await settle(); });
const q = <T extends Element = HTMLElement>(s: string) => container.querySelector<T>(s);
const click = async (s: string) => { const el = q(s); expect(el, s).not.toBeNull(); await act(async () => { el!.click(); await settle(); }); };

beforeEach(() => { vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true); });
afterEach(() => { act(() => root?.unmount()); container?.remove(); root = null; vi.unstubAllGlobals(); });

describe("the Desktop notice", () => {
  it("offers the update with its consequence; Update acts at once", async () => {
    await mount("slot");
    expect(q("[data-desktop-update-notice]")?.getAttribute("data-desktop-update-notice")).toBe("offer");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("xshell 1.7.0 is available");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("terminals on this computer restart right away");
    await click("[data-desktop-update-action]");
    expect(cmds()).toEqual(["desktop_update_install"]);
  });
  it("Dismiss sends the version and carries the description as title and aria-description", async () => {
    await mount("slot");
    const d = q("[data-desktop-update-dismiss]")!;
    expect(d.getAttribute("title")).toBe("Hides this version. You can still update in Settings → About; newer versions will appear here.");
    expect(d.getAttribute("aria-description")).toBe(d.getAttribute("title"));
    await click("[data-desktop-update-dismiss]");
    expect(backend.calls[backend.calls.length - 1]).toEqual(["desktop_update_dismiss", { version: "1.7.0" }]);
  });
  it("follows the state event: gone when dismissed, back for a newer version", async () => {
    await mount("slot");
    await push({ dismissed: true });
    expect(q("[data-desktop-update-notice]")).toBeNull();
    await push({ dismissed: false, available: { version: "1.8.0", notes: null, date: null } });
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("xshell 1.8.0 is available");
  });
  it("without self-update it shows the manual text and only Dismiss", async () => {
    await mount("slot", { ...base, canSelfUpdate: false, reason: "unwritable" });
    expect(q("[data-desktop-update-notice]")?.getAttribute("data-desktop-update-notice")).toBe("manual");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("Allow writing to that folder to enable updates.");
    expect(q("[data-desktop-update-action]")).toBeNull();
    expect(q("[data-desktop-update-dismiss]")).not.toBeNull();
  });
  it("shows progress and no buttons while it runs, also for a dismissed version", async () => {
    await mount("slot", { ...base, dismissed: true, phase: "downloading", progress: 0.5 });
    expect(q("[data-desktop-update-progress]")?.textContent).toBe("Downloading update… 50%");
    expect(container.querySelectorAll("button")).toHaveLength(0);
    await push({ phase: "installing" });
    expect(q("[data-desktop-update-progress]")?.textContent).toBe("Installing update…");
    await push({ phase: "downloading", progress: null });
    expect(q("[data-desktop-update-progress]")?.textContent).toBe("Downloading update…");
  });
  it("shows a failure with Retry, also for a dismissed version; offline is one backend call too", async () => {
    await mount("slot", { ...base, dismissed: true, error: { kind: "offline", detail: "" } });
    expect(q("[role=alert]")?.textContent).toContain("Couldn’t reach the update server");
    await click("[data-desktop-update-retry]");
    // The backend checks, waits and installs the refreshed offer (amendment 16).
    expect(cmds()).toEqual(["desktop_update_install"]);
    backend.calls = [];
    await push({ error: { kind: "badSignature", detail: "" } });
    await click("[data-desktop-update-retry]");
    expect(cmds()).toEqual(["desktop_update_install"]);
  });
  it("shows nothing on an older backend", async () => {
    backend.rejectState = true;
    try { await mount("slot"); } finally { backend.rejectState = false; }
    expect(container.innerHTML).toBe("");
  });
  it("takes no keyboard focus: a click on its buttons does not move focus", async () => {
    await mount("slot");
    const input = document.createElement("input"); document.body.append(input); input.focus();
    expect(document.activeElement).toBe(input);
    for (const b of container.querySelectorAll("button")) {
      const down = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
      b.dispatchEvent(down);
      expect(down.defaultPrevented).toBe(true);
    }
    expect(container.querySelector("[autofocus]")).toBeNull();
    expect(document.activeElement).toBe(input);
    input.remove();
  });
});

describe("Settings → About", () => {
  it("offers the update also for a dismissed version, with the notes and a releases link", async () => {
    await mount("about", { ...base, dismissed: true });
    expect(container.textContent).toContain("xshell 1.7.0 is available");
    expect(q("[data-update-notes]")?.textContent).toContain("What’s new");
    expect(q("[data-update-notes]")?.textContent).toContain("faster");
    await click("[data-desktop-update-action]");
    expect(cmds()).toEqual(["desktop_update_install"]);
    await click("[data-releases-open]");
    expect(backend.calls[backend.calls.length - 1]).toEqual(["open_url", { url: "https://example.test/releases" }]);
  });
  it("Check now asks the backend, and waits while a check runs", async () => {
    await mount("about", { ...base, available: null });
    expect(container.textContent).toContain("Up to date");
    expect(q("[data-update-notes]")).toBeNull();
    await click("[data-desktop-update-check]");
    expect(cmds()).toEqual(["desktop_update_check"]);
    await push({ available: null, checking: true });
    expect(container.textContent).toContain("Checking for updates…");
    expect(q<HTMLButtonElement>("[data-desktop-update-check]")!.disabled).toBe(true);
    await push({ available: null, lastCheckFailed: true });
    expect(container.textContent).toContain("Couldn’t check for updates");
  });
  it("shows the manual text without an Update button", async () => {
    await mount("about", { ...base, canSelfUpdate: false, reason: "not-appimage" });
    expect(q("[data-desktop-update-action]")).toBeNull();
    expect(q("[data-desktop-update-consequence]")?.textContent).toContain("run the installer command from get.xshell.sh");
  });
  it("not-installed (zip copy on Windows) shows the Windows text and the copyable PowerShell command", async () => {
    backend.command = "irm https://get.xshell.sh/install.ps1 | iex";
    await mount("about", { ...base, canSelfUpdate: false, reason: "not-installed" });
    const t = q("[data-desktop-update-consequence]")?.textContent ?? "";
    expect(t).toContain("Run the PowerShell command below once");
    expect(t).toContain("install.ps1");
    await push({ canSelfUpdate: false, reason: "not-installed" });
    await mount("slot", { ...base, canSelfUpdate: false, reason: "not-installed" });
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("Run the PowerShell command below once");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("install.ps1");
    expect(q("[data-desktop-update-action]")).toBeNull();
  });
  it("the offer's consequence follows the platform of this Desktop", async () => {
    await mount("slot");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("terminals on this computer restart right away");
    act(() => root?.unmount()); container.remove(); root = null;
    vi.stubGlobal("navigator", { userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)" });
    await mount("slot");
    expect(q("[data-desktop-update-notice]")?.textContent).toContain("All terminals on this computer end and reopen as new shells");
  });
  it("last-update-not-installed shows its own sentence and does not claim nothing was changed", async () => {
    await mount("slot", { ...base, error: { kind: "failed", detail: "last-update-not-installed" } });
    const t = q("[data-desktop-update-notice]")?.textContent ?? "";
    expect(t).toContain("The last update was not installed. xshell is still on the earlier version.");
    expect(t).not.toContain("Nothing was changed");
    expect(t).not.toContain("last-update-not-installed");
  });
  it("shows progress while running, with no Update, and locks the channel selector", async () => {
    await mount("about", { ...base, phase: "downloading", progress: 0.25 });
    expect(container.textContent).toContain("Downloading update… 25%");
    expect(q("[data-desktop-update-action]")).toBeNull();
    expect(q<HTMLButtonElement>("[data-desktop-update-check]")!.disabled).toBe(true);
    expect(q<HTMLSelectElement>("[data-release-channel]")!.disabled).toBe(true);
    await push({ phase: "idle" });
    expect(q<HTMLSelectElement>("[data-release-channel]")!.disabled).toBe(false);
  });
  it("shows an error with Retry in place of Update", async () => {
    await mount("about", { ...base, error: { kind: "failed", detail: "disk full" } });
    expect(container.textContent).toContain("Details: disk full");
    expect(q("[data-desktop-update-action]")).toBeNull();
    await click("[data-desktop-update-retry]");
    expect(cmds()).toEqual(["desktop_update_install"]);
  });
  it("renders no Desktop update rows on an older backend", async () => {
    backend.rejectState = true;
    try { await mount("about"); } finally { backend.rejectState = false; }
    expect(q("[data-desktop-update-row]")).toBeNull();
  });
});
