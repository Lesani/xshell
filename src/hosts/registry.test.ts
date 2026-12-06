import { beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (e: { payload: unknown }) => void;
const handlers: Record<string, Handler> = {};
const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invoke(...a) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async (name: string, h: Handler) => { handlers[name] = h; return () => { delete handlers[name]; }; }) }));
vi.mock("@tauri-apps/plugin-store", () => ({ load: vi.fn() }));

import { HostRegistry, isUsableStatus } from "./registry";
import type { HostConfig, HostStatus, HostSnapshot } from "./types";

const H = "h_ab12cd34";
const cfg: HostConfig = { id: H, name: "Dev", sshTarget: "dev" };
const status = (s: HostStatus["status"], over: Partial<HostStatus> = {}): HostStatus => ({
  host: H, status: s, phase: null, lastError: null, errorHint: null, daemonVersion: "1.5.0", desktopVersion: "1.5.0",
  protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, ...over,
});
const deferred = <T,>() => { let resolve!: (v: T) => void; const p = new Promise<T>(r => { resolve = r; }); return { p, resolve }; };
const flush = () => new Promise(r => setTimeout(r, 0));

beforeEach(() => {
  invoke.mockReset();
  for (const k of Object.keys(handlers)) delete handlers[k];
});

describe("registry", () => {
  it("starts discovery with no saved hosts", async () => {
    invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : cmd === "hosts_available" ? { sequence: 0, hosts: [] } : undefined);
    const r = new HostRegistry();
    await r.init([]);
    expect(invoke.mock.calls.map(c => c[0])).toEqual(["hosts_configure", "hosts_available", "hosts_status"]);
    expect(Object.keys(handlers).sort()).toEqual(["hosts:available", "hosts:status", "hosts:terminals"]);
    expect(r.initialized).toBe(true);
    r._dispose();
  });

  it("init is single-flight (StrictMode-safe) and orders listen → configure → status", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : undefined));
    const r = new HostRegistry();
    const p1 = r.init([cfg]);
    const p2 = r.init([cfg]);
    expect(p1).toBe(p2);
    await p1;
    expect(invoke.mock.calls.map(c => c[0])).toEqual(["hosts_configure", "hosts_available", "hosts_status"]);
    expect(invoke.mock.calls[0][1]).toEqual({ hosts: [cfg] });
    expect(Object.keys(handlers).sort()).toEqual(["hosts:available", "hosts:status", "hosts:terminals"]);
    r._dispose();
  });

  it("event during configure wins over the older snapshot", async () => {
    const configure = deferred<void>();
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "hosts_configure") return configure.p;
      if (cmd === "hosts_status") return Promise.resolve([{ status: status("reconnecting"), terminals: null }] as HostSnapshot[]);
      return Promise.resolve();
    });
    const r = new HostRegistry();
    const done = r.init([cfg]);
    await flush();
    handlers["hosts:status"]({ payload: status("connected") });
    handlers["hosts:terminals"]({ payload: { host: H, list: [] } });
    configure.resolve();
    await done;
    expect(r.getStatus(H)?.status).toBe("connected");
    expect(r.getSnapshot().live[H]).toEqual([]);
    r._dispose();
  });

  it("snapshot resolving after an event is ignored for that host", async () => {
    const snap = deferred<HostSnapshot[]>();
    invoke.mockImplementation((cmd: string) => (cmd === "hosts_status" ? snap.p : Promise.resolve()));
    const r = new HostRegistry();
    const done = r.init([cfg]);
    await flush(); await flush();
    expect(invoke.mock.calls.map(c => c[0])).toContain("hosts_status");
    handlers["hosts:status"]({ payload: status("offline") });
    snap.resolve([{ status: status("connected"), terminals: [] }]);
    await done;
    expect(r.getStatus(H)?.status).toBe("offline");
    r._dispose();
  });

  it("snapshot applies when no event arrived", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [{ status: status("connected"), terminals: null }] : cmd === "host_call" ? { installed: false } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    expect(r.isUsable(H)).toBe(true);
    expect(r.getSnapshot().live[H]).toBeNull();
    r._dispose();
  });

  it("waitUsable resolves on connect, rejects on abort and on removal", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: true } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    const w = r.waitUsable(H);
    handlers["hosts:status"]({ payload: status("upgrade-pending") });
    await expect(w).resolves.toBeUndefined();

    handlers["hosts:status"]({ payload: status("offline") });
    const ac = new AbortController();
    const w2 = r.waitUsable(H, ac.signal);
    ac.abort();
    await expect(w2).rejects.toMatchObject({ name: "AbortError" });

    const w3 = r.waitUsable(H);
    await r.configure([]);
    await expect(w3).rejects.toMatchObject({ code: "unknown-host" });
    r._dispose();
  });

  it("a Host on another build is plain connected; an older backend's build-differs is read as connected (D21)", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: true } : undefined));
    expect(isUsableStatus(status("connected"))).toBe(true);
    expect(isUsableStatus(status("offline"))).toBe(false);
    const r = new HostRegistry();
    await r.init([cfg]);
    const w = r.waitUsable(H);
    handlers["hosts:status"]({ payload: { ...status("connected"), status: "build-differs", updateAction: "replace" } });
    await expect(w).resolves.toBeUndefined();
    expect(r.isUsable(H)).toBe(true);
    expect(r.getStatus(H)).toMatchObject({ status: "connected", updateAction: null });
    r._dispose();
  });

  it("probes agents through host_call on the first usable transition", async () => {
    invoke.mockImplementation(async (cmd: string, args: any) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: args.params.binary === "codex" } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    handlers["hosts:status"]({ payload: status("connected") });
    await flush();
    const calls = invoke.mock.calls.filter(c => c[0] === "host_call");
    expect(calls.every(c => c[1].method === "detect_agent_binary" && c[1].host === H)).toBe(true);
    expect(r.getSnapshot().agents[H].codex).toBe(true);
    expect(r.getSnapshot().agents[H].claude).toBe(false);
    r._dispose();
  });

  it("configGeneration change notifies re-attach listeners (amendment 20)", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    const seen: string[] = [];
    r.onReattach(h => seen.push(h));
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    expect(seen).toEqual([]);
    handlers["hosts:status"]({ payload: status("reconnecting", { configGeneration: 2 }) });
    expect(seen).toEqual([H]);
    r._dispose();
  });

  it("configure reuses zero-SSH discovery listeners", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : undefined));
    const r = new HostRegistry();
    await r.init([]);
    await r.configure([cfg]);
    expect(invoke.mock.calls.map(c => c[0])).toEqual(["hosts_configure", "hosts_available", "hosts_status", "hosts_configure"]);
    await r.configure([cfg, { ...cfg, id: "h_zz12cd34" }]);
    expect(invoke.mock.calls[invoke.mock.calls.length - 1]).toEqual(["hosts_configure", { hosts: [cfg, { ...cfg, id: "h_zz12cd34" }] }]);
    r._dispose();
  });

  // Sol finding 1: status and terminals snapshots are fenced independently.
  it("a terminals event during hosts_status keeps the snapshot's status", async () => {
    const snap = deferred<HostSnapshot[]>();
    invoke.mockImplementation((cmd: string) => (cmd === "hosts_status" ? snap.p : cmd === "host_call" ? Promise.resolve({ installed: false }) : Promise.resolve()));
    const r = new HostRegistry();
    const done = r.init([cfg]);
    await flush(); await flush();
    const eventList = [{ terminal: "t-event", spec: { cwd: "/" }, meta: {}, createdAtMs: 1, pid: 1, exitCode: null }];
    handlers["hosts:terminals"]({ payload: { host: H, list: eventList } });
    snap.resolve([{ status: status("connected"), terminals: [] }]);
    await done;
    expect(r.getStatus(H)?.status).toBe("connected");
    expect(r.isUsable(H)).toBe(true);
    expect(r.getSnapshot().live[H]).toBe(eventList);
    r._dispose();
  });

  it("a status event during hosts_status keeps the snapshot's terminals", async () => {
    const snap = deferred<HostSnapshot[]>();
    invoke.mockImplementation((cmd: string) => (cmd === "hosts_status" ? snap.p : cmd === "host_call" ? Promise.resolve({ installed: false }) : Promise.resolve()));
    const r = new HostRegistry();
    const done = r.init([cfg]);
    await flush(); await flush();
    handlers["hosts:status"]({ payload: status("reconnecting") });
    const snapList = [{ terminal: "t-snap", spec: { cwd: "/" }, meta: {}, createdAtMs: 1, pid: 1, exitCode: null }];
    snap.resolve([{ status: status("connected"), terminals: snapList }]);
    await done;
    expect(r.getStatus(H)?.status).toBe("reconnecting");
    expect(r.getSnapshot().live[H]).toBe(snapList);
    r._dispose();
  });

  // Sol finding 7: a replaced connection (or a retargeted host) loses its agent inventory,
  // and answers from the old connection are ignored.
  it("connection replacement invalidates agents and fences outstanding probes", async () => {
    const answers: { binary: string; resolve: (v: { installed: boolean }) => void }[] = [];
    invoke.mockImplementation((cmd: string, args: any) => {
      if (cmd === "hosts_status") return Promise.resolve([]);
      if (cmd === "host_call") return new Promise(res => answers.push({ binary: args.params.binary, resolve: res }));
      return Promise.resolve();
    });
    const r = new HostRegistry();
    await r.init([cfg]);
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    const firstRound = answers.splice(0);
    expect(firstRound.length).toBeGreaterThan(0);
    // The connection is replaced (another machine) before the old probes answer.
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 2 }) });
    for (const a of firstRound) a.resolve({ installed: a.binary === "claude" });
    await flush();
    expect(r.getSnapshot().agents[H]?.claude).not.toBe(true); // stale answer ignored
    const secondRound = answers.splice(0);
    expect(secondRound.length).toBe(firstRound.length);      // re-probed on the new connection
    for (const a of secondRound) a.resolve({ installed: a.binary === "codex" });
    await flush();
    expect(r.getSnapshot().agents[H]).toMatchObject({ codex: true, claude: false });

    // Editing the SSH target drops the inventory right away.
    await r.configure([{ ...cfg, sshTarget: "other" }]);
    expect(r.getSnapshot().agents[H]).toBeUndefined();
    r._dispose();
  });
});

