import { beforeEach, describe, expect, it, vi } from "vitest";

// xshell#123: a closed Tab stays closed across a Desktop restart. The close intent is kept in
// the cache file until the Host confirms it; a machine that left the Ring is only forgotten.
const disk = vi.hoisted(() => ({ value: undefined as unknown, gate: null as null | Promise<void>, saves: 0, set: null as null | ((v: unknown) => Promise<void>) }));
vi.mock("@tauri-apps/plugin-store", () => ({
  load: vi.fn(async () => ({
    get: async () => { if (disk.gate) await disk.gate; return disk.value; },
    set: async (_k: string, v: unknown) => { const copy = JSON.parse(JSON.stringify(v)); if (disk.set) await disk.set(copy); disk.value = copy; },
    save: async () => { disk.saves++; },
  })),
}));
const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invoke(...a), Channel: class { onmessage: unknown = null; } }));

import { cache, emptyCache, parseCache, putTerminals, type CacheState } from "./cache";
import { RemoteTerminals, markClosing, pendingOpens, remoteTerminals, settlePendingCloses, type PendingCloseDeps, type StartOptions } from "./terminalTransport";
import { restorableTabs } from "./appTabs";
import { reconcileHosts } from "./reconcile";
import { registry } from "./registry";
import type { Tab } from "../types";
import type { TerminalInfo } from "./types";

const H = "h_ab12cd34";
const opts: StartOptions = { cols: 80, rows: 24, shellMode: "claude", shellCommand: null, shellId: null, fullscreenRendering: true, forceSyncOutput: true };
const term = (id: string): TerminalInfo => ({ terminal: id, spec: { cwd: "/p", agent: "claude" }, meta: {}, createdAtMs: 1, pid: 1, exitCode: null });
const flush = () => new Promise(r => setTimeout(r, 0));
const sinks = () => ({ data: () => {}, exit: () => {} });
const calls = (cmd: string) => invoke.mock.calls.filter(c => c[0] === cmd);
const onDisk = () => (disk.value as CacheState | undefined)?.pendingCloses ?? {};
const offline = { code: "offline", message: "down" };

beforeEach(() => {
  invoke.mockReset();
  pendingOpens.clear();
  cache._reset();
  disk.value = undefined;
  disk.gate = null;
  disk.saves = 0;
  disk.set = null;
});

describe("pending closes in the cache file", () => {
  it("parseCache keeps well-formed pending closes and ignores malformed ones", () => {
    const parsed = parseCache({ version: 1, hosts: {}, pendingCloses: { a: { host: H, at: 5, extra: 1 }, b: { host: 7, at: 5 }, c: { host: H }, d: null, e: "x", f: { host: "", at: 1 }, g: { host: "local", at: 2 } } });
    expect(parsed.pendingCloses).toEqual({ a: { host: H, at: 5 }, g: { host: "local", at: 2 } });
    expect(parseCache({ version: 1, hosts: {}, pendingCloses: [{ host: H, at: 1 }] }).pendingCloses).toBeUndefined();
    expect(parseCache({ version: 1, hosts: {}, pendingCloses: "nope" })).toEqual(emptyCache());
  });

  it("is written at once, not after the 1 s debounce", async () => {
    await cache.load();
    vi.useFakeTimers();
    try {
      cache.putTerminals(H, [term("t1")]);         // debounced: not on disk yet
      await cache.addPendingClose(H, "t1");        // no timer advanced
      expect(onDisk()).toEqual({ t1: { host: H, at: expect.any(Number) } });
      const saves = disk.saves;
      await vi.advanceTimersByTimeAsync(5000);     // the debounced write was folded in
      expect(disk.saves).toBe(saves);
      await cache.removePendingClose("t1");
      expect(onDisk()).toEqual({});
      expect(cache.getState()).not.toHaveProperty("pendingCloses");
    } finally { vi.useRealTimers(); }
  });

  it("a close recorded (or retired) before the cache file loaded is kept and written", async () => {
    disk.value = { ...putTerminals(emptyCache(), H, [term("old")], 1), pendingCloses: { onDisk: { host: H, at: 1 }, done: { host: H, at: 2 } } };
    let release!: () => void;
    disk.gate = new Promise<void>(r => { release = r; });
    const loading = cache.load();
    void cache.addPendingClose("local", "early");
    void cache.removePendingClose("done");
    expect(disk.saves).toBe(0);
    release();
    await loading;
    await flush();
    expect(Object.keys(cache.pendingCloses()).sort()).toEqual(["early", "onDisk"]);
    expect(cache.pendingCloses().early.host).toBe("local");
    expect(Object.keys(onDisk()).sort()).toEqual(["early", "onDisk"]);
    expect(cache.terminals(H)?.map(t => t.terminal)).toEqual(["old"]);
  });

  it("survives a restart: what one run wrote, the next run loads", async () => {
    await cache.load();
    await cache.addPendingClose(H, "t9");
    const written = disk.value;
    cache._reset();
    disk.value = written;
    await cache.load();
    expect(cache.pendingCloses()).toEqual({ t9: { host: H, at: expect.any(Number) } });
  });

  it("a Host removed from the settings takes its pending closes with it", async () => {
    await cache.load();
    await cache.addPendingClose(H, "a");
    await cache.addPendingClose("local", "b");
    await cache.dropPendingCloses(H);
    expect(Object.keys(onDisk())).toEqual(["b"]);
  });
});

