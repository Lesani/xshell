// @vitest-environment happy-dom
import { act, Profiler, StrictMode, useState, useSyncExternalStore } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegistrySnapshot } from "../hosts/registry";
import type { HostStatus } from "../hosts/types";
import type { Tab } from "../types";
import { useOpenTabsPersistence } from "../tabs/openTabsPersistence";
import { NO_MIGRATION } from "../hosts/localMigration";
import { TabBar } from "./TabBar";
import { AGENT_IDS, type AgentId } from "../agents";
import { invoke } from "@tauri-apps/api/core";
import { readFileSync } from "node:fs";

const settingsStore = vi.hoisted(() => ({ set: vi.fn(), save: vi.fn() }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: vi.fn(async () => settingsStore) }));
const store = vi.hoisted(() => ({ snap: null as unknown as RegistrySnapshot, listeners: new Set<() => void>() }));
vi.mock("../hosts/registry", async original => ({ ...await original<typeof import("../hosts/registry")>(), registry: {
  dataHost: (id: string | undefined) => id === "local" ? undefined : id,
  getSnapshot: () => store.snap, subscribe: (listener: () => void) => { store.listeners.add(listener); return () => { store.listeners.delete(listener); }; }, getStatus: (host: string) => store.snap.status[host],
} }));
vi.mock("../hosts/useHosts", () => ({ useHostsSnapshot: () => useSyncExternalStore(listener => { store.listeners.add(listener); return () => { store.listeners.delete(listener); }; }, () => store.snap) }));
vi.mock("../tabs/localAgentStatus", () => ({ useLocalAgentStatuses: () => new Map(), localAgentStatus: { completionOf: () => undefined } }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({}) }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(), Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
const status: HostStatus = { host: "local", status: "connected", phase: null, lastError: null, errorHint: null, daemonVersion: "1.5.0", desktopVersion: "1.5.0", protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, configGeneration: 2, daemonCapabilities: ["term.custom-title"] };
let root: Root, container: HTMLDivElement;
let tabs: Tab[], props: Parameters<typeof TabBar>[0];
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  Element.prototype.scrollIntoView = vi.fn();
  settingsStore.set.mockReset().mockResolvedValue(undefined); settingsStore.save.mockReset().mockResolvedValue(undefined);
  vi.mocked(invoke).mockReset().mockResolvedValue(undefined);
  tabs = [{ id: "tab", type: "terminal", title: "Auto agent", customTitle: "Shared agent", projectName: "Project", projectPath: "/p", terminal: "uuid" }, { id: "shell", type: "terminal", title: "Bash", customTitle: "Shared shell", shellMode: "raw", terminal: "shell-uuid", projectName: "Project", projectPath: "/p" }];
  store.snap = { configs: [], available: [], status: { local: { ...status } }, live: { local: tabs.map(t => ({ terminal: t.terminal!, meta: { title: t.title, customTitle: t.customTitle }, spec: { cwd: "/p" }, createdAtMs: 0, pid: 1, exitCode: null })) }, agents: {}, epochs: {} };
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  props = { tabs, entries: tabs.map(tab => ({ kind: "tab", id: tab.id, tab })), closingTabIds: new Set(), activeTabId: "tab", selectedProject: null, hoveredProjectKey: null, linkedProjectKey: null, activeTabProject: null, openSessionIds: new Set(), projectIcons: {}, pinnedProjects: [], sidebarCollapsed: false, defaultShell: "bash", updateAvailable: false, installedAgents: Object.fromEntries(AGENT_IDS.map(a => [a, true])) as Record<AgentId, boolean>, onExpandSidebar: vi.fn(), onSelectTab: vi.fn(), onCloseTab: vi.fn(), onReorderTabs: vi.fn(), onNewChat: vi.fn(), onNewChatInActive: vi.fn(), onNewShellInContext: vi.fn(), onOpenSession: vi.fn(), onNewShell: vi.fn(), onRenameGroup: vi.fn(), onGoHome: vi.fn(), onOpenSettings: vi.fn(), onToggleSidebar: vi.fn() };
});
afterEach(() => { act(() => root.unmount()); container.remove(); store.listeners.clear(); vi.unstubAllGlobals(); });
const render = () => act(() => root.render(<TabBar {...props} />));
const tabEl = (id = "tab") => container.querySelector<HTMLElement>(`[data-drag-id="${id}"]`)!;
const tabMain = (id = "tab") => tabEl(id).querySelector<HTMLElement>(".tab-item-main")!;
const button = (label: string) => Array.from(container.querySelectorAll("button")).find(b => b.textContent === label)!;
const context = () => act(() => { tabEl().dispatchEvent(new MouseEvent("contextmenu", { button: 2, clientX: 20, clientY: 30, bubbles: true, cancelable: true })); });
function replaceStatus(change: Partial<HostStatus>) {
  act(() => { store.snap = { ...store.snap, status: { local: { ...store.snap.status.local, ...change } } }; for (const l of store.listeners) l(); });
}

let updateLocalTabs: (update: (tabs: Tab[]) => Tab[]) => void;
function LocalNamingHarness() {
  const [localTabs, setLocalTabs] = useState(tabs);
  updateLocalTabs = setLocalTabs;
  const save = useOpenTabsPersistence({ tabs: localTabs, closing: props.closingTabIds, enabled: true, localDaemon: false, migration: NO_MIGRATION }, setLocalTabs);
  return <TabBar {...props} tabs={localTabs} entries={localTabs.map(tab => ({ kind: "tab", id: tab.id, tab }))} onSaveInProcessTitle={save} />;
}
function editDraft(value: string) {
  act(() => {
    const input = container.querySelector("[role=dialog] input")!;
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const submitName = () => act(() => { container.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })); });