describe("waitUsable after a version", () => {
  it("ignores the stale usable status and resolves on a newer one", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    handlers["hosts:status"]({ payload: status("connected") });
    const seen = r.statusVersion(H);
    let done = false;
    const w = r.waitUsable(H, undefined, seen).then(() => { done = true; });
    await flush();
    expect(done).toBe(false);
    handlers["hosts:status"]({ payload: status("connected", { sinceMs: 5 }) });
    await w;
    expect(done).toBe(true);
    r._dispose();
  });
});

describe("host epochs", () => {
  it("bump when the Host becomes usable and when its connection is replaced", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    const epoch = () => r.getSnapshot().epochs[H] ?? 0;
    expect(epoch()).toBe(0);
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    expect(epoch()).toBe(1);
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    expect(epoch()).toBe(1);
    handlers["hosts:status"]({ payload: status("offline", { configGeneration: 1 }) });
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 1 }) });
    expect(epoch()).toBe(2);
    handlers["hosts:status"]({ payload: status("connected", { configGeneration: 2 }) });
    expect(epoch()).toBe(3);
    r._dispose();
  });
});

describe("the Local Host (local Daemon mode)", () => {
  const L = "local";
  const lstatus = (s: HostStatus["status"]) => status(s, { host: L });

  it("starts the listeners with no Remote Hosts and applies \"local\" events; never probes agents", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : undefined));
    const r = new HostRegistry();
    await r.init([]);
    expect(r.isConfigured(L)).toBe(false);
    await r.setLocal(true);
    expect(r.isConfigured(L)).toBe(false);
    expect(r.isAvailable(L)).toBe(true);
    expect(r.getSnapshot().configs).toEqual([]);
    expect(invoke.mock.calls.map(c => c[0])).toEqual(["hosts_configure", "hosts_available", "hosts_status", "hosts_status"]);
    expect(invoke.mock.calls[0][1]).toEqual({ hosts: [] });
    handlers["hosts:status"]({ payload: lstatus("connected") });
    handlers["hosts:terminals"]({ payload: { host: L, list: [] } });
    expect(r.isUsable(L)).toBe(true);
    expect(r.getSnapshot().live[L]).toEqual([]);
    await flush();
    expect(invoke.mock.calls.filter(c => c[0] === "host_call")).toEqual([]);
    await expect(r.waitUsable(L)).resolves.toBeUndefined();
    r._dispose();
  });

  it("configure keeps the Local Host, configure([]) included", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    await r.setLocal(true);
    handlers["hosts:status"]({ payload: lstatus("connected") });
    handlers["hosts:terminals"]({ payload: { host: L, list: [] } });
    await r.configure([]);
    expect(r.isConfigured(L)).toBe(false);
    expect(r.isAvailable(L)).toBe(true);
    expect(r.isUsable(L)).toBe(true);
    expect(r.getSnapshot().live[L]).toEqual([]);
    const configures = invoke.mock.calls.filter(c => c[0] === "hosts_configure");
    expect(configures[configures.length - 1][1]).toEqual({ hosts: [] });
    r._dispose();
  });

  it("joining a running registry reads the Local Host's status from a fresh snapshot", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [{ status: lstatus("connected"), terminals: [] }, { status: status("offline"), terminals: null }] : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    // Ignored before setLocal: not configured yet.
    expect(r.getStatus(L)).toBeUndefined();
    handlers["hosts:status"]({ payload: status("connected") });
    await r.setLocal(true);
    expect(r.isUsable(L)).toBe(true);
    expect(r.getSnapshot().live[L]).toEqual([]);
    // The fresh snapshot only fills in the Local Host.
    expect(r.getStatus(H)?.status).toBe("connected");
    r._dispose();
  });

  it("without setLocal, \"local\" events are ignored (in-process mode)", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "hosts_status" ? [] : undefined));
    const r = new HostRegistry();
    await r.init([cfg]);
    handlers["hosts:status"]({ payload: lstatus("connected") });
    handlers["hosts:terminals"]({ payload: { host: L, list: [] } });
    expect(r.getStatus(L)).toBeUndefined();
    expect(L in r.getSnapshot().live).toBe(false);
    await expect(r.waitUsable(L)).rejects.toMatchObject({ code: "unknown-host" });
    r._dispose();
  });
});