describe("RemoteTerminals.close records the pending close", () => {
  const waitForever = (_h: string, signal?: AbortSignal) => new Promise<void>((_r, rej) => signal?.addEventListener("abort", () => rej(new Error("aborted"))));

  it("close while the Host is offline records it; forget retires it", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => false, waitUsable: waitForever });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" ? Promise.reject(offline) : Promise.resolve({ exitCode: null }));
    const closing = rt.close(H, "p1");
    await flush();
    expect(calls("host_term_close")).toHaveLength(1);
    expect(onDisk()).toEqual({ p1: { host: H, at: expect.any(Number) } });
    rt.forgetUnlisted(H, []); // the Host's list no longer has it
    await closing;
    await flush();
    expect(rt.isClosing("p1")).toBe(false);
    expect(onDisk()).toEqual({});
  });

  it("a delivered close keeps its record until the list drops the Terminal", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    invoke.mockResolvedValue(null);
    await rt.close("local", "p2");
    await flush();
    expect(onDisk().p2?.host).toBe("local");
    rt.forgetUnlisted("local", ["other"]);
    await flush();
    expect(onDisk()).toEqual({});
  });

  it("a rejection for good retires the record and still notifies", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" ? Promise.reject({ code: "remote", message: "permission denied" }) : Promise.resolve(null));
    const failures: string[] = [];
    rt.onCloseFailed(f => failures.push(`${f.uuid}: ${f.error}`));
    await rt.close(H, "p3");
    await flush();
    expect(failures).toEqual(["p3: permission denied"]);
    expect(rt.isClosing("p3")).toBe(false);
    expect(cache.pendingCloses()).toEqual({});
    expect(onDisk()).toEqual({});
  });

  it.each(["unknown terminal", "unknown terminal p4"])("\"%s\" means the Terminal is gone: success, no notice, the Tab does not come back", async (message) => {
    await cache.load();
    cache.putTerminals(H, [term("p4"), term("stays")]);
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" ? Promise.reject({ code: "remote", message }) : Promise.resolve(null));
    const failures: string[] = [];
    rt.onCloseFailed(f => failures.push(f.error));
    await rt.close(H, "p4");
    await flush();
    expect(calls("host_term_close")).toHaveLength(1);
    expect(failures).toEqual([]);
    expect(cache.pendingCloses()).toEqual({});
    expect(onDisk()).toEqual({});
    // Neither this run (intent kept until a list confirms) nor the next (retained list) restores it.
    expect(rt.isClosing("p4")).toBe(true);
    expect(cache.terminals(H)?.map(t => t.terminal)).toEqual(["stays"]);
  });

  it("a pending open that was never sent or that failed records nothing", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    pendingOpens.set("o1", { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
    pendingOpens.set("o2", { host: H, spec: { cwd: "/p" }, meta: {}, state: "failed", error: "boom" });
    await rt.close(H, "o1");
    await rt.close(H, "o2");
    // An open in flight that then fails: nothing exists on the Host either.
    pendingOpens.set("o3", { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
    let failOpen!: (e: unknown) => void;
    invoke.mockImplementation((cmd: string) => cmd === "host_term_open" ? new Promise((_r, rej) => { failOpen = rej; }) : Promise.resolve(null));
    const gen = rt.mount(H, "o3", sinks());
    const started = rt.start(H, "o3", gen, opts).catch(() => null);
    await flush();
    const closing = rt.close(H, "o3");
    failOpen("spawn failed");
    await closing;
    await started;
    await flush();
    expect(calls("host_term_close")).toEqual([]);
    expect(cache.pendingCloses()).toEqual({});
    expect(disk.saves).toBe(0);
  });

  it("dropHost retires the records of that Host only", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => false, waitUsable: waitForever });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" ? Promise.reject(offline) : Promise.resolve(null));
    void rt.close(H, "d1");
    void rt.close("local", "d2");
    await flush();
    rt.dropHost(H);
    await flush();
    expect(Object.keys(onDisk())).toEqual(["d2"]);
  });

  it("a close that gave up because its Host is not known keeps intent and record, and a later close delivers it", async () => {
    await cache.load();
    let known = false;
    const rt = new RemoteTerminals({ isUsable: () => known, waitUsable: () => known ? Promise.resolve() : Promise.reject(new Error("unknown host")) });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" && !known ? Promise.reject({ code: "unknown-host", message: "unknown host" }) : Promise.resolve(null));
    await rt.close(H, "g1");
    expect(calls("host_term_close")).toHaveLength(1);
    expect(rt.isClosing("g1")).toBe(true);
    expect(cache.pendingCloses().g1?.host).toBe(H);
    known = true;
    await rt.close(H, "g1");
    expect(calls("host_term_close")).toHaveLength(2);
    await rt.close(H, "g1"); // delivered: not sent again
    expect(calls("host_term_close")).toHaveLength(2);
    expect(rt.isClosing("g1")).toBe(true);
  });
});