describe("TabBar shared names", () => {
  it.each(["agent", "raw"])("in_process_context_menu_dialog_save_persists_without_host_update (%s)", async mode => {
    tabs = [{ id: "tab", type: "terminal", title: "Auto agent", agent: "pi", projectPath: "/p", projectName: "Project", createdAt: 123,
      ...(mode === "raw" ? { shellMode: "raw", shellId: "bash" } as const : {}) }];
    await act(async () => root.render(<StrictMode><LocalNamingHarness /></StrictMode>));
    context(); expect(button("Rename Tab…").disabled).toBe(false);
    act(() => button("Rename Tab…").click());
    expect(container.querySelector("[role=dialog]")).not.toBeNull();
    expect(container.querySelector("[role=dialog]")!.textContent).toContain("Saved on this Desktop");
    editDraft("\u2003Local 📝\u2003");
    submitName();
    expect(container.querySelector("[role=status]")?.textContent).toBe("Saving…");
    await act(async () => {});
    expect(tabEl().querySelector(".tab-item-title")?.textContent).toBe("Local 📝");
    expect(settingsStore.set).toHaveBeenLastCalledWith("open_tabs", [expect.objectContaining({ id: "tab", customTitle: "Local 📝", title: "Auto agent" })]);
    expect(settingsStore.save).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("local_migration_sync_settings");
    expect(container.querySelector("[role=dialog]")).toBeNull();
    expect(document.activeElement).toBe(tabMain());
  });
  it.each(["set", "save", "sync"] as const)("in_process_%s_failure_retains_draft_and_explicit_equal_value_retry", async stage => {
    tabs = [{ id: "tab", type: "terminal", title: "Auto", projectPath: "/p", createdAt: 123 }];
    await act(async () => root.render(<LocalNamingHarness />));
    if (stage === "sync") vi.mocked(invoke).mockRejectedValueOnce(new Error("disk fault"));
    else settingsStore[stage].mockRejectedValueOnce(new Error("disk fault"));
    context(); act(() => button("Rename Tab…").click()); editDraft("Draft");
    await act(async () => submitName());
    expect(container.querySelector("[role=alert]")?.textContent).toContain("Couldn’t confirm");
    expect(container.querySelector("input")!.value).toBe("Draft");
    expect(tabEl().textContent).toContain("Draft");
    await act(async () => {}); // background writes cannot turn a failed action into success
    expect(container.querySelector("[role=dialog]")).not.toBeNull();
    await act(async () => submitName());
    expect(container.querySelector("[role=dialog]")).toBeNull();
    context();
    vi.mocked(invoke).mockRejectedValueOnce(new Error("clear sync"));
    await act(async () => button("Use automatic name").click());
    expect(tabEl().textContent).toContain("Auto");
    expect(button("Use automatic name").disabled).toBe(false);
    await act(async () => button("Use automatic name").click());
    expect(container.querySelector("[role=dialog]")).toBeNull();
    expect(settingsStore.set.mock.calls[settingsStore.set.mock.calls.length - 1]?.[1][0]).not.toHaveProperty("customTitle");
    expect(vi.mocked(invoke).mock.calls.every(c => c[0] === "local_migration_sync_settings")).toBe(true);
  });
  it("in_process_custom_survives_title_and_session_discovery_clear_uses_latest_and_invalid_draft_never_writes", async () => {
    tabs = [{ id: "tab", type: "terminal", title: "Automatic", projectPath: "/p", createdAt: 123 }];
    await act(async () => root.render(<LocalNamingHarness />));
    context(); act(() => button("Rename Tab…").click());
    const sets = settingsStore.set.mock.calls.length;
    editDraft("📝".repeat(257)); await act(async () => submitName());
    expect(container.querySelector("[role=alert]")?.textContent).toContain("256 characters");
    expect(settingsStore.set).toHaveBeenCalledTimes(sets); expect(settingsStore.save).not.toHaveBeenCalled();
    editDraft("Local custom"); await act(async () => submitName());
    await act(async () => updateLocalTabs(tabs => tabs.map(t => ({ ...t, title: "Latest automatic", sessionId: "discovered", lastActiveAt: 999 }))));
    expect(tabEl().textContent).toContain("Local custom"); expect(tabMain().getAttribute("aria-label")).toContain("Local custom");
    context(); await act(async () => button("Use automatic name").click());
    expect(tabEl().textContent).toContain("Latest automatic");
    expect(settingsStore.set).toHaveBeenLastCalledWith("open_tabs", [expect.objectContaining({ title: "Latest automatic", sessionId: "discovered", lastActiveAt: 999 })]);
    expect(settingsStore.set.mock.calls[settingsStore.set.mock.calls.length - 1][1][0]).not.toHaveProperty("customTitle");
  });
  it.each(["closing", "replacement", "daemon"])("in_process_%s_invalidates_captured_menu_before_submit", async change => {
    tabs = [{ id: "tab", type: "terminal", title: "Auto", createdAt: 1 }];
    await act(async () => root.render(<LocalNamingHarness />)); context();
    await act(async () => {
      if (change === "closing") { props.closingTabIds = new Set(["tab"]); root.render(<LocalNamingHarness />); }
      else updateLocalTabs(tabs => [{ ...tabs[0], ...(change === "daemon" ? { terminal: "uuid" } : { createdAt: 2 }) }]);
    });
    expect(container.querySelector("[role=menu]")).toBeNull(); expect(container.querySelector("[role=dialog]")).toBeNull();
    expect(settingsStore.save).not.toHaveBeenCalled(); expect(invoke).not.toHaveBeenCalled();
  });
  it.each(["success", "failure"])("in_process_close_during_save_cannot_revive_dialog_after_late_%s", async result => {
    tabs = [{ id: "tab", type: "terminal", title: "Auto", createdAt: 1 }];
    await act(async () => root.render(<LocalNamingHarness />));
    let resolve!: () => void, reject!: (error: unknown) => void;
    settingsStore.save.mockReturnValueOnce(new Promise<void>((yes, no) => { resolve = yes; reject = no; }));
    context(); act(() => button("Rename Tab…").click()); editDraft("Pending");
    await act(async () => { submitName(); submitName(); }); expect(settingsStore.save).toHaveBeenCalledTimes(1);
    await act(async () => updateLocalTabs(() => [{ id: "replacement", type: "terminal", title: "Other", createdAt: 2 }]));
    expect(container.querySelector("[role=dialog]")).toBeNull();
    await act(async () => { if (result === "success") resolve(); else reject(new Error("late disk failure")); });
    expect(container.querySelector("[role=dialog]")).toBeNull(); expect(tabEl("replacement").textContent).toContain("Other");
    expect(settingsStore.set).toHaveBeenLastCalledWith("open_tabs", [expect.objectContaining({ id: "replacement", title: "Other" })]);
  });
  it("custom_name_shows_in_shell_and_agent_tab_tooltips_and_accessible_names", () => {
    render();
    expect(tabEl().querySelector(".tab-item-title")?.textContent).toBe("Shared agent");
    expect(tabEl("shell").querySelector(".tab-item-title")?.textContent).toBe("Shared shell");
    expect(tabMain("shell").getAttribute("aria-label")).toContain("Shared shell — Project · Bash");
    act(() => tabEl("shell").dispatchEvent(new MouseEvent("mouseover", { bubbles: true })));
    expect(container.querySelector(".tab-tooltip")?.textContent).toBe("Shared shell — Project · Bash");
  });
  it("normal_tab_context_menu_does_not_rename_group_or_start_drag_and_outside_returns_focus", () => {
    render();
    act(() => {
      tabEl().dispatchEvent(new PointerEvent("pointerdown", { button: 2, bubbles: true }));
      window.dispatchEvent(new PointerEvent("pointermove", { clientX: 100, clientY: 20 }));
      window.dispatchEvent(new PointerEvent("pointerup"));
    });
    expect(props.onReorderTabs).not.toHaveBeenCalled(); expect(container.querySelector(".tab-dragging")).toBeNull();
    context(); expect(container.querySelector("[role=menu]")?.getAttribute("aria-label")).toBe("Tab name actions");
    expect(document.activeElement).toBe(button("Rename Tab…")); expect(props.onRenameGroup).not.toHaveBeenCalled();
    act(() => document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true })));
    expect(container.querySelector("[role=menu]")).toBeNull(); expect(document.activeElement).toBe(tabMain());
  });
  it("keyboard_menu_arrows_escape_and_native_button_activation_open_dialog", () => {
    render(); tabMain().focus();
    act(() => tabMain().dispatchEvent(new KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true })));
    act(() => button("Rename Tab…").dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true })));
    expect(document.activeElement).toBe(button("Use automatic name"));
    act(() => button("Use automatic name").dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true, cancelable: true })));
    expect(document.activeElement).toBe(button("Rename Tab…"));
    act(() => button("Rename Tab…").dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
    expect(container.querySelector("[role=menu]")).toBeNull(); expect(document.activeElement).toBe(tabMain());
    context(); expect(button("Rename Tab…").tagName).toBe("BUTTON"); act(() => button("Rename Tab…").click());
    expect(container.querySelector("input")!.value).toBe("Shared agent");
    act(() => button("Cancel").click()); expect(document.activeElement).toBe(tabMain()); expect(invoke).not.toHaveBeenCalled();
  });
  it.each([
    { userAgent: "Linux", modifier: "ctrlKey" },
    { userAgent: "Macintosh", modifier: "metaKey" },
  ] as const)("Quick_Actions_shortcut_preserves_naming_focus_and_resumes_after_close ($modifier)", ({ userAgent, modifier }) => {
    vi.stubGlobal("navigator", { userAgent });
    const shortcut = (target: Element) => act(() => {
      target.dispatchEvent(new KeyboardEvent("keydown", { key: "k", [modifier]: true, bubbles: true, cancelable: true }));
    });
    const escape = (target: Element) => act(() => {
      target.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    render(); context(); act(() => button("Rename Tab…").click());
    const renameInput = container.querySelector<HTMLInputElement>("[role=dialog] input")!;
    expect(document.activeElement).toBe(renameInput);
    shortcut(renameInput);
    expect(container.querySelector(".ts-overlay")).toBeNull();
    expect(document.activeElement).toBe(renameInput);
    expect(renameInput.value).toBe("Shared agent");
    act(() => button("Cancel").click());
    shortcut(tabEl());
    let quickInput = container.querySelector<HTMLInputElement>(".ts-search-input")!;
    expect(quickInput).not.toBeNull(); expect(document.activeElement).toBe(quickInput);
    escape(quickInput);
    context();
    const menuItem = button("Rename Tab…");
    expect(document.activeElement).toBe(menuItem);
    shortcut(menuItem);
    expect(container.querySelector(".ts-overlay")).toBeNull();
    expect(document.activeElement).toBe(menuItem);
    escape(menuItem);
    expect(container.querySelector("[role=menu]")).toBeNull();
    shortcut(tabEl());
    quickInput = container.querySelector<HTMLInputElement>(".ts-search-input")!;
    expect(quickInput).not.toBeNull(); expect(document.activeElement).toBe(quickInput);
    expect(invoke).not.toHaveBeenCalled();
  });
  it("disabled_rename_explains_old_daemon_and_offline_without_local_success", () => {
    render(); replaceStatus({ daemonCapabilities: [] }); context();
    expect(button("Rename Tab…").disabled).toBe(true);
    expect(container.querySelector("[role=status]")?.textContent).toContain("Update xshell on this Host");
    replaceStatus({ status: "offline" });
    expect(container.querySelector("[role=status]")?.textContent).toContain("Connect to this Host");
    expect(tabEl().textContent).toContain("Shared agent"); expect(invoke).not.toHaveBeenCalled();
  });
  it("clear_is_explicit_pending_then_authoritative_observation_and_indeterminate_error", async () => {
    let reject!: (reason: unknown) => void;
    vi.mocked(invoke).mockReturnValue(new Promise((_, no) => { reject = no; }));
    render(); context(); act(() => button("Use automatic name").click());
    expect(invoke).toHaveBeenCalledExactlyOnceWith("host_term_update", { host: "local", terminal: "uuid", meta: { customTitle: null } });
    expect(container.querySelector("[role=status]")?.textContent).toBe("Restoring automatic name…");
    expect(tabEl().textContent).toContain("Shared agent");
    // A list may show a changed name before a response, but cannot certify the save.
    props = { ...props, tabs: [{ ...tabs[0], customTitle: undefined, title: "Latest automatic" }, tabs[1]] };
    props.entries = props.tabs.map(tab => ({ kind: "tab", id: tab.id, tab })); render();
    await act(async () => { reject({ code: "indeterminate", message: "directory sync" }); });
    expect(container.querySelector("[role=alert]")?.textContent).toContain("Couldn’t confirm");
    expect(tabEl().textContent).toContain("Latest automatic");
    expect(button("Use automatic name").disabled).toBe(false); // deliberate idempotent retry, even after observed clear
    expect(container.querySelector("input")!.value).toBe("Shared agent");
  });
  it("menu_captures_target_and_dismisses_on_reconfiguration_before_any_command", () => {
    render(); context();
    replaceStatus({ configGeneration: 3 });
    expect(container.querySelector("[role=menu]")).toBeNull();
    expect(container.querySelector("[role=dialog]")).toBeNull(); expect(invoke).not.toHaveBeenCalled();
  });
  it("clear_is_disabled_without_an_override_and_rejected_clear_can_retry_even_after_observed_removal", async () => {
    props.tabs = [{ ...tabs[0], customTitle: undefined }, tabs[1]];
    props.entries = props.tabs.map(tab => ({ kind: "tab", id: tab.id, tab })); render(); context();
    expect(button("Use automatic name").disabled).toBe(true);
    act(() => button("Rename Tab…").click());
    expect(container.querySelector("input")!.value).toBe("Auto agent");
    act(() => button("Cancel").click());
    props.tabs = tabs; props.entries = tabs.map(tab => ({ kind: "tab", id: tab.id, tab })); render(); context();
    vi.mocked(invoke).mockRejectedValueOnce({ code: "indeterminate", message: "sync" });
    await act(async () => button("Use automatic name").click());
    props.tabs = [{ ...tabs[0], customTitle: undefined }, tabs[1]];
    props.entries = props.tabs.map(tab => ({ kind: "tab", id: tab.id, tab })); render();
    expect(button("Use automatic name").disabled).toBe(false);
    await act(async () => button("Use automatic name").click());
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(vi.mocked(invoke).mock.calls[1]).toEqual(["host_term_update", { host: "local", terminal: "uuid", meta: { customTitle: null } }]);
    expect(container.querySelector("[role=dialog]")).toBeNull();
  });
  it("closing_captured_target_dismisses_dialog_and_late_failure_cannot_reopen_it", async () => {
    let reject!: (reason: unknown) => void;
    vi.mocked(invoke).mockReturnValue(new Promise((_, no) => { reject = no; }));
    render(); context(); act(() => button("Rename Tab…").click());
    act(() => container.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })));
    props = { ...props, tabs: [tabs[1]], entries: [{ kind: "tab", id: tabs[1].id, tab: tabs[1] }], activeTabId: "shell" }; render();
    expect(container.querySelector("[role=dialog]")).toBeNull();
    await act(async () => reject({ code: "remote", message: "late" }));
    expect(container.querySelector("[role=dialog]")).toBeNull(); expect(tabEl("shell").textContent).toContain("Shared shell");
  });
  it("group_right_click_still_edits_personal_group_and_home_has_no_name_menu", () => {
    props = { ...props, entries: [{ kind: "group", id: "g", group: { id: "g", name: "Personal", layout: { kind: "leaf", tabId: "tab" } } }, { kind: "tab", id: "home", tab: { id: "home", type: "home", title: "Home" } }] };
    render();
    act(() => container.querySelector(".tab-group-item")!.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true })));
    expect(container.querySelector(".tab-group-rename-input")).not.toBeNull(); expect(container.querySelector("[role=menu]")).toBeNull();
    act(() => tabEl("home").dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true })));
    expect(container.querySelector("[role=menu]")).toBeNull();
  });
});