import type { AvailableHost } from "./types";
import { cache } from "./cache";
const R = `r_${"a".repeat(64)}`;
const ringHost = (over: Partial<AvailableHost> = {}): AvailableHost => ({
  id: R, aliases: [R], name: "Ring machine", color: null, daemonKey: "verified-key-a",
  routes: ["relay"], activeRoute: "relay", reachability: { kind: "unknown" }, ...over,
});

describe("registry effective Ring Hosts", () => {
  it("listens before hosts_available; a discovery event wins over the delayed command at zero SSH", async () => {
    const available = deferred<{ sequence: number; hosts: AvailableHost[] }>();
    invoke.mockImplementation(async cmd => cmd === "hosts_available" ? available.p : cmd === "hosts_status" ? [] : undefined);
    const r = new HostRegistry();
    const init = r.init([]);
    await flush();
    expect(Object.keys(handlers).sort()).toEqual(["hosts:available", "hosts:status", "hosts:terminals"]);
    handlers["hosts:available"]({ payload: { sequence: 2, hosts: [ringHost()] } });
    available.resolve({ sequence: 1, hosts: [] });
    await init;
    expect(r.getSnapshot().configs).toEqual([]);
    expect(r.isConfigured(R)).toBe(false);
    expect(r.isAvailable(R)).toBe(true);
    expect(r.hostName(R)).toBe("Ring machine");
    await r.configure([]);
    expect(r.getSnapshot().available).toEqual([ringHost()]);
    r._dispose();
  });

  it("buffers status and Terminals emitted before discovery, then accepts only newer per-field snapshots", async () => {
    const available = deferred<{ sequence: number; hosts: AvailableHost[] }>();
    invoke.mockImplementation(async cmd => cmd === "hosts_available" ? available.p : cmd === "hosts_status" ? [{ status: status("offline", { host: R }), terminals: null }] : { installed: false });
    const r = new HostRegistry();
    const init = r.init([]);
    await flush();
    handlers["hosts:status"]({ payload: status("connected", { host: R, configGeneration: 2 }) });
    handlers["hosts:terminals"]({ payload: { host: R, list: [] } });
    available.resolve({ sequence: 1, hosts: [ringHost()] });
    await init;
    expect(r.isUsable(R)).toBe(true);
    await expect(r.waitUsable(R)).resolves.toBeUndefined();
    expect(r.getSnapshot().live[R]).toEqual([]);
    r._dispose();
  });

  it("discovery fences an in-flight status snapshot; revocation keeps cache but withdraws usable access", async () => {
    cache._reset();
    const oldStatus = deferred<HostSnapshot[]>();
    let fetches = 0;
    invoke.mockImplementation(async cmd => {
      if (cmd === "hosts_available") return { sequence: 1, hosts: [ringHost()] };
      if (cmd === "hosts_status") return ++fetches === 1 ? oldStatus.p : [];
      return { installed: false };
    });
    const r = new HostRegistry();
    const init = r.init([]);
    await flush();
    r.applyStatus(status("connected", { host: R, configGeneration: 1 }));
    cache.put(R, "get_all_recent_sessions", { limit: 100 }, ["personal history"]);
    handlers["hosts:available"]({ payload: { sequence: 2, hosts: [] } });
    oldStatus.resolve([{ status: status("connected", { host: R, configGeneration: 1 }), terminals: [] }]);
    await init;
    expect(r.isAvailable(R)).toBe(false);
    expect(r.isUsable(R)).toBe(false);
    await expect(r.waitUsable(R)).rejects.toMatchObject({ code: "unknown-host" });
    expect(cache.get(R, "get_all_recent_sessions", { limit: 100 })?.v).toEqual(["personal history"]);
    r._dispose();
    cache._reset();
  });

  it("uses only verified backend aliases, deduplicates Local and ignores stopped saved-alias status", async () => {
    invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : undefined);
    const r = new HostRegistry();
    await r.init([cfg, { ...cfg, id: "h_zz12cd34" }]);
    r.applyAvailable({ sequence: 1, hosts: [ringHost({ id: H, aliases: [H, R], activeRoute: "ssh", routes: ["ssh", "relay"] })] });
    r.applyStatus(status("connected"));
    expect(r.resolveAlias(R)).toBe(H);
    expect(r.isUsable(R)).toBe(true);
    expect(r.resolveAlias("h_zz12cd34")).toBe("h_zz12cd34");
    await r.configure([{ ...cfg, sshTarget: "new-target" }]);
    expect(r.resolveAlias(R)).toBe(R);
    expect(r.isUsable(H)).toBe(false);
    r.applyAvailable({ sequence: 2, hosts: [ringHost({ id: "local", aliases: ["local", H, R], activeRoute: "local", routes: ["local", "relay"] })] });
    r.applyStatus(status("connected", { host: "local" }));
    r.applyStatus(status("offline"));
    expect(r.dataHost(R)).toBeUndefined();
    expect(r.getStatus(H)?.host).toBe("local");
    expect(r.isUsable(R)).toBe(true);
    r._dispose();
  });
});