describe("a Tab of a machine that left the Ring", () => {
  const GONE = `r_${"c".repeat(64)}`, MEMBER = `r_${"a".repeat(64)}`;

  it("markClosing forgets its Terminal in the cache and sends no host_term_close", async () => {
    await cache.load();
    cache.putTerminals(GONE, [term("x1"), term("x2")]);
    registry.setRingHosts([MEMBER]);
    try {
      const tab: Tab = { id: "remote-x1", type: "terminal", title: "X", host: GONE, terminal: "x1" };
      markClosing([tab]);
      await flush();
      expect(calls("host_term_close")).toEqual([]);
      expect(cache.pendingCloses()).toEqual({});
      expect(remoteTerminals.isClosing("x1")).toBe(false);
      expect(cache.terminals(GONE)?.map(t => t.terminal)).toEqual(["x2"]);
      // The cached-restore pass of the same run does not bring it back.
      expect(restorableTabs({ saved: [], hosts: [GONE], localDaemon: false, cached: h => cache.terminals(h), closing: u => remoteTerminals.isClosing(u) }).map(t => t.terminal)).toEqual(["x2"]);
    } finally { registry.setRingHosts(null); }
  });

  it("a Tab of a Host still in the Ring is closed over the wire", async () => {
    await cache.load();
    registry.setRingHosts([MEMBER]);
    invoke.mockResolvedValue(null);
    try {
      markClosing([{ id: "remote-m1", type: "terminal", title: "M", host: MEMBER, terminal: "m1" }, { id: "remote-l1", type: "terminal", title: "L", terminal: "l1" }]);
      await flush();
      expect(calls("host_term_close")).toEqual([["host_term_close", { host: MEMBER, terminal: "m1" }], ["host_term_close", { host: "local", terminal: "l1" }]]);
      expect(Object.keys(cache.pendingCloses()).sort()).toEqual(["l1", "m1"]);
    } finally { registry.setRingHosts(null); remoteTerminals.forget("m1"); remoteTerminals.forget("l1"); }
  });
});