describe("TabBar stationary leading-icon attention", () => {
  function working(agent = "pi") {
    tabs[0].agent = agent as Tab["agent"];
    store.snap.status.local.daemonCapabilities = ["agent.status", "term.completion-attention"];
    store.snap.live.local![0].agentStatus = "working";
  }
  it.each(["initials", "emoji", "image", "dot"])("rotates only the outer ring of %s identity, selected or inactive", async kind => {
    working();
    if (kind === "dot") tabs[0].projectName = "";
    if (kind === "emoji") props.projectIcons = { "/p": { icon: "🦀", color: "#123456" } };
    if (kind === "image") {
      props.projectIcons = { "/p": { icon: "img:/private/project.png" } };
      vi.mocked(invoke).mockResolvedValue("data:image/png;base64,aGVsbG8=");
    }
    await act(async () => { root.render(<TabBar {...props} />); });
    const icon = tabEl().querySelector(kind === "dot" ? ".tab-dot" : ".tab-project-icon")!;
    expect(icon.parentElement?.classList.contains("tab-attention-working")).toBe(true);
    expect(icon.className).not.toMatch(/working|linked/);
    expect(tabMain().getAttribute("aria-label")).toContain("Working");
    if (kind === "initials") expect(icon.textContent).toBe("PR");
    if (kind === "emoji") expect(icon.textContent).toBe("🦀");
    if (kind === "image") expect(icon.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,aGVsbG8=");
    props.activeTabId = "shell"; render();
    expect(tabEl().classList.contains("active")).toBe(false);
    expect(tabEl().querySelector(".tab-attention-working")).not.toBeNull();
    expect(tabEl("shell").querySelector(".tab-attention-working")).toBeNull();
  });
  it.each(["claude", "codex", "pi"])("%s working ignores read/handled; finished unread is exact; needs-you is static", agent => {
    working(agent);
    const id = "00000000-0000-4000-8000-000000000001";
    const info = store.snap.live.local![0];
    info.completionAttention = { completionId: id, inputHandled: true };
    render(); expect(tabEl().querySelector(".tab-attention-working")).not.toBeNull();
    info.agentStatus = "finished"; render(); expect(tabEl().querySelector(".tab-attention-unread")).toBeNull();
    info.completionAttention.inputHandled = false; render(); expect(tabEl().querySelector(".tab-attention-unread")).not.toBeNull();
    props.completionSeen = { [JSON.stringify(["daemon", "local", "uuid"])]: id }; render();
    expect(tabEl().querySelector(".tab-attention-unread")).toBeNull();
    props.completionSeen = {}; props.viewingIds = new Set(["tab"]); render();
    expect(tabEl().querySelector(".tab-attention-unread")).toBeNull();
    info.agentStatus = "needs-you"; render(); expect(tabEl().querySelector(".tab-attention-needs-you")).not.toBeNull();
    expect(tabMain().getAttribute("aria-label")).toContain("Needs you");
    info.agentStatus = "ended"; render(); expect(tabEl().querySelector(".tab-attention-needs-you")).toBeNull();
  });
  it("never animates stale, closing, exited or raw; preserves truthful labels and permission tooltip without decorations", () => {
    working(); tabs[0].skipPermissions = true; render();
    expect(tabMain().getAttribute("aria-label")).toContain("permission");
    replaceStatus({ status: "reconnecting" }); expect(tabEl().querySelector(".tab-attention-working")).toBeNull();
    expect(tabMain().getAttribute("aria-label")).toContain("Working (last known)");
    replaceStatus({ status: "connected" }); props.closingTabIds.add("tab"); render();
    expect(tabEl().querySelector(".tab-attention-working")).toBeNull(); props.closingTabIds.clear();
    store.snap.live.local![0].exitCode = 0; store.snap.live.local![0].agentStatus = "ended"; render();
    expect(tabMain().getAttribute("aria-label")).toContain("Ended"); expect(tabEl().querySelector(".tab-attention-working")).toBeNull();
    tabs[0].shellMode = "raw"; render(); expect(tabEl().querySelector(".tab-attention-working")).toBeNull();
    props.entries = [{ kind: "group", id: "g", group: { id: "g", name: "Group", layout: { kind: "leaf", tabId: "tab" } } }];
    render(); expect(container.querySelector(".tab-group-icon")).not.toBeNull();
    expect(container.querySelector(".tab-skip-perms-icon, .tab-agent-status, .tab-project-icon-linked, .tab-pi-working")).toBeNull();
  });
});

describe("TabBar Agent access marks", () => {
  const request = { id: "00000000-0000-4000-8000-0000000000aa", right: { kind: "control" as const }, atMs: 1 };
  it("shows Control and Links icons with tooltip lines; nothing without rights", () => {
    render();
    expect(tabEl().querySelector("[data-testid=access-mark-control], [data-testid=access-mark-links]")).toBeNull();
    store.snap.live.local![0].rights = { control: true, links: [{ target: { terminal: "shell-uuid" }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }] };
    render();
    expect(tabEl().querySelector("[data-testid=access-mark-control]")?.getAttribute("aria-label")).toBe("Holds Control");
    expect(tabEl().querySelector("[data-testid=access-mark-links]")?.getAttribute("aria-label")).toBe("Links: 1");
    expect(tabMain().getAttribute("aria-label")).toContain("Holds Control\nLinks: 1");
    expect(tabEl().querySelector(".tab-item-title")?.textContent).toBe("Shared agent");
  });
  it("a pending request rings the Tab asks-access with its tooltip, also without Agent Status; needs you wins", () => {
    store.snap.live.local![0].rights = { requests: [request] };
    render();
    expect(tabEl().querySelector(".tab-attention-asks-access")).not.toBeNull();
    expect(tabMain().getAttribute("aria-label")).toContain("Pending requests: 1");
    expect(tabMain().getAttribute("aria-label")).not.toContain("Needs you");
    store.snap.status.local.daemonCapabilities = ["agent.status"];
    store.snap.live.local![0].agentStatus = "needs-you";
    render();
    expect(tabEl().querySelector(".tab-attention-asks-access")).toBeNull();
    expect(tabEl().querySelector(".tab-attention-needs-you")).not.toBeNull();
    store.snap.live.local![0].agentStatus = "working";
    render();
    expect(tabEl().querySelector(".tab-attention-asks-access")).not.toBeNull();
  });
});

describe("TabBar: Agent access is not in the Tab menu", () => {
  it("the Tab menu has only the naming items, also for an agent Terminal whose Host supports Agent access", () => {
    props.onOpenAccess = vi.fn();
    replaceStatus({ daemonCapabilities: ["term.custom-title", "agent.control"] });
    render(); context();
    const items = Array.from(container.querySelectorAll("[role=menu] [role=menuitem]")).map(b => b.textContent);
    expect(items).toEqual(["Rename Tab…", "Use automatic name"]);
    expect(container.querySelector("[data-testid=access-menu-item]")).toBeNull();
    expect(container.querySelector("[role=menu]")?.textContent).not.toContain("Agent access");
    expect(props.onOpenAccess).not.toHaveBeenCalled();
  });
});

describe("TabBar: the marks and the close button never overlap", () => {
  // happy-dom has no layout; with the app's stylesheet it computes the cascade. A close button
  // positioned on top of the Tab (absolute) covered the marks: a real click closed the Tab.
  it("the close button has its own slot after the marks, in the Tab's row, in every Tab state", () => {
    const style = document.createElement("style");
    style.textContent = readFileSync(`${process.cwd()}/src/App.css`, "utf8");
    document.head.append(style);
    try {
      props.onOpenAccess = vi.fn();
      store.snap.live.local![0].rights = { control: true, links: [{ target: { terminal: "shell-uuid" }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }], requests: [{ id: "00000000-0000-4000-8000-0000000000aa", right: { kind: "control" as const }, atMs: 1 }] };
      for (const active of ["tab", "shell"]) {
        props.activeTabId = active;
        render();
        for (const id of ["tab", "shell"]) {
          const el = tabEl(id);
          const close = el.querySelector<HTMLElement>(".tab-item-close")!;
          const kids = Array.from(el.children).filter(c => !c.classList.contains("tab-drop-line"));
          expect(kids[kids.length - 1]).toBe(close);
          for (const c of kids) {
            const pos = getComputedStyle(c).position;
            expect(pos === "absolute" || pos === "fixed", `${c.className} is ${pos}`).toBe(false);
          }
          expect(getComputedStyle(close).flexShrink).toBe("0");
          const marks = el.querySelector("[data-testid=access-marks-button]");
          if (id === "tab") {
            expect(marks?.parentElement).toBe(el);
            expect(kids.indexOf(marks!)).toBe(kids.length - 2);
            expect(getComputedStyle(marks!).flexShrink).toBe("0");
            expect(el.querySelector("[data-access-ring]")?.parentElement).toBe(el);
            // The title is what gives up width.
            expect(getComputedStyle(el.querySelector(".tab-item-main")!).minWidth).toMatch(/^0(px)?$/);
          }
        }
      }
    } finally { style.remove(); }
  });
});

describe("TabBar: marks open the Agent access panel", () => {
  const request = { id: "00000000-0000-4000-8000-0000000000aa", right: { kind: "control" as const }, atMs: 1 };
  it("a click on the Control or Links mark opens it for that Tab, without the Tab's own click", () => {
    const openAccess = vi.fn();
    props.onOpenAccess = openAccess;
    store.snap.live.local![0].rights = { control: true, links: [{ target: { terminal: "shell-uuid" }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }] };
    render();
    act(() => tabEl().querySelector<HTMLElement>("[data-testid=access-mark-links]")!.click());
    expect(openAccess).toHaveBeenCalledWith("tab");
    expect(props.onSelectTab).not.toHaveBeenCalled();
  });
  it("a click on the request ring opens it; without a request the ring is the Tab's own", () => {
    const openAccess = vi.fn();
    props.onOpenAccess = openAccess;
    render();
    expect(tabEl().querySelector("[data-access-ring]")).toBeNull();
    store.snap.live.local![0].rights = { requests: [request] };
    render();
    act(() => tabEl().querySelector<HTMLElement>("[data-access-ring]")!.click());
    expect(openAccess).toHaveBeenCalledWith("tab");
    expect(props.onSelectTab).not.toHaveBeenCalled();
  });  it("the marks and the ring are real buttons beside the Tab's own button, named by the summary", () => {
    props.onOpenAccess = vi.fn();
    store.snap.live.local![0].rights = { control: true, links: [{ target: { terminal: "shell-uuid" }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }], requests: [request] };
    render();
    const marks = tabEl().querySelector<HTMLElement>("[data-testid=access-marks-button]")!;
    const ring = tabEl().querySelector<HTMLElement>("[data-access-ring]")!;
    for (const b of [marks, ring]) {
      expect(b.tagName).toBe("BUTTON");
      expect(b.getAttribute("aria-label")).toBe("Agent access · Holds Control · Links: 1 · Pending requests: 1");
      expect(b.closest("[role=button]")).toBeNull();
      expect(b.querySelector("button, [role=button], [tabindex]")).toBeNull();
      expect(b.getAttribute("aria-hidden")).toBeNull();
    }
    expect(tabMain().querySelector("button, [role=button]")).toBeNull();
    // Keyboard: Tab reaches them (focusable buttons); Enter and Space are the native activation.
    marks.focus(); expect(document.activeElement).toBe(marks);
    act(() => { marks.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true })); marks.click(); });
    expect(props.onOpenAccess).toHaveBeenCalledWith("tab");
    expect(props.onSelectTab).not.toHaveBeenCalled();
  });
});