it("retargeting fences old status, Terminal lists and agent replies until the new config generation", async () => {
  invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined);
  const r = new HostRegistry();
  await r.init([cfg]);
  r.applyStatus(status("connected", { configGeneration: 10 }));
  await r.configure([{ ...cfg, sshTarget: "different-daemon" }]);
  r.applyStatus(status("connected", { configGeneration: 10 }));
  r.applyTerminals(H, []);
  expect(r.isUsable(H)).toBe(false);
  expect(r.getSnapshot().live[H]).toBeUndefined();
  r.applySnapshot([{ status: status("connected", { configGeneration: 10 }), terminals: [] }], { status: {}, live: {} });
  expect(r.isUsable(H)).toBe(false);
  r.applyStatus(status("connected", { configGeneration: 11 }));
  r.applyTerminals(H, []);
  expect(r.isUsable(H)).toBe(true);
  expect(r.getSnapshot().live[H]).toEqual([]);
  r._dispose();
});

it("waitUsable retains the original verified alias across representative changes and versions do not move backwards", async () => {
  invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined);
  const r = new HostRegistry();
  await r.init([cfg]);
  r.applyAvailable({ sequence: 1, hosts: [ringHost({ id: H, aliases: [H, R], activeRoute: "ssh", routes: ["ssh", "relay"] })] });
  r.applyStatus(status("offline", { configGeneration: 10 }));
  const after = r.statusVersion(R);
  const waiting = r.waitUsable(R, undefined, after);
  // The saved route is retargeted; only original K's new Relay representative may wake R.
  r.applyAvailable({ sequence: 2, hosts: [ringHost()] });
  r.applyStatus(status("connected", { configGeneration: 11 }));
  expect(r.isUsable(R)).toBe(false);
  r.applyStatus(status("connected", { host: R, configGeneration: 12 }));
  await expect(waiting).resolves.toBeUndefined();
  expect(r.statusVersion(R)).toBeGreaterThan(after);
  r._dispose();
});

