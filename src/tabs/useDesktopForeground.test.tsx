// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  focused: false, minimized: false, foreground: false as boolean | Error,
  changed: null as null | ((event: { payload: boolean }) => void),
  invoked: [] as string[],
  deferred: null as null | { resolve: (v: boolean) => void },
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    native.invoked.push(cmd);
    if (native.deferred) return new Promise<boolean>(resolve => { native.deferred = { resolve }; });
    if (native.foreground instanceof Error) throw native.foreground;
    return native.foreground;
  }),
}));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({
  isFocused: async () => native.focused, isMinimized: async () => native.minimized,
  onFocusChanged: async (cb: typeof native.changed) => { native.changed = cb; return () => { native.changed = null; }; },
}) }));

let root: Root | undefined, container: HTMLDivElement, visibility: string;
let seen: { foreground: boolean; isForeground: () => boolean } | undefined;

beforeEach(() => {
  vi.resetModules();
  Object.assign(native, { focused: false, minimized: false, foreground: false, changed: null, invoked: [], deferred: null });
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  visibility = "visible";
  vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility as DocumentVisibilityState);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.appendChild(container);
});
afterEach(async () => {
  await act(async () => { root?.unmount(); }); root = undefined; seen = undefined;
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

async function mount(userAgent: string) {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(userAgent);
  const { useDesktopForeground } = await import("./useDesktopForeground");
  function Probe() { seen = useDesktopForeground(); return null; }
  root = createRoot(container);
  await act(async () => { root!.render(<Probe />); });
  await settle();
}
const settle = () => act(async () => { for (let i = 0; i < 5; i++) await Promise.resolve(); });
const WINDOWS = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/131.0";
const LINUX = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15";

it("Windows: the foreground window decides, not the window API's isFocused", async () => {
  // The defect: isFocused false while the window is in front.
  native.focused = false; native.foreground = true;
  await mount(WINDOWS);
  expect(native.invoked).toContain("window_foreground");
  expect(seen!.foreground).toBe(true);
  expect(seen!.isForeground()).toBe(true);
});

it("Windows: another window in front, an error or a hidden document is not foreground", async () => {
  native.focused = true; native.foreground = false;
  await mount(WINDOWS);
  expect(seen!.foreground).toBe(false);

  native.foreground = true;
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  await settle();
  expect(seen!.foreground).toBe(true);

  native.foreground = new Error("no window");
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  await settle();
  expect(seen!.foreground).toBe(false);

  native.foreground = true;
  visibility = "hidden";
  await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
  await settle();
  expect(seen!.foreground).toBe(false);
});

it("Windows: DOM focus alone never makes the window foreground", async () => {
  native.foreground = false;
  await mount(WINDOWS);
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  await settle();
  expect(seen!.foreground).toBe(false);
});

it("Windows: a DOM blur asks again; the native answer stands", async () => {
  native.foreground = true;
  await mount(WINDOWS);
  const before = native.invoked.length;
  await act(async () => { window.dispatchEvent(new Event("blur")); });
  await settle();
  expect(native.invoked.length).toBe(before + 1);
  expect(seen!.foreground).toBe(true);
  native.foreground = false;
  await act(async () => { window.dispatchEvent(new Event("blur")); });
  await settle();
  expect(seen!.foreground).toBe(false);
});

it("Windows: the Tauri blur event invalidates at once, then the native answer decides", async () => {
  native.foreground = true;
  await mount(WINDOWS);
  expect(seen!.foreground).toBe(true);
  native.foreground = false;
  await act(async () => { native.changed!({ payload: false }); });
  expect(seen!.isForeground()).toBe(false);
  await settle();
  expect(seen!.foreground).toBe(false);
  native.foreground = true;
  await act(async () => { native.changed!({ payload: true }); });
  await settle();
  expect(seen!.foreground).toBe(true);
});

it("Windows: an owned dialog of ours in front gives one answer in either callback order", async () => {
  // The picker is owned by our window: the native answer is true; WebView2 sends a blur.
  for (const order of ["blur-first", "answer-first"] as const) {
    native.foreground = true;
    await mount(WINDOWS);
    if (order === "blur-first") {
      await act(async () => { native.changed!({ payload: false }); });
      await settle();
    } else {
      await act(async () => { window.dispatchEvent(new Event("focus")); });
      await settle();
      await act(async () => { native.changed!({ payload: false }); });
      await settle();
    }
    expect(seen!.foreground, order).toBe(true);
    await act(async () => { root?.unmount(); }); root = undefined;
  }
});

it("Windows: a true answer that resolves after an invalidation is dropped", async () => {
  native.foreground = true;
  await mount(WINDOWS);
  native.deferred = { resolve: () => {} };
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  const stale = native.deferred!;
  // Blur invalidates; its own query is answered false.
  native.deferred = null; native.foreground = false;
  await act(async () => { native.changed!({ payload: false }); });
  await settle();
  expect(seen!.foreground).toBe(false);
  await act(async () => { stale.resolve(true); });
  await settle();
  expect(seen!.foreground).toBe(false);
});

it("Windows: a foreground change with no event is seen by the recheck timer, both ways", async () => {
  native.foreground = true;
  await mount(WINDOWS);
  expect(seen!.foreground).toBe(true);
  native.foreground = false; // e.g. from our picker to another app: no WebView2 blur
  await act(async () => { vi.advanceTimersByTime(1000); });
  await settle();
  expect(seen!.foreground).toBe(false);
  native.foreground = true;
  await act(async () => { vi.advanceTimersByTime(1000); });
  await settle();
  expect(seen!.foreground).toBe(true);
  // No recheck while the document is hidden.
  visibility = "hidden";
  await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
  const n = native.invoked.length;
  await act(async () => { vi.advanceTimersByTime(5000); });
  expect(native.invoked.length).toBe(n);
  expect(seen!.foreground).toBe(false);
});

it("Linux: the window API answers as before (focused and not minimized); no command", async () => {
  native.focused = true; native.minimized = false; native.foreground = false;
  await mount(LINUX);
  expect(seen!.foreground).toBe(true);
  expect(native.invoked).not.toContain("window_foreground");

  native.minimized = true;
  await act(async () => { native.changed!({ payload: true }); });
  await settle();
  expect(seen!.foreground).toBe(false);

  native.minimized = false; native.focused = false;
  await act(async () => { native.changed!({ payload: true }); });
  await settle();
  expect(seen!.foreground).toBe(false);
});

it("Linux: no DOM listeners and no timer: DOM focus and time change nothing", async () => {
  native.focused = false;
  await mount(LINUX);
  native.focused = true;
  await act(async () => { window.dispatchEvent(new Event("focus")); vi.advanceTimersByTime(5000); });
  await settle();
  expect(seen!.foreground).toBe(false);
  expect(vi.getTimerCount()).toBe(0);
});

it("starts conservative: false before the native answer", async () => {
  native.foreground = true;
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(WINDOWS);
  const { useDesktopForeground } = await import("./useDesktopForeground");
  let first: boolean | undefined;
  function Probe() { const r = useDesktopForeground(); if (first === undefined) first = r.foreground; return null; }
  root = createRoot(container);
  await act(async () => { root!.render(<Probe />); });
  expect(first).toBe(false);
});
