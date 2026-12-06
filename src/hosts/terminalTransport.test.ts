import { beforeEach, describe, expect, it, vi } from "vitest";

// Channel stand-in: tests push messages with `.emit()`.
const { FakeChannel } = vi.hoisted(() => {
  class FakeChannel<T> {
    static all: FakeChannel<unknown>[] = [];
    onmessage: (m: T) => void = () => {};
    constructor() { FakeChannel.all.push(this as FakeChannel<unknown>); }
    emit(m: T) { this.onmessage(m); }
  }
  return { FakeChannel };
});
type Ch<T> = { onmessage: (m: T) => void; emit(m: T): void };
const ch = <T,>(i: number) => FakeChannel.all[i] as unknown as Ch<T>;
const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invoke(...a), Channel: FakeChannel }));

import { captureTerminalInput, writeTerminalInput, RemoteTerminals, RetryableStartError, localShellOptions, mountTerminal, markClosing, pendingOpens, relaunchTerminal, writeTerminal, resizeTerminal, type StartOptions } from "./terminalTransport";
import type { Tab } from "../types";
import { registry } from "./registry";
import type { HostStatus } from "./types";

const H = "h_ab12cd34";
const opts: StartOptions = { cols: 80, rows: 24, shellMode: "claude", shellCommand: null, shellId: null, fullscreenRendering: true, forceSyncOutput: true };
const deferred = <T,>() => { let resolve!: (v: T) => void, reject!: (e: unknown) => void; const p = new Promise<T>((a, b) => { resolve = a; reject = b; }); return { p, resolve, reject }; };
const flush = () => new Promise(r => setTimeout(r, 0));
const sinks = () => { const data: Uint8Array[] = []; const exits: number[] = []; return { data, exits, s: { data: (b: Uint8Array) => data.push(b), exit: (c: number) => exits.push(c) } }; };
const calls = (cmd: string) => invoke.mock.calls.filter(c => c[0] === cmd);

beforeEach(() => {
  invoke.mockReset();
  pendingOpens.clear();
  FakeChannel.all = [];
});