it("retarget admission guard is synchronous, covers verified aliases and leaves unrelated configured access available", async () => {
  invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined);
  const r = new HostRegistry(), other = "h_zz12cd34";
  await r.init([cfg, { ...cfg, id: other }]);
  r.applyAvailable({ sequence: 1, hosts: [ringHost({ id: H, aliases: [H, R], activeRoute: "ssh", routes: ["ssh", "relay"] })] });
  r.applyStatus(status("connected", { host: other }));
  r.beginRetarget(H);
  expect(r.isRetargeting(H)).toBe(true);
  expect(r.isRetargeting(R)).toBe(true);
  expect(r.isRetargeting(other)).toBe(false);
  expect(r.isUsable(other)).toBe(true);
  r.endRetarget(H);
  expect(r.isRetargeting(H)).toBe(false);
  expect(r.isRetargeting(R)).toBe(false);
  r._dispose();
});

it("publishes available descriptors and cache provenance atomically to registry subscribers", async () => {
  cache._reset();
  invoke.mockImplementation(async cmd => cmd === "hosts_status" ? [] : cmd === "host_call" ? { installed: false } : undefined);
  const r = new HostRegistry(); await r.init([cfg]);
  r.applyAvailable({ sequence: 1, hosts: [ringHost({ id: H, aliases: [H, R] })] });
  const observed: string[] = [];
  const off = r.subscribe(() => { if (r.availableHost(H)?.daemonKey === "replacement") observed.push(cache.dataIdentity(H)); });
  r.applyAvailable({ sequence: 2, hosts: [ringHost({ id: H, aliases: [H], daemonKey: "replacement" })] });
  expect(observed.length).toBeGreaterThan(0);
  expect(observed.every(identity => identity === "daemon:replacement")).toBe(true);
  off(); r._dispose(); cache._reset();
});