describe("settlePendingCloses", () => {
  const fake = (pending: Record<string, { host: string }>, over: Partial<PendingCloseDeps> = {}) => {
    const log: string[] = [];
    const deps: PendingCloseDeps = {
      pending: () => pending,
      isDeparted: () => false, isAvailable: () => false, isClosing: () => false,
      close: (h, u) => { log.push(`close ${h} ${u}`); },
      forget: u => { log.push(`forget ${u}`); },
      forgetTerminal: (h, u) => { log.push(`forgetTerminal ${h} ${u}`); },
      ...over,
    };
    return { log, deps };
  };

  it("startup: every pending close gets its intent back, the Local Daemon Host's too", () => {
    const { log, deps } = fake({ a: { host: H }, b: { host: "local" } });
    settlePendingCloses(deps);
    expect(log).toEqual([`close ${H} a`, "close local b"]);
  });

  it("a pending close of a machine that left the Ring is converted: forgotten, never closed", () => {
    const { log, deps } = fake({ a: { host: "r_gone" }, b: { host: H } }, { isDeparted: h => h === "r_gone", isClosing: () => true, isAvailable: () => true });
    settlePendingCloses(deps);
    expect(log).toEqual(["forgetTerminal r_gone a", "forget a", `close ${H} b`]);
  });

  it("an armed close is tried again only once its Host is available", () => {
    const { log, deps } = fake({ a: { host: H } }, { isClosing: () => true, isAvailable: () => false });
    settlePendingCloses(deps);
    expect(log).toEqual([]);
  });

  it("with the real cache and transport: restart → no Tab for the closed Terminal; departed → record and retained Terminal gone", async () => {
    const GONE = `r_${"e".repeat(64)}`;
    disk.value = { ...putTerminals(putTerminals(emptyCache(), H, [term("s1"), term("s2")], 1), GONE, [term("s3")], 1), pendingCloses: { s1: { host: H, at: 1 }, s3: { host: GONE, at: 1 } } };
    await cache.load();
    invoke.mockRejectedValue({ code: "unknown-host", message: "unknown host" });
    settlePendingCloses();
    const restore = () => restorableTabs({ saved: [], hosts: [H, GONE], localDaemon: false, cached: h => cache.terminals(h), closing: u => remoteTerminals.isClosing(u) }).map(t => t.terminal);
    expect(restore()).toEqual(["s2"]);
    await flush();
    // The Roster arrives without that machine.
    registry.setRingHosts([`r_${"a".repeat(64)}`]);
    try {
      settlePendingCloses();
      await flush();
      expect(Object.keys(cache.pendingCloses())).toEqual(["s1"]);
      expect(Object.keys(onDisk())).toEqual(["s1"]);
      expect(cache.terminals(GONE)).toEqual([]);
      expect(remoteTerminals.isClosing("s3")).toBe(false);
      expect(restore()).toEqual(["s2"]);
    } finally { registry.setRingHosts(null); remoteTerminals.forget("s1"); }
  });
});