describe("remote terminal lifecycle (amendment 16)", () => {
  it("close-before-connect never calls host_term_open", async () => {
    const rt = new RemoteTerminals();
    pendingOpens.set("u1", { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
    const gen = rt.mount(H, "u1", sinks().s);
    const ac = new AbortController();
    // The Tab is waiting for its Host; the user closes it.
    await rt.close(H, "u1");
    ac.abort();
    rt.unmount("u1", gen);
    expect(await rt.start(H, "u1", gen, opts, ac.signal)).toBeNull();
    expect(calls("host_term_open")).toEqual([]);
    expect(calls("host_term_close")).toEqual([]);
    expect(pendingOpens.has("u1")).toBe(false);
  });

  it("delayed attach resolving after unmount is detached", async () => {
    const rt = new RemoteTerminals();
    const attach = deferred<{ exitCode: null }>();
    invoke.mockImplementation((cmd: string) => (cmd === "host_term_attach" ? attach.p : Promise.resolve()));
    const gen = rt.mount(H, "u2", sinks().s);
    const started = rt.start(H, "u2", gen, opts);
    rt.unmount("u2", gen);
    expect(calls("host_term_detach")).toEqual([]);
    attach.resolve({ exitCode: null });
    expect(await started).toBeNull();
    await flush();
    expect(calls("host_term_detach")).toEqual([["host_term_detach", { host: H, terminal: "u2" }]]);
  });

  it("StrictMode double mount results in exactly one attach", async () => {
    const rt = new RemoteTerminals();
    const attach = deferred<{ exitCode: null }>();
    invoke.mockImplementation((cmd: string) => (cmd === "host_term_attach" ? attach.p : Promise.resolve()));
    const first = sinks(), second = sinks();
    // mount → start in flight → simulated unmount → remount → start again
    const g1 = rt.mount(H, "u3", first.s);
    const ac1 = new AbortController();
    const s1 = rt.start(H, "u3", g1, opts, ac1.signal);
    ac1.abort();
    rt.unmount("u3", g1);
    const g2 = rt.mount(H, "u3", second.s);
    const s2 = rt.start(H, "u3", g2, opts);
    attach.resolve({ exitCode: null });
    expect(await s1).toBeNull();
    expect(await s2).toMatchObject({ kind: "attached" });
    await flush();
    expect(calls("host_term_attach")).toHaveLength(1);
    expect(calls("host_term_detach")).toEqual([]);
    // output reaches the live mount only
    ch<ArrayBuffer>(0).emit(new Uint8Array([1, 2]).buffer);
    expect(first.data).toEqual([]);
    expect(second.data).toHaveLength(1);
  });

  it("start aborted before the call never attaches", async () => {
    const rt = new RemoteTerminals();
    const g = rt.mount(H, "u4", sinks().s);
    const ac = new AbortController();
    ac.abort();
    expect(await rt.start(H, "u4", g, opts, ac.signal)).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("delayed open + quick close → host_term_close once", async () => {
    const rt = new RemoteTerminals();
    const open = deferred<{ pid: number }>();
    invoke.mockImplementation((cmd: string) => (cmd === "host_term_open" ? open.p : Promise.resolve()));
    pendingOpens.set("u5", { host: H, spec: { cwd: "/p", agent: "claude" }, meta: { title: "New Chat" }, state: "opening" });
    const g = rt.mount(H, "u5", sinks().s);
    const started = rt.start(H, "u5", g, opts);
    const c1 = rt.close(H, "u5");
    const c2 = rt.close(H, "u5");
    rt.unmount("u5", g);
    expect(calls("host_term_close")).toEqual([]);
    open.resolve({ pid: 42 });
    await Promise.all([c1, c2, started]);
    expect(calls("host_term_open")).toHaveLength(1);
    expect(calls("host_term_open")[0][1]).toMatchObject({ host: H, terminal: "u5", spec: { cwd: "/p", agent: "claude" }, meta: { title: "New Chat" }, cols: 80, rows: 24 });
    expect(calls("host_term_close")).toEqual([["host_term_close", { host: H, terminal: "u5" }]]);
    expect(calls("host_term_detach")).toEqual([]);
    await rt.close(H, "u5");
    expect(calls("host_term_close")).toHaveLength(1);
  });

  it("a failed open is never closed on the Host", async () => {
    const rt = new RemoteTerminals();
    invoke.mockImplementation((cmd: string) => (cmd === "host_term_open" ? Promise.reject({ code: "remote", message: "no such dir" }) : Promise.resolve()));
    pendingOpens.set("u6", { host: H, spec: { cwd: "/nope" }, meta: {}, state: "opening" });
    const g = rt.mount(H, "u6", sinks().s);
    await expect(rt.start(H, "u6", g, opts)).rejects.toMatchObject({ message: "no such dir" });
    expect(pendingOpens.get("u6")).toMatchObject({ state: "failed", error: "no such dir" });
    await rt.close(H, "u6");
    expect(calls("host_term_close")).toEqual([]);
  });

  it("re-attach after a config replacement is single-flight (amendment 20)", async () => {
    const rt = new RemoteTerminals();
    invoke.mockResolvedValue({ exitCode: null });
    const s = sinks();
    const g = rt.mount(H, "u7", s.s);
    await rt.start(H, "u7", g, opts);
    const r1 = rt.reattach(H, "u7", g, opts);
    const r2 = rt.reattach(H, "u7", g, opts);
    await Promise.all([r1, r2]);
    expect(calls("host_term_attach")).toHaveLength(2);
    // output on the replaced (old) channel is ignored
    ch<ArrayBuffer>(0).emit(new Uint8Array([9]).buffer);
    ch<ArrayBuffer>(4).emit(new Uint8Array([7]).buffer); // four channels per attach
    expect(s.data.map(b => [...b])).toEqual([[7]]);
  });
});

describe("exit ordered after output (amendment 8)", () => {
  it("exit arriving before the last data chunk is applied only after the chunk", async () => {
    const rt = new RemoteTerminals();
    invoke.mockResolvedValue({ exitCode: null });
    const s = sinks();
    const g = rt.mount(H, "x1", s.s);
    await rt.start(H, "x1", g, opts);
    const data = ch<ArrayBuffer>(0), exit = ch<unknown>(1);
    data.emit(new Uint8Array([1, 2, 3]).buffer);
    exit.emit({ code: 0, bytes: 5 });
    expect(s.exits).toEqual([]);
    data.emit(new Uint8Array([4, 5]).buffer);
    expect(s.exits).toEqual([0]);
    expect(s.data.map(b => b.length)).toEqual([3, 2]);
  });

  it("exit with everything already received fires at once", async () => {
    const rt = new RemoteTerminals();
    invoke.mockResolvedValue({ exitCode: null });
    const s = sinks();
    const g = rt.mount(H, "x2", s.s);
    await rt.start(H, "x2", g, opts);
    const data = ch<ArrayBuffer>(0), exit = ch<unknown>(1);
    data.emit(new Uint8Array([1]).buffer);
    exit.emit({ code: 3, bytes: 1 });
    expect(s.exits).toEqual([3]);
  });
});

describe("PTY size ordered with output (#128)", () => {
  it("a size applies at its place in the output, and the attach passes the size channel", async () => {
    const rt = new RemoteTerminals();
    invoke.mockResolvedValue({ exitCode: null });
    const sizes: [number, number][] = [];
    const order: string[] = [];
    const g = rt.mount(H, "x3", {
      data: (b: Uint8Array) => order.push(`data:${b.length}`),
      exit: () => {},
      size: (c: number, r: number) => { sizes.push([c, r]); order.push(`size:${c}x${r}`); },
    });
    await rt.start(H, "x3", g, opts);
    const args = calls("host_term_attach")[0][1] as Record<string, unknown>;
    expect(args.onSize).toBe(FakeChannel.all[3]);
    const data = ch<ArrayBuffer>(0), size = ch<unknown>(3);
    size.emit({ cols: 120, rows: 40, bytes: 0 });
    data.emit(new Uint8Array([1, 2]).buffer);
    size.emit({ cols: 80, rows: 20, bytes: 5 }); // arrived ahead of the output before it
    data.emit(new Uint8Array([3, 4, 5]).buffer);
    data.emit(new Uint8Array([6]).buffer);
    expect(order).toEqual(["size:120x40", "data:2", "data:3", "size:80x20", "data:1"]);
    expect(sizes).toEqual([[120, 40], [80, 20]]);
  });

  it("a Tab without a size sink ignores sizes", async () => {
    const rt = new RemoteTerminals();
    invoke.mockResolvedValue({ exitCode: null });
    const s = sinks();
    const g = rt.mount(H, "x4", s.s);
    await rt.start(H, "x4", g, opts);
    ch<unknown>(3).emit({ cols: 1, rows: 1, bytes: 0 });
    ch<ArrayBuffer>(0).emit(new Uint8Array([1]).buffer);
    expect(s.data.map(b => b.length)).toEqual([1]);
  });
});

describe("local parity: terminal commands", () => {
  const tab: Tab = { id: "terminal-s1-abc", type: "terminal", title: "T", sessionId: "s1", agent: "claude", projectPath: "/home/u/p", projectName: "p" };

  it("spawn_terminal gets today's exact arguments", async () => {
    invoke.mockResolvedValue(undefined);
    const t = mountTerminal(tab, sinks().s);
    const shell = localShellOptions(tab, "bash");
    expect(shell).toEqual({ shellMode: "claude", shellId: "bash", shellCommand: "bash" });
    await t.start({ cols: 120, rows: 40, ...shell, fullscreenRendering: true, forceSyncOutput: false });
    expect(invoke).toHaveBeenCalledTimes(1);
    const [cmd, args] = invoke.mock.calls[0];
    expect(cmd).toBe("spawn_terminal");
    expect(Object.keys(args)).toEqual(["id", "sessionId", "cwd", "cols", "rows", "shellMode", "shellCommand", "shellId", "agent", "fullscreenRendering", "forceSyncOutput", "skipPermissions", "onData", "onExit"]);
    expect({ ...args, onData: undefined, onExit: undefined }).toEqual({ id: "terminal-s1-abc", sessionId: "s1", cwd: "/home/u/p", cols: 120, rows: 40, shellMode: "claude", shellCommand: "bash", shellId: "bash", agent: "claude", fullscreenRendering: true, forceSyncOutput: false, skipPermissions: null, onData: undefined, onExit: undefined });
    t.end();
    expect(invoke.mock.calls[1]).toEqual(["close_terminal", { id: "terminal-s1-abc" }]);
  });

  it("raw shell and new-chat defaults: cwd '.', null session, explicit shell", async () => {
    invoke.mockResolvedValue(undefined);
    const raw: Tab = { id: "terminal-shell-1", type: "terminal", title: "PowerShell", projectPath: "", projectName: "~", shellMode: "raw", shellId: "powershell" };
    const t = mountTerminal(raw, sinks().s);
    await t.start({ cols: 80, rows: 24, ...localShellOptions(raw, "bash"), fullscreenRendering: true, forceSyncOutput: true });
    expect(invoke.mock.calls[0][1]).toMatchObject({ id: "terminal-shell-1", sessionId: null, cwd: ".", shellMode: "raw", shellId: "powershell", shellCommand: "powershell.exe", agent: null });
    const codex: Tab = { id: "terminal-new-1", type: "terminal", title: "New Chat", projectPath: "/p", shellMode: "claude", agent: "codex" };
    expect(localShellOptions(codex, "zsh")).toEqual({ shellMode: "claude", shellId: "zsh", shellCommand: "zsh" });
  });

  it("write/resize use write_terminal/resize_terminal; local close never touches host_* commands", async () => {
    invoke.mockResolvedValue(undefined);
    writeTerminal(tab, "ls\r");
    resizeTerminal(tab, 100, 30);
    markClosing([tab]);
    const t = mountTerminal(tab, sinks().s);
    t.end(); // never started → no close_terminal (as before)
    expect(invoke.mock.calls).toEqual([["write_terminal", { id: tab.id, data: "ls\r" }], ["resize_terminal", { id: tab.id, cols: 100, rows: 30 }]]);
  });

  it("an unmount before the start never spawns", async () => {
    const t = mountTerminal(tab, sinks().s);
    const ac = new AbortController();
    ac.abort();
    await t.start(opts, ac.signal);
    t.end();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("remote write/resize use host_term_input/host_term_resize", () => {
    invoke.mockResolvedValue(undefined);
    const r: Tab = { id: "remote-u", type: "terminal", title: "R", host: H, terminal: "u" };
    writeTerminal(r, "x");
    resizeTerminal(r, 10, 5);
    expect(invoke.mock.calls).toEqual([["host_term_input", { host: H, terminal: "u", data: "x" }], ["host_term_resize", { host: H, terminal: "u", cols: 10, rows: 5 }]]);
  });
});

describe("Pi input bytes across Terminal transports", () => {
  it.each([
    { host: undefined, terminal: undefined, command: "write_terminal" },
    { host: "local", terminal: "pi-local", command: "host_term_input" },
    { host: H, terminal: "pi-remote", command: "host_term_input" },
  ])("preserves CSI-u, bracketed multiline UTF-8 and submit bytes: $command/$host", ({ host, terminal, command }) => {
    invoke.mockResolvedValue(undefined);
    const tab: Tab = { id: "pi-input", type: "terminal", title: "Pi", agent: "pi", host, terminal };
    const frames = ["\x1b[13;2u", "\x1b[200~eins äöü\rzwei ß @€\rdrei\x1b[201~", "\r", "\x1b\r"];
    for (const data of frames) writeTerminal(tab, data);
    expect(invoke.mock.calls).toEqual(frames.map(data => [command,
      terminal ? { host, terminal, data } : { id: tab.id, data },
    ]));
  });
});

describe("close intent through the TerminalTab-facing API", () => {
  it("markClosing closes once; the later unmount neither detaches nor closes again, even after the list dropped it", async () => {
    invoke.mockResolvedValue({ exitCode: null });
    const tab: Tab = { id: "remote-c1", type: "terminal", title: "R", host: H, terminal: "c1" };
    const t = mountTerminal(tab, sinks().s);
    await t.start(opts);
    markClosing([tab]);
    await flush();
    t.end();
    await flush();
    expect(calls("host_term_close")).toEqual([["host_term_close", { host: H, terminal: "c1" }]]);
    expect(calls("host_term_detach")).toEqual([]);
  });

  it("an unmount without close intent detaches", async () => {
    invoke.mockResolvedValue({ exitCode: null });
    const tab: Tab = { id: "remote-c2", type: "terminal", title: "R", host: H, terminal: "c2" };
    const t = mountTerminal(tab, sinks().s);
    await t.start(opts);
    t.end();
    expect(calls("host_term_detach")).toEqual([["host_term_detach", { host: H, terminal: "c2" }]]);
    expect(calls("host_term_close")).toEqual([]);
  });
});

describe("connection failures during start", () => {
  it("an open that never reached the Daemon is retried, not failed", async () => {
    const rt = new RemoteTerminals();
    invoke.mockRejectedValueOnce({ code: "offline", message: "not connected" }).mockResolvedValueOnce({ pid: 7 });
    pendingOpens.set("o1", { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
    const g = rt.mount(H, "o1", sinks().s);
    await expect(rt.start(H, "o1", g, opts)).rejects.toBeInstanceOf(RetryableStartError);
    expect(pendingOpens.get("o1")?.state).toBe("opening");
    await expect(rt.start(H, "o1", g, opts)).resolves.toMatchObject({ kind: "opened", pid: 7 });
    expect(calls("host_term_open")).toHaveLength(2);
    expect(calls("host_term_attach")).toEqual([]);
  });

  it("an attach that fails offline is retryable", async () => {
    const rt = new RemoteTerminals();
    invoke.mockRejectedValueOnce({ code: "offline", message: "down" }).mockResolvedValueOnce({ exitCode: 3 });
    const g = rt.mount(H, "a1", sinks().s);
    await expect(rt.start(H, "a1", g, opts)).rejects.toBeInstanceOf(RetryableStartError);
    await expect(rt.start(H, "a1", g, opts)).resolves.toMatchObject({ kind: "attached", exitCode: 3 });
  });
});

// Sol finding 2: a failed close keeps its intent, is retried, and never resurrects the Tab.
import { reconcileHosts, tabFromTerminal } from "./reconcile";
describe("failed closes", () => {
  const listed = (uuid: string) => [{ terminal: uuid, spec: { cwd: "/p", agent: "claude" }, meta: {}, createdAtMs: 1, pid: 1, exitCode: null }];

  it("close rejected offline → reconnect → close retried, tab not resurrected", async () => {
    let usable = false;
    let becomeUsable!: () => void;
    const waiting = new Promise<void>(r => { becomeUsable = r; });
    const rt = new RemoteTerminals({ isUsable: () => usable, waitUsable: () => waiting });
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "host_term_attach") return Promise.resolve({ exitCode: null });
      if (cmd === "host_term_close") return calls("host_term_close").length === 1 ? Promise.reject({ code: "offline", message: "down" }) : Promise.resolve();
      return Promise.resolve();
    });
    const g = rt.mount(H, "f1", sinks().s);
    await rt.start(H, "f1", g, opts);
    const closing = rt.close(H, "f1");
    rt.unmount("f1", g);
    await flush();
    expect(calls("host_term_close")).toHaveLength(1);
    expect(rt.isClosing("f1")).toBe(true);
    // The Host reconnects and lists the still-running Terminal before the retry lands:
    // reconcile must not bring its Tab back.
    const r = reconcileHosts([], [[H, listed("f1")]], { pending: new Set(), isClosing: u => rt.isClosing(u) });
    expect(r.deltas).toEqual([]);
    usable = true;
    becomeUsable();
    await closing;
    expect(calls("host_term_close")).toHaveLength(2);
    expect(calls("host_term_detach")).toEqual([]);
    expect(rt.isClosing("f1")).toBe(true); // retired only once the list drops it
    rt.forgetUnlisted(H, []);
    expect(rt.isClosing("f1")).toBe(false);
  });

  it("repeated close sends again after a permanent failure, and the tab is restored", async () => {
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "host_term_attach") return Promise.resolve({ exitCode: null });
      if (cmd === "host_term_close") return calls("host_term_close").length === 1 ? Promise.reject({ code: "remote", message: "permission denied" }) : Promise.resolve();
      return Promise.resolve();
    });
    const failures: string[] = [];
    rt.onCloseFailed(f => failures.push(`${f.uuid}: ${f.error}`));
    const g = rt.mount(H, "f2", sinks().s);
    await rt.start(H, "f2", g, opts);
    await rt.close(H, "f2");
    expect(failures).toEqual(["f2: permission denied"]);
    expect(rt.isClosing("f2")).toBe(false);
    // Still listed → its Tab comes back and can attach again.
    const r = reconcileHosts([], [[H, listed("f2")]], { pending: new Set(), isClosing: u => rt.isClosing(u) });
    expect(r.deltas[0].add.map(t => t.id)).toEqual([tabFromTerminal(H, listed("f2")[0]).id]);
    const g2 = rt.mount(H, "f2", sinks().s);
    await expect(rt.start(H, "f2", g2, opts)).resolves.toMatchObject({ kind: "attached" });
    await rt.close(H, "f2");
    expect(calls("host_term_close")).toHaveLength(2);
  });

  it("a busy Host gets the close again after a backoff", async () => {
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" && calls("host_term_close").length === 1 ? Promise.reject({ code: "busy", message: "queue full" }) : Promise.resolve({ exitCode: null }));
    const g = rt.mount(H, "f3", sinks().s);
    await rt.start(H, "f3", g, opts);
    const t0 = Date.now();
    await rt.close(H, "f3");
    expect(calls("host_term_close")).toHaveLength(2);
    expect(Date.now() - t0).toBeGreaterThanOrEqual(200);
  });

  it("the list dropping the Terminal stops a close waiting for the Host", async () => {
    const rt = new RemoteTerminals({ isUsable: () => false, waitUsable: (_h, signal) => new Promise((_r, rej) => signal?.addEventListener("abort", () => rej(new Error("aborted")))) });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" ? Promise.reject({ code: "offline", message: "down" }) : Promise.resolve({ exitCode: null }));
    const g = rt.mount(H, "f4", sinks().s);
    await rt.start(H, "f4", g, opts);
    const closing = rt.close(H, "f4");
    await flush();
    rt.forgetUnlisted(H, []);
    await closing;
    expect(calls("host_term_close")).toHaveLength(1);
  });
});

// Sol finding 8: the TerminalTab start loop backs off on `busy` and waits for a newer Host
// status on other connection failures.
import { startWithRetry, RetryableStartError as RSE } from "./terminalTransport";
import { backoffDelay } from "./backoff";
describe("start retry loop", () => {
  it("a host that stays busy is retried with exponential backoff, and abort stops it", async () => {
    vi.useFakeTimers();
    try {
      const start = vi.fn(() => Promise.reject(new RSE({ code: "busy", message: "queue full" })));
      const waitUsable = vi.fn(() => Promise.resolve());
      const ac = new AbortController();
      const run = startWithRetry(H, start, ac.signal, { statusVersion: () => 1, waitUsable }).catch(e => e);
      await vi.advanceTimersByTimeAsync(0);
      expect(start).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(249);
      expect(start).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(start).toHaveBeenCalledTimes(2);
      await vi.advanceTimersByTimeAsync(500);
      expect(start).toHaveBeenCalledTimes(3);
      await vi.advanceTimersByTimeAsync(1000);
      expect(start).toHaveBeenCalledTimes(4);
      await vi.advanceTimersByTimeAsync(60_000); // capped at 5 s per step
      expect(start.mock.calls.length).toBeLessThanOrEqual(4 + 1 + 1 + Math.ceil(60_000 / 5000));
      expect(waitUsable).not.toHaveBeenCalled();
      ac.abort();
      expect((await run).name).toBe("AbortError");
      const n = start.mock.calls.length;
      await vi.advanceTimersByTimeAsync(10_000);
      expect(start).toHaveBeenCalledTimes(n);
    } finally {
      vi.useRealTimers();
    }
    expect([0, 1, 2, 3, 4, 5, 10].map(backoffDelay)).toEqual([250, 500, 1000, 2000, 4000, 5000, 5000]);
  });

  it("other connection failures wait for a status newer than the one before the attempt", async () => {
    let version = 7;
    const start = vi.fn()
      .mockImplementationOnce(() => Promise.reject(new RSE({ code: "offline", message: "down" })))
      .mockImplementationOnce(() => Promise.resolve("ok"));
    const waitUsable = vi.fn(async (_h: string, _s?: AbortSignal, after?: number) => { expect(after).toBe(7); version = 8; });
    await expect(startWithRetry(H, start, new AbortController().signal, { statusVersion: () => version, waitUsable })).resolves.toBe("ok");
    expect(waitUsable).toHaveBeenCalledTimes(1);
  });

  it("non-connection errors are thrown at once", async () => {
    const start = vi.fn(() => Promise.reject({ code: "remote", message: "no such dir" }));
    await expect(startWithRetry(H, start, new AbortController().signal, { statusVersion: () => 0, waitUsable: vi.fn() })).rejects.toMatchObject({ message: "no such dir" });
    expect(start).toHaveBeenCalledTimes(1);
  });
});

describe("skip permissions", () => {
  const tab: Tab = { id: "terminal-s1-abc", type: "terminal", title: "T", sessionId: "s1", agent: "codex", projectPath: "/home/u/p", projectName: "p", skipPermissions: true };

  it("spawn_terminal starts a flagged local tab with the flag", async () => {
    invoke.mockResolvedValue(undefined);
    const t = mountTerminal(tab, sinks().s);
    await t.start({ cols: 80, rows: 24, ...localShellOptions(tab, "bash"), fullscreenRendering: true, forceSyncOutput: true });
    expect(calls("spawn_terminal")[0][1]).toMatchObject({ skipPermissions: true });
  });

  it("relaunch routes local tabs to relaunch_terminal with their current session", async () => {
    invoke.mockResolvedValue(true);
    await relaunchTerminal({ ...tab, sessionId: "linked-later" }, { skipPermissions: false });
    expect(invoke.mock.calls).toEqual([["relaunch_terminal", { id: "terminal-s1-abc", skipPermissions: false, sessionId: "linked-later", agent: "codex" }]]);
  });

  it("relaunch routes remote tabs to host_term_relaunch", async () => {
    invoke.mockResolvedValue({ pid: 7 });
    await relaunchTerminal({ id: "remote-u9", type: "terminal", title: "T", host: H, terminal: "u9", sessionId: "s" }, { skipPermissions: true });
    expect(invoke.mock.calls).toEqual([["host_term_relaunch", { host: H, terminal: "u9", skipPermissions: true }]]);
  });

  it("a skip-permissions change sends no startupParameters key (B7: the list is kept)", async () => {
    invoke.mockResolvedValue({ pid: 7 });
    await relaunchTerminal({ id: "remote-u9", type: "terminal", title: "T", host: H, terminal: "u9" }, { skipPermissions: false });
    expect(Object.keys(calls("host_term_relaunch")[0][1]).sort()).toEqual(["host", "skipPermissions", "terminal"]);
  });

  it("a Startup Parameters change sends the list and no skipPermissions key", async () => {
    invoke.mockResolvedValue({ pid: 7 });
    await relaunchTerminal({ id: "remote-u9", type: "terminal", title: "T", host: H, terminal: "u9" }, { startupParameters: ["--model opus", "--verbose"] });
    expect(calls("host_term_relaunch")[0][1]).toEqual({ host: H, terminal: "u9", startupParameters: ["--model opus", "--verbose"] });
    invoke.mockClear();
    await relaunchTerminal({ id: "remote-u9", type: "terminal", title: "T", host: H, terminal: "u9" }, { startupParameters: [] });
    expect(calls("host_term_relaunch")[0][1]).toEqual({ host: H, terminal: "u9", startupParameters: [] });
  });

  it("an in-process Tab with Startup Parameters throws and invokes nothing", async () => {
    await expect(relaunchTerminal(tab, { startupParameters: ["--model opus"] })).rejects.toThrow("Startup Parameters need a Daemon");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("a failed relaunch rejects with the Host's error", async () => {
    invoke.mockRejectedValue({ code: "invalid", message: "nope" });
    await expect(relaunchTerminal({ ...tab, host: H, terminal: "u9" }, { skipPermissions: true })).rejects.toEqual({ code: "invalid", message: "nope" });
  });
});

describe("local Daemon Tabs (terminal set, no host) route host_term_* with \"local\"", () => {
  const local: Tab = { id: "remote-l1", type: "terminal", title: "L", terminal: "l1" };

  it("open, input, resize, relaunch and close go to the wire Host \"local\"", async () => {
    invoke.mockResolvedValue({ pid: 3 });
    pendingOpens.set("l1", { host: "local", spec: { cwd: "/p", shellId: null, shellCommand: null }, meta: {}, state: "opening" });
    const t = mountTerminal(local, sinks().s);
    await t.start(opts);
    writeTerminal(local, "x");
    resizeTerminal(local, 10, 5);
    await relaunchTerminal(local, { skipPermissions: true });
    markClosing([local]);
    await flush();
    t.end();
    expect(invoke.mock.calls.map(c => [c[0], c[1].host])).toEqual([
      ["host_term_open", "local"], ["host_term_input", "local"], ["host_term_resize", "local"],
      ["host_term_relaunch", "local"], ["host_term_close", "local"],
    ]);
    expect(calls("spawn_terminal")).toEqual([]);
  });

  it("an unmount without close intent detaches from \"local\"", async () => {
    invoke.mockResolvedValue({ exitCode: null });
    const tab: Tab = { id: "remote-l2", type: "terminal", title: "L", terminal: "l2" };
    const t = mountTerminal(tab, sinks().s);
    await t.start(opts);
    t.end();
    expect(calls("host_term_attach")[0][1]).toMatchObject({ host: "local", terminal: "l2" });
    expect(calls("host_term_detach")).toEqual([["host_term_detach", { host: "local", terminal: "l2" }]]);
  });
});

describe("an open answered with the Terminal that already runs its session (xshell#41)", () => {
  it("asks the Daemon to adopt, then hands the Tab over to the owner and never closes it", async () => {
    const rt = new RemoteTerminals();
    invoke.mockImplementation((cmd: string) => (cmd === "host_term_open" ? Promise.resolve({ pid: 7, terminal: "owner", existed: true }) : Promise.resolve()));
    pendingOpens.set("u20", { host: H, spec: { cwd: "/p", agent: "claude", sessionId: "s1" }, meta: {}, state: "opening" });
    const adopted: unknown[] = [];
    const off = rt.onAdopted(a => adopted.push(a));
    const g = rt.mount(H, "u20", sinks().s);
    const r = await rt.start(H, "u20", g, opts);
    expect(calls("host_term_open")[0][1]).toMatchObject({ terminal: "u20", adopt: true });
    expect(r).toEqual({ kind: "opened", exitCode: null, pid: 7, adoptedBy: "owner" });
    expect(adopted).toEqual([{ host: H, from: "u20", to: "owner" }]);
    expect(pendingOpens.has("u20")).toBe(false);
    // Nothing runs under the Tab's UUID: unmounting and closing it touch nothing on the Host.
    rt.unmount("u20", g);
    await rt.close(H, "u20");
    expect(calls("host_term_detach")).toEqual([]);
    expect(calls("host_term_close")).toEqual([]);
    off();
  });

  it("a started Terminal (or an older Daemon's bare pid) is no adoption", async () => {
    const rt = new RemoteTerminals();
    const adopted: unknown[] = [];
    rt.onAdopted(a => adopted.push(a));
    const cases: [string, { pid: number; terminal?: string; existed?: boolean }][] = [["u21", { pid: 8, terminal: "u21", existed: false }], ["u22", { pid: 9 }]];
    for (const [uuid, reply] of cases) {
      invoke.mockImplementation((cmd: string) => (cmd === "host_term_open" ? Promise.resolve(reply) : Promise.resolve()));
      pendingOpens.set(uuid, { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
      const r = await rt.start(H, uuid, rt.mount(H, uuid, sinks().s), opts);
      expect(r).toEqual({ kind: "opened", exitCode: null, pid: reply.pid });
      expect(pendingOpens.get(uuid)?.state).toBe("sent");
    }
    expect(adopted).toEqual([]);
  });
});

it("captured input action owns immutable Tab/Host/Terminal and connection identity", () => {
  const status = vi.spyOn(registry, "getStatus").mockReturnValue({ configGeneration: 1, linkGeneration: 2 } as HostStatus);
  try {
    const tab: Tab = { id: "original-tab", type: "terminal", title: "Original", host: H, terminal: "original-terminal" };
    const action = captureTerminalInput(tab, "observed-completion");
    tab.id = "replacement-tab"; tab.host = "h_changed1"; tab.terminal = "replacement-terminal";
    status.mockReturnValue({ configGeneration: 3, linkGeneration: 4 } as HostStatus);
    invoke.mockResolvedValue(undefined);
    writeTerminalInput(action, "delayed input");
    expect(action.tabId).toBe("original-tab");
    expect(Object.isFrozen(action)).toBe(true); expect(Object.isFrozen(action.inputTarget)).toBe(true);
    expect(status).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("host_term_input", {
      host: H, terminal: "original-terminal", data: "delayed input", handledCompletionId: "observed-completion",
      inputTarget: { configGeneration: 1, linkGeneration: 2 },
    });
  } finally { status.mockRestore(); }
});

it("an emulator's own answer goes as a reply: no completion, still its connection identity", () => {
  const status = vi.spyOn(registry, "getStatus").mockReturnValue({ configGeneration: 1, linkGeneration: 2 } as HostStatus);
  try {
    const tab: Tab = { id: "t", type: "terminal", title: "T", host: H, terminal: "term" };
    invoke.mockResolvedValue(undefined);
    writeTerminalInput(captureTerminalInput(tab, "observed"), "\x1b[1;1R", true);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("host_term_input", {
      host: H, terminal: "term", data: "\x1b[1;1R", reply: true, inputTarget: { configGeneration: 1, linkGeneration: 2 },
    });
    // A local PTY has nothing to claim: written as before.
    invoke.mockClear();
    writeTerminalInput(captureTerminalInput({ id: "l", type: "terminal", title: "L" }, null), "\x1b[1;1R", true);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("write_terminal", { id: "l", data: "\x1b[1;1R" });
  } finally { status.mockRestore(); }
});

it("a Ring Close with indeterminate dispatch is never automatically replayed", async () => {
  const rt = new RemoteTerminals();
  const r = `r_${"b".repeat(64)}`;
  invoke.mockRejectedValue({ code: "indeterminate", message: "owner lost after dispatch" });
  const failures: unknown[] = [];
  const unlisten = rt.onCloseFailed(f => failures.push(f));
  await rt.close(r, "retained");
  await flush();
  expect(calls("host_term_close")).toEqual([["host_term_close", { host: r, terminal: "retained" }]]);
  expect(failures).toHaveLength(1);
  unlisten();
});

it("identity rebind fences late live output, waits for Attach then Detach, and can only reattach the original UUID", async () => {
  const r = `r_${"a".repeat(64)}`, uuid = "identity-rebind-inflight";
  const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: async () => {} });
  const attached = deferred<{ exitCode: null }>();
  invoke.mockImplementation(async command => command === "host_term_attach" && calls("host_term_attach").length === 1 ? attached.p : { exitCode: null });
  const old = sinks();
  const gen = rt.mount(H, uuid, old.s);
  const initial = rt.start(H, uuid, gen, opts);
  const preparing = rt.prepareIdentityRebind(H, r, [uuid]);
  ch<number[]>(0).emit([75, 50]);
  expect(old.data).toEqual([]);
  expect(calls("host_term_detach")).toEqual([]);
  expect(rt.inputBlocked(uuid, H)).toBe(true);
  attached.resolve({ exitCode: null });
  await initial; await preparing;
  expect(calls("host_term_detach")).toEqual([["host_term_detach", { host: H, terminal: uuid }]]);
  expect(rt.inputBlocked(uuid, r)).toBe(true);
  rt.finishIdentityRebind(r, [uuid]);
  const next = sinks(), nextGen = rt.mount(r, uuid, next.s);
  await rt.start(r, uuid, nextGen, opts);
  ch<number[]>(0).emit([88]); // old generation cannot reach either sink
  ch<number[]>(4).emit([75]); // four channels per attach
  expect(old.data).toEqual([]);
  expect(next.data.map(bytes => [...bytes])).toEqual([[75]]);
  expect(calls("host_term_attach").map(([, args]) => (args as { host: string }).host)).toEqual([H, r]);
  expect(calls("host_term_open")).toEqual([]);
  expect(calls("host_term_close")).toEqual([]);
});

it("captureTerminalInput carries only a positively verified stable alias before delayed clipboard/upload work", () => {
  const r = `r_${"c".repeat(64)}`;
  registry.applyAvailable({ sequence: 100, hosts: [{ id: H, aliases: [H, r], name: "Verified K", color: null, daemonKey: "K-key", activeRoute: "ssh", routes: ["ssh", "relay"], reachability: { kind: "online" } }] });
  registry.applyStatus({ host: H, status: "connected", configGeneration: 10, linkGeneration: 11 } as HostStatus);
  const action = captureTerminalInput({ id: "capture", type: "terminal", title: "K", host: H, terminal: "same-uuid" });
  expect(action).toMatchObject({ host: r, terminal: "same-uuid", inputTarget: { configGeneration: 10, linkGeneration: 11 } });
  registry.applyAvailable({ sequence: 101, hosts: [] });
  expect(action.host).toBe(r); // a later h_ retarget cannot recapture the action's authority
});

it.each(["retained", "unsent", "sent", "indeterminate"] as const)("guarded original-alias start waits for release without consuming or replaying intent (%s)", async disposition => {
  const r = `r_${"d".repeat(64)}`, uuid = `guarded-${disposition}`;
  registry.applyAvailable({ sequence: 1000, hosts: [{ id: H, aliases: [H, r], name: "Original", color: null, daemonKey: "original-key", activeRoute: "ssh", routes: ["ssh", "relay"], reachability: { kind: "online" } }] });
  const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: async () => {} });
  invoke.mockResolvedValue({ exitCode: null, pid: 42 });
  if (disposition !== "retained") pendingOpens.set(uuid, { host: r, spec: { cwd: "/p" }, meta: {}, state: disposition === "unsent" ? "opening" : disposition === "sent" ? "sent" : "failed", ...(disposition === "indeterminate" ? { error: "Open dispatch is indeterminate" } : {}) });
  const gen = rt.mount(r, uuid, sinks().s);
  registry.beginRetarget(H);
  let settled = false;
  const started = rt.start(r, uuid, gen, opts).then(value => { settled = true; return { value }; }, error => { settled = true; return { error }; });
  try {
    await flush();
    expect(settled).toBe(false);
    expect(calls("host_term_open")).toEqual([]); expect(calls("host_term_attach")).toEqual([]);
  } finally { registry.endRetarget(H); }
  const result = await started;
  if (disposition === "indeterminate") {
    expect(result).toEqual({ error: "Open dispatch is indeterminate" }); expect(calls("host_term_open")).toEqual([]); expect(calls("host_term_attach")).toEqual([]);
  } else {
    expect(result).toHaveProperty("value.kind", disposition === "unsent" ? "opened" : "attached");
    expect(calls("host_term_open")).toHaveLength(disposition === "unsent" ? 1 : 0);
    expect(calls("host_term_attach")).toHaveLength(disposition === "unsent" ? 0 : 1);
    expect(calls(disposition === "unsent" ? "host_term_open" : "host_term_attach")[0][1]).toMatchObject({ host: r, terminal: uuid });
  }
  expect(calls("host_term_close")).toEqual([]);
});

it.each(["retained", "unsent", "sent", "indeterminate", "abort"] as const)("a replacement retarget guard keeps the original alias start pending (%s)", async disposition => {
  const r = `r_${"d".repeat(64)}`, uuid = `replacement-guard-${disposition}`, ac = new AbortController();
  registry.applyAvailable({ sequence: 2000, hosts: [{ id: H, aliases: [H, r], name: "Original", color: null, daemonKey: "original-key", activeRoute: "ssh", routes: ["ssh", "relay"], reachability: { kind: "online" } }] });
  const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: async () => {} });
  invoke.mockResolvedValue({ exitCode: null, pid: 42 });
  if (disposition !== "retained") pendingOpens.set(uuid, { host: r, spec: { cwd: "/p" }, meta: {}, state: disposition === "sent" ? "sent" : disposition === "indeterminate" ? "failed" : "opening", ...(disposition === "indeterminate" ? { error: "Open dispatch is indeterminate" } : {}) });
  const gen = rt.mount(r, uuid, sinks().s);
  registry.beginRetarget(H);
  let settled = false;
  const started = rt.start(r, uuid, gen, opts, ac.signal).then(value => { settled = true; return { value }; }, error => { settled = true; return { error }; });
  try {
    await flush();
    expect(settled).toBe(false);
    registry.endRetarget(H);
    registry.beginRetarget(H); // replace the guard before the awaiting microtask runs
    await flush();
    expect(settled).toBe(false);
    expect(calls("host_term_open")).toEqual([]); expect(calls("host_term_attach")).toEqual([]);
    if (disposition === "abort") {
      ac.abort();
      expect(await started).toMatchObject({ error: { name: "AbortError" } });
    }
  } finally { registry.endRetarget(H); }
  const result = await started;
  if (disposition === "indeterminate") expect(result).toEqual({ error: "Open dispatch is indeterminate" });
  else if (disposition !== "abort") {
    expect(result).toHaveProperty("value.kind", disposition === "unsent" ? "opened" : "attached");
    expect(calls(disposition === "unsent" ? "host_term_open" : "host_term_attach")[0][1]).toMatchObject({ host: r, terminal: uuid });
  }
  expect(calls("host_term_open")).toHaveLength(disposition === "unsent" ? 1 : 0);
  expect(calls("host_term_attach")).toHaveLength(disposition === "retained" || disposition === "sent" ? 1 : 0);
  expect(calls("host_term_close")).toEqual([]);
});

it.each(["abort", "unmount"])("a guard-waiting unsent Open is cancelled before dispatch on %s", async cancel => {
  const r = `r_${"d".repeat(64)}`, uuid = `cancel-guard-${cancel}`, ac = new AbortController();
  const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: async () => {} });
  pendingOpens.set(uuid, { host: r, spec: { cwd: "/p" }, meta: {}, state: "opening" });
  const gen = rt.mount(r, uuid, sinks().s);
  registry.beginRetarget(H);
  const started = rt.start(r, uuid, gen, opts, cancel === "abort" ? ac.signal : undefined).catch(error => error);
  if (cancel === "abort") ac.abort(); else rt.unmount(uuid, gen);
  registry.endRetarget(H);
  const result = await started;
  if (cancel === "abort") expect(result).toMatchObject({ name: "AbortError" }); else expect(result).toBeNull();
  expect(calls("host_term_open")).toEqual([]); expect(calls("host_term_attach")).toEqual([]);
});