describe("Project ordering pointer gaps", () => {
  const rect = { left: 300, top: 0, width: 100, height: 30, right: 400, bottom: 30, x: 300, y: 0, toJSON() {} };
  function fixture() {
    tabs = [
      { id: "a", type: "terminal", title: "a", projectPath: "/p" },
      { id: "b", type: "terminal", title: "b", projectPath: "/p" },
      { id: "c", type: "terminal", title: "c", projectPath: "/q" },
      { id: "d", type: "terminal", title: "d", projectPath: "/q" },
    ];
    props = { ...props, tabs, entries: tabs.map(tab => ({ kind: "tab", id: tab.id, tab })), groupTabsByProject: true };
    render();
  }
  function down(id: string) { act(() => { tabEl(id).dispatchEvent(new PointerEvent("pointerdown", { button: 0, bubbles: true, clientX: 10, clientY: 10 })); }); }
  function move(target: string, x: number) {
    vi.spyOn(tabEl(target), "getBoundingClientRect").mockReturnValue(rect);
    document.elementFromPoint = vi.fn(() => tabEl(target));
    act(() => { window.dispatchEvent(new PointerEvent("pointermove", { clientX: x, clientY: 10 })); });
  }
  function up(type = "pointerup") { act(() => { window.dispatchEvent(new PointerEvent(type)); }); }
  function result() { const calls = vi.mocked(props.onReorderTabs).mock.calls; return calls[calls.length - 1]?.[0].map(t => t.id); }
  it.each([
    ["a", "b", 390, ["b", "a", "c", "d"]],
    ["a", "c", 390, ["c", "d", "a", "b"]],
    ["d", "a", 310, ["c", "d", "a", "b"]],
    ["c", "a", 390, ["a", "b", "c", "d"]],
  ])("pointer midpoint/source-removal from %s to %s (%s)", (source, target, x, expected) => {
    fixture(); down(source as string); move(target as string, x as number); up(); expect(result()).toEqual(expected);
  });
  it("previews the actual whole-block destination rather than a gap inside the target Project", () => {
    fixture(); down("a"); move("c", 390);
    expect(tabEl("d").querySelector(".tab-drop-line-after")).not.toBeNull();
    expect(tabEl("c").querySelector(".tab-drop-line-after")).toBeNull();
    expect(tabEl("d").querySelector(".tab-drop-line-before")).toBeNull();
    up(); expect(result()).toEqual(["c", "d", "a", "b"]);
    down("d"); move("b", 310);
    expect(tabEl("a").querySelector(".tab-drop-line-before")).not.toBeNull();
    expect(tabEl("a").querySelector(".tab-drop-line-after")).toBeNull();
    expect(tabEl("b").querySelector(".tab-drop-line-before")).toBeNull();
    up(); expect(result()).toEqual(["c", "d", "a", "b"]);
  });
  it("keeps raw entry-gap previews for off-mode and within-block moves", () => {
    fixture(); props = { ...props, groupTabsByProject: false }; render();
    down("a"); move("c", 390);
    expect(tabEl("c").querySelector(".tab-drop-line-after")).not.toBeNull();
    expect(tabEl("d").querySelector(".tab-drop-line-before")).not.toBeNull();
    expect(tabEl("d").querySelector(".tab-drop-line-after")).toBeNull();
    up(); expect(result()).toEqual(["b", "c", "a", "d"]);
    props = { ...props, groupTabsByProject: true }; render();
    down("a"); move("b", 390);
    expect(tabEl("b").querySelector(".tab-drop-line-after")).not.toBeNull();
    expect(tabEl("c").querySelector(".tab-drop-line-before")).not.toBeNull();
    up(); expect(result()).toEqual(["b", "a", "c", "d"]);
  });
  it("off-mode moves just one atomic entry; pointercancel and changed entries cancel; outside clears a prior gap", () => {
    fixture(); props = { ...props, groupTabsByProject: false }; render();
    down("a"); move("c", 390); up(); expect(result()).toEqual(["b", "c", "a", "d"]);
    vi.mocked(props.onReorderTabs).mockClear();
    down("a"); move("c", 390); up("pointercancel"); expect(props.onReorderTabs).not.toHaveBeenCalled();
    down("a"); move("c", 390);
    props = { ...props, entries: props.entries.slice(1), tabs: tabs.slice(1) }; render(); up();
    expect(props.onReorderTabs).not.toHaveBeenCalled(); expect(container.querySelector(".tab-dragging")).toBeNull();
    down("b"); move("c", 390); document.elementFromPoint = vi.fn(() => null);
    act(() => { window.dispatchEvent(new PointerEvent("pointermove", { clientX: 500, clientY: 500 })); }); up();
    expect(props.onReorderTabs).not.toHaveBeenCalled();
  });
  it("mixed Group is an opaque entry, not a leaf-index source; single-Project Group moves with its block", async () => {
    const { tabBarEntries } = await import("../tabs/projectOrder");
    fixture();
    tabs = [...tabs, { id: "x", type: "terminal", title: "x", projectPath: "/q", groupId: "mix" }, { id: "y", type: "terminal", title: "y", projectPath: "/p", groupId: "mix" }, { id: "p1", type: "terminal", title: "p1", projectPath: "/p", groupId: "pure" }, { id: "p2", type: "terminal", title: "p2", projectPath: "/p", groupId: "pure" }];
    const group = (id: string, a: string, b: string): import("../types").Group => ({ id, name: id, layout: { kind: "split", direction: "col", ratio: .5, children: [{ kind: "leaf", tabId: a }, { kind: "leaf", tabId: b }] } });
    const { normalizeProjectTabs } = await import("../tabs/projectOrder");
    const groups = [group("mix", "x", "y"), group("pure", "p1", "p2")];
    tabs = normalizeProjectTabs(tabs, groups);
    props = { ...props, tabs, entries: tabBarEntries(tabs, groups) }; render();
    expect([...container.querySelectorAll(".tab-item[data-idx]")].map(e => e.getAttribute("data-idx"))).toEqual(["0", "1", "2", "3", "4", "5"]);
    down("pure"); move("d", 390); up();
    expect(result()).toEqual(["c", "d", "a", "b", "p1", "p2", "x", "y"]);
    vi.mocked(props.onReorderTabs).mockClear(); down("mix"); move("a", 310); up();
    expect(result()).toEqual(["x", "y", "a", "b", "p1", "p2", "c", "d"]);
  });
});