describe("review findings (xshell#123)", () => {
  const GONE = `r_${"d".repeat(64)}`;

  it("a forgotten Terminal of a machine that left is written at once, not after the debounce", async () => {
    disk.value = putTerminals(emptyCache(), GONE, [term("q1"), term("q2")], 1);
    await cache.load();
    vi.useFakeTimers();
    try {
      await cache.forgetTerminal(GONE, "q1"); // no timer advanced
      expect((disk.value as CacheState).hosts[GONE].terminals.map(t => t.terminal)).toEqual(["q2"]);
    } finally { vi.useRealTimers(); }
  });

  it("a debounced write already under way cannot land after a later immediate write", async () => {
    await cache.load();
    // Each store.set stays open until the test completes it.
    const sets: { v: CacheState; done: () => void }[] = [];
    disk.set = v => new Promise<void>(done => { sets.push({ v: v as CacheState, done }); });
    vi.useFakeTimers();
    try {
      cache.putTerminals(H, [term("w1")]);
      await vi.advanceTimersByTimeAsync(1000);      // the debounce fires: write A is in store.set
      expect(sets).toHaveLength(1);
      expect(sets[0].v.pendingCloses).toBeUndefined();
      const closeWritten = cache.addPendingClose(H, "w1"); // immediate write B
      const retired = cache.addPendingClose(H, "w2").then(() => cache.removePendingClose("w2"));
      await vi.advanceTimersByTimeAsync(0);
      expect(sets).toHaveLength(1);                 // B waits for A instead of overtaking it
      // Complete each write as it opens: only one is ever open.
      for (let i = 0; i < sets.length; i++) { sets[i].done(); await vi.advanceTimersByTimeAsync(0); }
      await closeWritten;
      await retired;
      expect(Object.keys(onDisk())).toEqual(["w1"]); // kept, and the retired one not resurrected
      expect(sets[sets.length - 1].v.pendingCloses).toEqual({ w1: { host: H, at: expect.any(Number) } });
    } finally { vi.useRealTimers(); }
  });

  it("closed while offline, the Host returns still listing the Terminal while the Tab animates out: record and close survive", async () => {
    await cache.load();
    let usable = false;
    let becomeUsable!: () => void;
    const waiting = new Promise<void>(r => { becomeUsable = r; });
    const rt = new RemoteTerminals({ isUsable: () => usable, waitUsable: () => waiting });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_close" && !usable ? Promise.reject(offline) : Promise.resolve({ exitCode: null }));
    const tab: Tab = { id: "remote-a1", type: "terminal", title: "A", host: H, terminal: "a1" };
    const closing = rt.close(H, "a1");
    await flush();
    expect(calls("host_term_close")).toHaveLength(1);
    // The Tab is still in the list (180 ms close animation) when the Host's list arrives.
    const r = reconcileHosts([tab], [[H, [term("a1")]]], { pending: new Set(), isClosing: u => rt.isClosing(u) });
    expect(r.removed).toEqual(["remote-a1"]);
    rt.forgetUnlisted(H, ["a1"]);
    for (const id of r.removed) rt.forgetRemoved([tab].find(t => t.id === id)!.terminal!);
    await flush();
    expect(rt.isClosing("a1")).toBe(true);
    expect(Object.keys(onDisk())).toEqual(["a1"]);
    usable = true;
    becomeUsable();
    await closing;
    expect(calls("host_term_close")).toHaveLength(2);
    // The list drops it: now it is retired.
    rt.forgetUnlisted(H, []);
    await flush();
    expect(onDisk()).toEqual({});
    // A removed Tab that is not being closed is forgotten as before.
    const gen = rt.mount(H, "a2", sinks());
    rt.forgetRemoved("a2");
    expect(await rt.start(H, "a2", gen, opts)).toBeNull();
  });

  it("a Terminal that gave way to another (adoption) records no pending close", async () => {
    await cache.load();
    const rt = new RemoteTerminals({ isUsable: () => true, waitUsable: () => Promise.resolve() });
    pendingOpens.set("n1", { host: H, spec: { cwd: "/p" }, meta: {}, state: "opening" });
    invoke.mockImplementation((cmd: string) => cmd === "host_term_open" ? Promise.resolve({ existed: true, terminal: "owner", pid: 1 }) : Promise.resolve(null));
    const gen = rt.mount(H, "n1", sinks());
    await rt.start(H, "n1", gen, opts);
    await rt.close(H, "n1");
    await flush();
    expect(calls("host_term_close")).toEqual([]);
    expect(cache.pendingCloses()).toEqual({});
  });

  it("a saved SSH Host becomes a Ring machine: its pending closes move to the Ring id and are delivered there", async () => {
    const RING = `r_${"f".repeat(64)}`;
    await cache.load();
    const usable = new Set<string>();
    const rt = new RemoteTerminals({
      isUsable: h => usable.has(h),
      waitUsable: (h, signal) => usable.has(h) ? Promise.resolve() : new Promise<void>((_r, rej) => signal?.addEventListener("abort", () => rej(new Error("aborted")))),
    });
    invoke.mockImplementation((cmd: string, a: { host: string }) => cmd === "host_term_close" && !usable.has(a.host) ? Promise.reject(offline) : Promise.resolve(null));
    void rt.close(H, "r1");
    void rt.close("local", "r2");
    await flush();
    const at = cache.pendingCloses().r1.at;
    usable.add(RING);
    rt.rehostCloses(H, RING);
    await flush();
    expect(calls("host_term_close").map(c => c[1])).toEqual([{ host: H, terminal: "r1" }, { host: "local", terminal: "r2" }, { host: RING, terminal: "r1" }]);
    expect(rt.isClosing("r1")).toBe(true);
    expect(onDisk()).toEqual({ r1: { host: RING, at }, r2: { host: "local", at: expect.any(Number) } });
    // Removing the old id afterwards (as the settings path does) leaves the moved record.
    await cache.dropPendingCloses(H);
    expect(Object.keys(onDisk()).sort()).toEqual(["r1", "r2"]);
    // The Ring Host's list drops it: retired. A list under the Ring id finds the entry.
    rt.forgetUnlisted(RING, []);
    await flush();
    expect(Object.keys(onDisk())).toEqual(["r2"]);
  });

  it("after a restart, a record moved to the Ring id is re-armed for that Host", async () => {
    const RING = `r_${"9".repeat(64)}`;
    await cache.load();
    await cache.addPendingClose(H, "m1");
    await cache.movePendingCloses(H, RING);
    const closed: string[] = [];
    settlePendingCloses({ pending: () => cache.pendingCloses(), isDeparted: () => false, isAvailable: () => true, isClosing: () => false, close: (h, u) => { closed.push(`${h} ${u}`); }, forget: () => {}, forgetTerminal: () => {} });
    expect(closed).toEqual([`${RING} m1`]);
  });
});
