// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Tab, Group } from "../types";
import type { HostStatus } from "../hosts/types";
import { ATTENDED_IDLE_MS, ATTENDED_RENEW_MS, ATTENDED_TTL_MS, type AttendanceDeps } from "./attended";
import { ACTIVITY_THROTTLE_MS, useAttendedTerminals, visibleAttendable, type AttendedView } from "./useAttendedTerminals";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const tab = (id: string, host?: string, groupId?: string): Tab => ({ id, type: "terminal", title: id, terminal: `t-${id}`, host, groupId }) as unknown as Tab;
const status = (host: string, caps = ["term.attended"], state = "connected", linkGeneration = 1): HostStatus => ({ host, status: state, daemonCapabilities: caps, linkGeneration }) as unknown as HostStatus;
const group = (id: string, first: string, second: string): Group => ({ id, name: id, layout: { kind: "split", direction: "row", ratio: 0.5, children: [{ kind: "leaf", tabId: first }, { kind: "leaf", tabId: second }] } });

let sent: [string, string[], number][];
let renders: number;
let root: Root, container: HTMLDivElement;
let view: AttendedView;
const deps: AttendanceDeps = {
  now: () => Date.now(),
  send: async (host, terminals, ttlMs) => { sent.push([host, terminals, ttlMs]); },
  setTimeout: (cb, ms) => setTimeout(cb, ms),
  clearTimeout: h => clearTimeout(h as ReturnType<typeof setTimeout>),
};
function Probe({ v }: { v: AttendedView }) { renders++; useAttendedTerminals(v, deps); return null; }
async function render(patch: Partial<AttendedView> = {}) {
  view = { ...view, ...patch };
  await act(async () => { root.render(<Probe v={view} />); });
}
const take = () => sent.splice(0);
const flush = () => vi.advanceTimersByTimeAsync(0);
const input = (type = "keydown") => window.dispatchEvent(new Event(type));

beforeEach(async () => {
  vi.useFakeTimers(); vi.setSystemTime(5_000_000);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  sent = []; renders = 0;
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  view = {
    focused: false, showing: true, activeTabId: "a", closing: new Set(), groups: [group("g", "c", "d")],
    tabs: [tab("a"), tab("b"), tab("c", undefined, "g"), tab("d", "h_alias000", "g"), tab("old", "h_old00000")],
    status: { local: status("local"), h_remote00: status("h_remote00", ["term.attended"], "connected", 7), h_old00000: status("h_old00000", ["term"]) },
    resolveAlias: h => (h === "h_alias000" ? "h_remote00" : h),
  };
  await render();
});
afterEach(async () => {
  await act(async () => { root.unmount(); });
  container.remove(); vi.useRealTimers(); vi.unstubAllGlobals();
});

it("reports the visible Tab once the window has focus and there was input", async () => {
  input();
  expect(take()).toEqual([]);
  await render({ focused: true });
  expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
});

it("ends the lease at once on blur", async () => {
  input(); await render({ focused: true }); take();
  await render({ focused: false });
  expect(take()).toEqual([["local", [], 0]]);
  await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS * 3);
  expect(take()).toEqual([]);
});

it("follows a Tab switch, a group's panes on two Hosts, and views without Terminals", async () => {
  input(); await render({ focused: true }); take();
  await render({ activeTabId: "b" });
  expect(take()).toEqual([["local", ["t-b"], ATTENDED_TTL_MS]]);
  // The group: one pane on the local Daemon, one on a Host known under an alias.
  await render({ activeTabId: "g" });
  expect(take()).toEqual([["local", ["t-c"], ATTENDED_TTL_MS], ["h_remote00", ["t-d"], ATTENDED_TTL_MS]]);
  // Settings (or the start view) covers the work area.
  await render({ showing: false });
  expect(take()).toEqual([["local", [], 0], ["h_remote00", [], 0]]);
  await render({ showing: true, closing: new Set(["c"]) });
  expect(take()).toEqual([["h_remote00", ["t-d"], ATTENDED_TTL_MS]]);
  await render({ closing: new Set(), tabs: view.tabs.filter(t => t.id !== "d") });
  expect(take()).toEqual([["h_remote00", [], 0], ["local", ["t-c"], ATTENDED_TTL_MS]]);
});

it("sends nothing to a Daemon without the capability or without a usable link", async () => {
  input(); await render({ focused: true, activeTabId: "old" });
  expect(take()).toEqual([]);
  await render({ activeTabId: "a", status: { ...view.status, local: status("local", ["term.attended"], "offline") } });
  expect(take()).toEqual([]);
  expect(visibleAttendable({ ...view, status: {} })).toEqual([]);
  // Connected again on a new link: reported there.
  await render({ status: { ...view.status, local: status("local", ["term.attended"], "connected", 2) } });
  expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
});

it("renews every 30 s while in use and stops after five idle minutes", async () => {
  input(); await render({ focused: true }); take();
  await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS);
  expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
  await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS - ATTENDED_RENEW_MS - 1);
  expect(take().every(([, t]) => t.length === 1)).toBe(true);
  await vi.advanceTimersByTimeAsync(1);
  expect(take()).toEqual([["local", [], 0]]);
  await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS);
  expect(take()).toEqual([]);
  // The person is back.
  input("pointermove");
  expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
});

it("activity never renders and is recorded at most once a second", async () => {
  input(); await render({ focused: true }); take();
  const before = renders;
  for (let i = 0; i < 500; i++) { await vi.advanceTimersByTimeAsync(10); input("pointermove"); input("wheel"); input("pointerdown"); }
  expect(renders).toBe(before);
  expect(take()).toEqual([]);
  // The moves kept the lease: it is still renewed after the idle time counted from the first
  // input, and ends five minutes after the last recorded one.
  await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS - ACTIVITY_THROTTLE_MS - 1);
  const renewed = take();
  expect(renewed.length).toBeGreaterThan(0);
  expect(renewed.every(([, t]) => t.length === 1)).toBe(true);
  await vi.advanceTimersByTimeAsync(ACTIVITY_THROTTLE_MS + 1);
  expect(take()).toEqual([["local", [], 0]]);
});

it("ends its leases when unmounted", async () => {
  input(); await render({ focused: true, activeTabId: "g" }); take();
  await act(async () => { root.unmount(); });
  expect(take()).toEqual([["local", [], 0], ["h_remote00", [], 0]]);
  await flush(); expect(vi.getTimerCount()).toBe(0);
  root = createRoot(container);
});