describe("TabBar attention motion", () => {
  let visibility: string | undefined;
  const completionId = "00000000-0000-4000-8000-000000000001";
  const motionPaused = () => container.querySelector(".tab-bar")!.getAttribute("data-attention-motion-paused");
  const changeVisibility = (value: string | undefined) => act(() => {
    visibility = value;
    document.dispatchEvent(new Event("visibilitychange"));
  });
  beforeEach(() => {
    vi.spyOn(window, "matchMedia").mockReturnValue({ matches: false, addEventListener() {}, removeEventListener() {} } as unknown as MediaQueryList);
    visibility = "visible";
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility as DocumentVisibilityState);
    store.snap.status.local = { ...status, daemonCapabilities: ["agent.status", "term.completion-attention"] };
    store.snap.live.local![0] = { ...store.snap.live.local![0], agentStatus: "working",
      completionAttention: { completionId, inputHandled: false } };
  });
  afterEach(() => { vi.restoreAllMocks(); });

  it("real_Working_status_drives_one_bounded_shared_phase", () => {
    vi.useFakeTimers();
    try {
      vi.spyOn(window, "matchMedia").mockReturnValue({ matches: false, addEventListener() {}, removeEventListener() {} } as unknown as MediaQueryList);
      render();
      const bar = container.querySelector<HTMLElement>(".tab-bar")!;
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("0deg");
      act(() => vi.advanceTimersByTime(100));
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("30deg");
      store.snap.live.local![0].agentStatus = "finished";
      render();
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("");
      expect(vi.getTimerCount()).toBe(0);
    } finally { vi.useRealTimers(); }
  });

  it("many_real_Working_rings_share_ten_ticks_without_React_commits_or_tick_queries", () => {
    vi.useFakeTimers();
    try {
      const other: Tab = { ...tabs[0], id: "other", terminal: "other-uuid" };
      props.tabs = [...tabs, other];
      props.entries = props.tabs.map(tab => ({ kind: "tab", id: tab.id, tab }));
      store.snap.live.local!.push({ ...store.snap.live.local![0], terminal: "other-uuid" });
      const commits = vi.fn();
      act(() => root.render(<Profiler id="TabBar" onRender={commits}><TabBar {...props} /></Profiler>));
      expect(container.querySelectorAll(".tab-attention-working")).toHaveLength(2);
      const bar = container.querySelector<HTMLElement>(".tab-bar")!;
      const write = vi.spyOn(bar.style, "setProperty");
      const query = vi.spyOn(bar, "querySelector");
      const frames = vi.spyOn(window, "requestAnimationFrame");
      commits.mockClear();
      expect(vi.getTimerCount()).toBe(1);
      act(() => vi.advanceTimersByTime(1000));
      expect(write.mock.calls).toEqual(Array.from({ length: 10 }, (_, i) => ["--tab-attention-angle", `${(i + 1) * 30}deg`]));
      expect(vi.getTimerCount()).toBe(1);
      expect(query).not.toHaveBeenCalled();
      expect(commits).not.toHaveBeenCalled();
      expect(frames).not.toHaveBeenCalled();
      for (const el of container.querySelectorAll<HTMLElement>(".tab-attention-working")) expect(el.style.length).toBe(0);
      expect(document.documentElement.style.getPropertyValue("--tab-attention-angle")).toBe("");
    } finally { vi.useRealTimers(); }
  });

  it.each(["finished", "needs-you", "stale", "closing", "exited", "raw", "group"])("rendered_Working_to_%s_stops_clock_and_reentry_resets_phase", state => {
    vi.useFakeTimers();
    try {
      render();
      const bar = container.querySelector<HTMLElement>(".tab-bar")!;
      act(() => vi.advanceTimersByTime(200));
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("60deg");
      const info = store.snap.live.local![0];
      if (state === "finished" || state === "needs-you") info.agentStatus = state;
      if (state === "stale") store.snap.status.local.status = "offline";
      if (state === "closing") props.closingTabIds.add("tab");
      if (state === "exited") info.exitCode = 0;
      if (state === "raw") tabs[0].shellMode = "raw";
      if (state === "group") props.entries = [{ kind: "group", id: "g", group: { id: "g", name: "Group", layout: { kind: "leaf", tabId: "tab" } } }];
      render();
      expect(container.querySelector(".tab-attention-working")).toBeNull();
      expect(motionPaused()).toBe("true");
      expect(vi.getTimerCount()).toBe(0);
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("");
      if (state === "finished") expect(tabEl().querySelector(".tab-attention-unread")).not.toBeNull();
      if (state === "needs-you") expect(tabEl().querySelector(".tab-attention-needs-you")).not.toBeNull();
      const write = vi.spyOn(bar.style, "setProperty");
      act(() => vi.advanceTimersByTime(5000));
      expect(write).not.toHaveBeenCalled();
      info.agentStatus = "working"; info.exitCode = null;
      store.snap.status.local.status = "connected";
      props.closingTabIds.clear(); delete tabs[0].shellMode;
      props.entries = tabs.map(tab => ({ kind: "tab", id: tab.id, tab }));
      render();
      expect(bar.style.getPropertyValue("--tab-attention-angle")).toBe("0deg");
      expect(vi.getTimerCount()).toBe(1);
    } finally { vi.useRealTimers(); }
  });

  it("working_ring_pauses_only_on_positive_document_hidden", () => {
    render();
    const tab = tabEl(), icon = tab.querySelector(".tab-attention-icon")!, glyph = icon.firstChild;
    const markup = tab.outerHTML, snapshot = JSON.stringify(store.snap);
    expect(icon.classList.contains("tab-attention-working")).toBe(true);
    expect(tab.querySelector(".tab-item-main")!.getAttribute("aria-label")).toContain("Working");
    expect(motionPaused()).toBe("false");
    for (const [state, paused] of [["hidden", "true"], ["visible", "false"]]) {
      changeVisibility(state);
      expect(motionPaused()).toBe(paused);
      expect(tabEl()).toBe(tab);
      expect(tab.querySelector(".tab-attention-icon")).toBe(icon);
      expect(icon.firstChild).toBe(glyph);
      expect(tab.outerHTML).toBe(markup);
    }
    expect(JSON.stringify(store.snap)).toBe(snapshot);
    expect(invoke).not.toHaveBeenCalled();
    expect(settingsStore.set).not.toHaveBeenCalled();
    expect(settingsStore.save).not.toHaveBeenCalled();
    for (const callback of [props.onSelectTab, props.onCloseTab, props.onReorderTabs]) expect(callback).not.toHaveBeenCalled();
  });

  it("visible_unfocused_working_ring_is_not_paused", () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    render();
    act(() => {
      window.dispatchEvent(new Event("blur"));
      document.dispatchEvent(new Event("blur"));
    });
    expect(document.hasFocus()).toBe(false);
    expect(motionPaused()).toBe("false");
    act(() => window.dispatchEvent(new Event("focus")));
    expect(motionPaused()).toBe("false");
    expect(tabEl().querySelector(".tab-attention-working")).not.toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it.each([undefined, "unknown"])("unknown_visibility_defaults_to_bounded_motion (%s)", value => {
    visibility = value;
    render();
    expect(motionPaused()).toBe("false");
    changeVisibility("hidden"); expect(motionPaused()).toBe("true");
    changeVisibility(value); expect(motionPaused()).toBe("false");
  });

  it("initially_hidden_document_pauses_without_waiting_for_an_event", () => {
    visibility = "hidden";
    render();
    expect(motionPaused()).toBe("true");
    changeVisibility("visible"); expect(motionPaused()).toBe("false");
  });

  it("refreshes_visibility_after_subscribing_to_cover_mount_timing", () => {
    visibility = "hidden";
    const add = document.addEventListener.bind(document);
    vi.spyOn(document, "addEventListener").mockImplementation((...args) => {
      add(...args);
      if (args[0] === "visibilitychange") visibility = "hidden";
    });
    visibility = "visible";
    render();
    expect(motionPaused()).toBe("true");
    changeVisibility("visible"); expect(motionPaused()).toBe("false");
  });

  it.each([
    { name: "working", status: "working", ring: "working" },
    { name: "needs-you", status: "needs-you", ring: "needs-you" },
    { name: "unread", status: "finished", ring: "unread" },
    { name: "stale", status: "working", stale: true, ring: null },
    { name: "closing", status: "working", closing: true, ring: null },
    { name: "exited", status: "working", exited: true, ring: null },
  ] as const)("motion_pause_preserves_status_and_stationary_icon ($name)", row => {
    const c = { stale: false, closing: false, exited: false, ...row };
    store.snap.live.local![0] = { ...store.snap.live.local![0], agentStatus: c.status, exitCode: c.exited ? 0 : null };
    if (c.stale) store.snap.status.local = { ...store.snap.status.local, status: "offline" };
    if (c.closing) props.closingTabIds = new Set(["tab"]);
    render();
    const tab = tabEl(), icon = tab.querySelector(".tab-attention-icon")!, glyph = icon.firstChild;
    expect(icon.className).toBe(`tab-attention-icon${c.ring ? ` tab-attention-${c.ring}` : ""}`);
    const markup = tab.outerHTML, snapshot = JSON.stringify(store.snap);
    for (const state of ["hidden", "visible"]) {
      changeVisibility(state);
      expect(motionPaused()).toBe(String(state === "hidden" || c.ring !== "working"));
      expect(tabEl()).toBe(tab);
      expect(tab.outerHTML).toBe(markup);
      expect(tab.querySelector(".tab-attention-icon")).toBe(icon);
      expect(icon.firstChild).toBe(glyph);
    }
    expect(JSON.stringify(store.snap)).toBe(snapshot);
    expect(invoke).not.toHaveBeenCalled();
    expect(settingsStore.set).not.toHaveBeenCalled();
    expect(settingsStore.save).not.toHaveBeenCalled();
  });

  it("visibility_listener_is_removed_on_unmount_and_strictmode_remount", () => {
    const add = vi.spyOn(document, "addEventListener"), remove = vi.spyOn(document, "removeEventListener");
    const interval = vi.spyOn(window, "setInterval"), raf = vi.spyOn(window, "requestAnimationFrame");
    const listeners = () => add.mock.calls.filter(([event]) => event === "visibilitychange").map(([, listener]) => listener);
    const removed = () => remove.mock.calls.filter(([event]) => event === "visibilitychange").map(([, listener]) => listener);
    const mount = () => act(() => root.render(<StrictMode><TabBar {...props} /></StrictMode>));
    mount();
    expect(listeners()).toHaveLength(2);
    expect(removed()).toEqual([listeners()[0]]);
    changeVisibility("hidden"); expect(motionPaused()).toBe("true");
    act(() => root.unmount());
    expect(removed()).toEqual(listeners());
    const error = vi.spyOn(console, "error");
    changeVisibility("visible");
    expect(container.childElementCount).toBe(0);
    expect(error).not.toHaveBeenCalled();
    root = createRoot(container);
    mount();
    expect(listeners()).toHaveLength(4);
    expect(removed()).toEqual(listeners().slice(0, 3));
    expect(motionPaused()).toBe("false");
    act(() => root.unmount());
    expect(removed()).toEqual(listeners());
    expect(interval).not.toHaveBeenCalled();
    expect(raf).not.toHaveBeenCalled();
  });
});
