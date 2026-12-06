import { describe, expect, it, vi } from "vitest";
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => undefined, set: async () => {} }) }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null), Channel: class {} }));
import { OfferedParameters, OFFERED_SETTING, knownTerminalLists } from "./offeredParameters";
import { heldByAgent } from "./startupParameters";
import type { TerminalInfo } from "../hosts/types";

const tick = (ms = 0) => new Promise(r => setTimeout(r, ms));
const info = (params: string[], terminal = "u1", agent = "claude"): TerminalInfo => ({
  terminal, spec: { cwd: "/p", agent, sessionId: "s", startupParameters: params }, meta: {}, createdAtMs: 1, pid: 2, exitCode: null,
});

function fakeStore(initial: Record<string, unknown> = {}) {
  const disk: Record<string, unknown> = { ...initial };
  const sets: unknown[] = [];
  const store = {
    get: async <T,>(k: string) => disk[k] as T | undefined,
    set: async (k: string, v: unknown) => { const copy = JSON.parse(JSON.stringify(v)); sets.push(copy); disk[k] = copy; },
  };
  return { disk, sets, store };
}

describe("OfferedParameters", () => {
  it("load decodes the stored value", async () => {
    const { store } = fakeStore({ [OFFERED_SETTING]: { version: 1, agents: { claude: ["--model opus", 7], gemini: ["--x"] } } });
    const o = new OfferedParameters(async () => store);
    await o.load();
    expect(o.getSnapshot()).toEqual({ claude: ["--model opus"] });
  });

  it("an unreadable store gives {} and keeps working in memory", async () => {
    const o = new OfferedParameters(async () => { throw new Error("broken"); });
    await o.load();
    expect(o.getSnapshot()).toEqual({});
    o.added("claude", ["--verbose"]);
    await o.flush();
    expect(o.getSnapshot()).toEqual({ claude: ["--verbose"] });
  });

  it("seen writes once for new entries and not again for the same lists", async () => {
    const { sets, disk, store } = fakeStore();
    const o = new OfferedParameters(async () => store);
    await o.load();
    const held = heldByAgent([[info(["--model opus"])]]);
    o.seen(held);
    await o.flush();
    o.seen(held);
    o.seen(heldByAgent([[info(["--model opus"]), info([], "u2")]]));
    await o.flush();
    expect(sets).toHaveLength(1);
    expect(disk[OFFERED_SETTING]).toEqual({ version: 1, agents: { claude: ["--model opus"] } });
  });

  it("added and remove write; nothing is written when they change nothing", async () => {
    const { sets, disk, store } = fakeStore();
    const o = new OfferedParameters(async () => store);
    await o.load();
    o.added("codex", ["-m o4", "--search"]);
    o.remove("codex", "-m o4");
    o.remove("codex", "--never-there");
    o.added("codex", []);
    await o.flush();
    expect(sets).toHaveLength(2);
    expect(disk[OFFERED_SETTING]).toEqual({ version: 1, agents: { codex: ["--search"] } });
  });

  it("serializes writes: a slow first write does not overwrite a later one", async () => {
    const disk: Record<string, unknown> = {};
    let releaseFirst!: () => void;
    const first = new Promise<void>(r => { releaseFirst = r; });
    let writes = 0;
    const store = { get: async <T,>(k: string) => disk[k] as T | undefined, set: async (k: string, v: unknown) => { const copy = JSON.parse(JSON.stringify(v)); if (writes++ === 0) await first; disk[k] = copy; } };
    const o = new OfferedParameters(async () => store);
    await o.load();
    o.added("claude", ["--a"]);
    await tick();
    o.added("claude", ["--b"]);
    await tick();
    releaseFirst();
    await o.flush();
    expect(disk[OFFERED_SETTING]).toEqual({ version: 1, agents: { claude: ["--a", "--b"] } });
  });

  it("replays edits made before the load over the stored value (B13)", async () => {
    let releaseGet!: () => void;
    const gate = new Promise<void>(r => { releaseGet = r; });
    const disk: Record<string, unknown> = { [OFFERED_SETTING]: { version: 1, agents: { claude: ["--stored", "--gone"] } } };
    const store = { get: async <T,>(k: string) => { await gate; return disk[k] as T | undefined; }, set: async (k: string, v: unknown) => { disk[k] = JSON.parse(JSON.stringify(v)); } };
    const o = new OfferedParameters(async () => store);
    o.added("claude", ["--early"]);
    o.remove("claude", "--gone");
    expect(o.getSnapshot()).toEqual({ claude: ["--early"] });
    releaseGet();
    await o.load();
    await o.flush();
    expect(o.getSnapshot()).toEqual({ claude: ["--stored", "--early"] });
    expect(disk[OFFERED_SETTING]).toEqual({ version: 1, agents: { claude: ["--stored", "--early"] } });
  });
});

describe("knownTerminalLists", () => {
  it("takes live lists, and cached lists only for Hosts without a live list", () => {
    const live = { r_a: [info(["--live"])], r_b: [], r_c: null };
    const cached: Record<string, TerminalInfo[]> = { r_a: [info(["--old-a"])], r_b: [info(["--old-b"])], r_c: [info(["--old-c"])], r_d: [info(["--old-d"])] };
    const lists = knownTerminalLists({ live }, h => cached[h] ?? null, () => ["r_a", "r_b", "r_c", "r_d", "r_e"]);
    const params = lists.map(l => l.flatMap(t => t.spec.startupParameters ?? []));
    // r_b's authoritative empty list supersedes its cache (B12).
    expect(params).toEqual([["--live"], [], ["--old-c"], ["--old-d"]]);
  });
});
