import { describe, expect, it } from "vitest";
import { MAX_FREEZE_RETRIES, MetaSync, fallbackTitle, freezeBackoff, isFreezeRefusal, localEdits, polledTitle } from "./metaSync";
import { reconcile, applyReconcile, tabFromTerminal } from "./reconcile";
import type { Tab } from "../types";
import type { TerminalInfo } from "./types";

const H = "h_ab12cd34";
const info = (uuid: string, sessionId: string | null, title?: string): TerminalInfo =>
  ({ terminal: uuid, spec: { cwd: "/p", agent: "codex", sessionId }, meta: title ? { title } : {}, createdAtMs: 1, pid: 1, exitCode: null });

describe("metaSync", () => {
  it("emits sessionId when a linked tab differs (title-sync link)", () => {
    const m = new MetaSync();
    const before = tabFromTerminal(H, info("u", null, "New Chat"));
    const after: Tab = { ...before, sessionId: "s1", title: "Refactor" };
    for (const e of localEdits([before], [after])) m.markDirty(e.tabId, e.field, e.value);
    const ups = m.takeUpdates([after]);
    expect(ups).toHaveLength(1);
    expect(ups[0]).toMatchObject({ host: H, terminal: "u", sessionId: "s1", meta: { title: "Refactor" } });
    // in flight: not sent twice
    expect(m.takeUpdates([after])).toEqual([]);
  });

  it("emits meta.title on rename", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    for (const e of localEdits([t], [{ ...t, title: "New" }])) m.markDirty(e.tabId, e.field, e.value);
    expect(m.takeUpdates([{ ...t, title: "New" }])[0]).toMatchObject({ meta: { title: "New" } });
    expect(m.takeUpdates([{ ...t, title: "New" }])[0]?.sessionId).toBeUndefined();
  });

  it("nothing when equal", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "Same"));
    expect(localEdits([t], [{ ...t }])).toEqual([]);
    expect(m.takeUpdates([t])).toEqual([]);
  });

  it("nothing for local tabs", () => {
    const local: Tab = { id: "terminal-1", type: "terminal", title: "A" };
    expect(localEdits([local], [{ ...local, title: "B", sessionId: "s" }])).toEqual([]);
    const m = new MetaSync();
    m.markDirty("terminal-1", "title", "B");
    expect(m.takeUpdates([{ ...local, title: "B" }])).toEqual([]);
  });

  it("local Daemon Tabs send their updates to the wire Host \"local\"", () => {
    const m = new MetaSync();
    const before = tabFromTerminal(undefined, info("u", null, "New Chat"));
    expect(before.host).toBeUndefined();
    const after: Tab = { ...before, sessionId: "s1" };
    for (const e of localEdits([before], [after])) m.markDirty(e.tabId, e.field, e.value);
    const [u] = m.takeUpdates([after]);
    expect(u).toMatchObject({ host: "local", terminal: "u", sessionId: "s1" });
    m.settled(u, true);
    m.observe("local", [info("u", "s1", "New Chat")], [after]);
    expect(m.isDirty(after.id, "sessionId")).toBe(false);
  });

  it("echo clears the entry; failure retries once then drops", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    m.markDirty(t.id, "title", "New");
    let u = m.takeUpdates([t])[0];
    m.settled(u, true);
    m.observe(H, [info("u", "s1", "New")], [t]);
    expect(m.isDirty(t.id, "title")).toBe(false);

    m.markDirty(t.id, "title", "X");
    u = m.takeUpdates([t])[0];
    m.settled(u, false);
    expect(m.isDirty(t.id, "title")).toBe(true);
    u = m.takeUpdates([t])[0];
    expect(u.meta).toEqual({ title: "X" });
    m.settled(u, false);
    expect(m.isDirty(t.id, "title")).toBe(false);
    expect(m.takeUpdates([t])).toEqual([]);
  });

  // The Daemon linked the agent's own session (xshell#36) while the Desktop's guess was in
  // flight: the list that says so arrives before the update settles. App reconciles the same
  // list again once the update settles, which then drops the entry and lets the list win.
  it("inflight entry contradicted, then acked, then re-observe of the same list drops it", () => {
    const m = new MetaSync();
    const before = tabFromTerminal(H, info("u", null, "New Chat"));
    const guessed: Tab = { ...before, sessionId: "guess" };
    for (const e of localEdits([before], [guessed])) m.markDirty(e.tabId, e.field, e.value);
    const [u] = m.takeUpdates([guessed]);
    const list = [info("u", "agent", "New Chat")];
    m.observe(H, list, [guessed]);
    // In flight: kept, and reconcile does not apply the listed session over it.
    expect(m.isDirty(guessed.id, "sessionId")).toBe(true);
    m.settled(u, true);
    m.observe(H, list, [guessed]);
    expect(m.isDirty(guessed.id, "sessionId")).toBe(false);
    // Before the update settled the list could not win; now it does.
    const d = reconcile([guessed], H, list, new Set(), (id, f) => m.isDirty(id, f));
    const { tabs } = applyReconcile({ tabs: [guessed], groups: [], activeLeafByGroup: {} }, d);
    expect(tabs.find(t => t.id === guessed.id)?.sessionId).toBe("agent");
  });

  it("refused update (the agent's session wins) drops after its retry and the list applies", () => {
    const m = new MetaSync();
    const before = tabFromTerminal(H, info("u", null, "New Chat"));
    const guessed: Tab = { ...before, sessionId: "guess" };
    for (const e of localEdits([before], [guessed])) m.markDirty(e.tabId, e.field, e.value);
    const list = [info("u", "agent", "New Chat")];
    for (let i = 0; i < 2; i++) {
      const [u] = m.takeUpdates([guessed]);
      m.observe(H, list, [guessed]);
      m.settled(u, false);
    }
    expect(m.isDirty(guessed.id, "sessionId")).toBe(false);
    const d = reconcile([guessed], H, list, new Set(), (id, f) => m.isDirty(id, f));
    const { tabs } = applyReconcile({ tabs: [guessed], groups: [], activeLeafByGroup: {} }, d);
    expect(tabs.find(t => t.id === guessed.id)?.sessionId).toBe("agent");
  });
});

// Two Desktops (A, B) on one Terminal. The daemon list is the only channel between them.
describe("metaSync without echo loops (amendment 17)", () => {
  function desktop() {
    const m = new MetaSync();
    let tabs: Tab[] = [];
    const sent: { title?: string; sessionId?: string }[] = [];
    return {
      m, sent,
      get tabs() { return tabs; },
      receive(list: TerminalInfo[]) {
        m.observe(H, list, tabs);
        const d = reconcile(tabs, H, list, new Set(), (id, f) => m.isDirty(id, f));
        tabs = applyReconcile({ tabs, groups: [], activeLeafByGroup: {} }, d).tabs;
        this.flush();
      },
      edit(patch: Partial<Tab>) {
        const next = tabs.map(t => ({ ...t, ...patch }));
        for (const e of localEdits(tabs, next)) m.markDirty(e.tabId, e.field, e.value);
        tabs = next;
        this.flush();
      },
      flush() {
        for (const u of m.takeUpdates(tabs)) { sent.push({ title: u.meta?.title, sessionId: u.sessionId }); m.settled(u, true); }
      },
    };
  }

  it("incoming rename/branch from another Desktop is not echoed", () => {
    const a = desktop();
    a.receive([info("u", "s1", "Start")]);
    a.receive([info("u", "s2", "Renamed elsewhere")]);
    expect(a.tabs[0]).toMatchObject({ title: "Renamed elsewhere", sessionId: "s2" });
    expect(a.sent).toEqual([]);
  });

  it("local edit interleaved with an incoming one converges to the last writer without loops", () => {
    const a = desktop();
    const b = desktop();
    let daemon = [info("u", "s1", "Start")];
    a.receive(daemon); b.receive(daemon);
    // A renames locally; before its update reaches the daemon, B's rename lands.
    a.edit({ title: "From A" });
    b.edit({ title: "From B" });
    daemon = [info("u", "s1", "From B")];      // B's update applied first
    a.receive(daemon); b.receive(daemon);
    daemon = [info("u", "s1", "From A")];      // then A's (last writer)
    a.receive(daemon); b.receive(daemon);
    expect(a.tabs[0].title).toBe("From A");
    expect(b.tabs[0].title).toBe("From A");
    expect(a.sent).toEqual([{ title: "From A", sessionId: undefined }]);
    expect(b.sent).toEqual([{ title: "From B", sessionId: undefined }]);
    // nothing further is sent: no loop
    a.receive(daemon); b.receive(daemon);
    expect(a.sent).toHaveLength(1);
    expect(b.sent).toHaveLength(1);
    expect(a.m.isDirty(a.tabs[0].id, "title")).toBe(false);
  });
});

describe("shared names stay outside automatic MetaSync", () => {
  it("observed_custom_title_never_becomes_local_edit", () => {
    const before = tabFromTerminal(H, info("u", "s", "Auto"));
    const after = { ...before, customTitle: "Shared" };
    expect(localEdits([before], [after])).toEqual([]);
    const m = new MetaSync();
    const observed = { ...info("u", "s", "Auto"), meta: { title: "Auto", customTitle: "Shared" } };
    m.observe(H, [observed], [before]);
    const d = reconcile([before], H, [observed], new Set(), (id, f) => m.isDirty(id, f));
    expect(d.update[0].customTitle).toBe("Shared");
    expect(m.takeUpdates(d.update)).toEqual([]);
  });
  it("automatic_poll_update_preserves_custom_title_and_sends_only_automatic_field", () => {
    const m = new MetaSync();
    const before = { ...tabFromTerminal(H, info("u", "s", "Old")), customTitle: "Shared" };
    const after = { ...before, title: "Latest automatic" };
    for (const e of localEdits([before], [after])) m.markDirty(e.tabId, e.field, e.value);
    const [update] = m.takeUpdates([after]);
    expect(update.meta).toEqual({ title: "Latest automatic" });
    expect(after.customTitle).toBe("Shared");
  });
  it("removed_automatic_and_custom_keys_use_fallback_without_echo", () => {
    const m = new MetaSync();
    const before = { ...tabFromTerminal(H, info("u", "s", "Old")), customTitle: "Shared" };
    const listed = info("u", "s");
    m.observe(H, [listed], [before]);
    const d = reconcile([before], H, [listed], new Set(), (id, f) => m.isDirty(id, f));
    expect(d.update[0].title).toBe("Session");
    expect(d.update[0].customTitle).toBeUndefined();
    expect(m.takeUpdates(d.update)).toEqual([]);
  });
});

describe("metaSync: a frozen Daemon (B17)", () => {
  const frozen = { code: "remote", message: "xshelld is upgrading or shutting down" };
  const clock = () => { const c = { t: 1000, now: () => c.t }; return c; };
  const make = (c: { now: () => number }, logs: string[] = []) => new MetaSync(h => h, c.now, m => logs.push(m));

  it("keeps an edit refused while frozen, retries it with backoff on the same connection, and it arrives once", () => {
    const c = clock();
    const m = make(c);
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    const renamed = { ...t, title: "New" };
    m.markDirty(t.id, "title", "New");
    const [first] = m.takeUpdates([renamed]);
    m.settled(first, false, frozen);
    expect(m.isDirty(t.id, "title")).toBe(true);
    expect(m.nextKeptIn()).toBe(freezeBackoff(1));
    expect(m.takeUpdates([renamed])).toEqual([]); // not due yet
    c.t += freezeBackoff(1);
    const [second] = m.takeUpdates([renamed]);
    expect(second).toMatchObject({ meta: { title: "New" } });
    m.settled(second, false, frozen); // still frozen: more than the one retry of other failures
    c.t += freezeBackoff(2);
    const [third] = m.takeUpdates([renamed]);
    expect(m.takeUpdates([renamed])).toEqual([]);
    m.settled(third, true); // thawed
    m.observe(H, [info("u", "s1", "New")], [renamed]);
    expect(m.isDirty(t.id, "title")).toBe(false);
    expect(m.takeUpdates([renamed])).toEqual([]);
  });

  it("drops a kept edit after the retry bound, with a log line", () => {
    const c = clock();
    const logs: string[] = [];
    const m = make(c, logs);
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    m.markDirty(t.id, "title", "A");
    for (let i = 0; i <= MAX_FREEZE_RETRIES; i++) {
      c.t += 60_000;
      const [u] = m.takeUpdates([t]);
      expect(u).toBeDefined();
      m.settled(u, false, frozen);
    }
    expect(m.isDirty(t.id, "title")).toBe(false);
    expect(logs.join("\n")).toContain("stayed frozen");
  });

  it("drops a kept edit when the Tab is bound to another Host or Terminal", () => {
    const c = clock();
    const logs: string[] = [];
    const m = make(c, logs);
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    m.markDirty(t.id, "title", "A");
    m.settled(m.takeUpdates([t])[0], false, frozen);
    c.t += 60_000;
    expect(m.takeUpdates([{ ...t, host: "h_other000" }])).toEqual([]);
    expect(m.isDirty(t.id, "title")).toBe(false);
    expect(logs).toHaveLength(1);
  });

  it("a newer edit of the same field replaces the kept one", () => {
    const c = clock();
    const m = make(c);
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    m.markDirty(t.id, "title", "A");
    m.settled(m.takeUpdates([t])[0], false, frozen);
    m.markDirty(t.id, "title", "B");
    expect(m.takeUpdates([t]).map(x => x.meta?.title)).toEqual(["B"]);
  });

  it("a late reply to an older attempt never settles a newer edit (A -> B -> A)", () => {
    const m = make(clock());
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    m.markDirty(t.id, "title", "A");
    const [a1] = m.takeUpdates([t]);
    m.markDirty(t.id, "title", "B");
    m.markDirty(t.id, "title", "A");
    const [a2] = m.takeUpdates([t]);
    expect(a2.tokens.title).not.toBe(a1.tokens.title);
    m.settled(a1, true); // the late reply to the first A
    expect(m.takeUpdates([t])).toEqual([]); // a2 still in flight, not settled by a1
    m.settled(a1, false, { code: "remote", message: "invalid" });
    m.settled(a2, false, { code: "remote", message: "invalid" }); // a2's own failure: one retry
    expect(m.takeUpdates([t]).map(x => x.meta?.title)).toEqual(["A"]);
  });

  it("offline, busy and incompatible keep the rule from before: one retry, then dropped", () => {
    for (const code of ["offline", "busy", "incompatible"]) {
      const m = make(clock());
      const t = tabFromTerminal(H, info("u", "s1", "Old"));
      m.markDirty(t.id, "title", "A");
      m.settled(m.takeUpdates([t])[0], false, { code, message: "x" });
      m.settled(m.takeUpdates([t])[0], false, { code, message: "x" });
      expect(m.isDirty(t.id, "title")).toBe(false);
    }
    expect(isFreezeRefusal({ code: "remote", message: "restart failed: xshelld is upgrading or shutting down" })).toBe(true);
    expect(isFreezeRefusal({ code: "offline", message: "xshelld is upgrading or shutting down" })).toBe(false);
  });
});

// Lesani/xshell#161: the bare `Session <id>` fallback never replaces a real title, and a title
// write is bound to its session and skipped when the Terminal already has it.
describe("title sync of fallback titles", () => {
  const sid = "01a2528a-0312-7391-8fe1-e36fbafe41f7";

  it("the poll never puts the fallback over another title", () => {
    expect(fallbackTitle(sid)).toBe("Session 01a2528a");
    expect(polledTitle("Reply with only the word ready.", "Session 01a2528a", sid)).toBeNull();
    expect(polledTitle("New Chat", "Session 01a2528a", sid)).toBeNull();
    // No title yet, or the fallback already: the listing's title.
    expect(polledTitle("", "Session 01a2528a", sid)).toBe("Session 01a2528a");
    expect(polledTitle("Session 01a2528a", "Fix the build", sid)).toBe("Fix the build");
    expect(polledTitle("Old", "Renamed", sid)).toBe("Renamed");
    expect(polledTitle("Same", "Same", sid)).toBeNull();
    // Another session's fallback form is an ordinary title.
    expect(polledTitle("Real", "Session 99999999", sid)).toBe("Session 99999999");
  });

  it("a title computed for another session is dropped before it is sent", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    for (const e of localEdits([t], [{ ...t, title: "For s1" }])) m.markDirty(e.tabId, e.field, e.value, e.session);
    // Relinked to s2 before the edit went out.
    const relinked: Tab = { ...t, sessionId: "s2", title: "For s1" };
    expect(m.takeUpdates([relinked])).toEqual([]);
    expect(m.isDirty(t.id, "title")).toBe(false);
    // On the same session it is sent.
    m.markDirty(t.id, "title", "For s1", "s1");
    expect(m.takeUpdates([{ ...t, title: "For s1" }])[0]).toMatchObject({ meta: { title: "For s1" } });
  });

  it("a title the Terminal is already listed with is not written", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "Old"));
    // The Daemon replaced the fallback itself; the list says so before this Desktop writes.
    m.observe(H, [info("u", "s1", "Real title")], [t]);
    m.markDirty(t.id, "title", "Real title", "s1");
    expect(m.takeUpdates([{ ...t, title: "Real title" }])).toEqual([]);
    expect(m.isDirty(t.id, "title")).toBe(false);
  });

  it("A -> B -> A is still written while B is in flight", () => {
    const m = new MetaSync();
    const t = tabFromTerminal(H, info("u", "s1", "A"));
    m.observe(H, [info("u", "s1", "A")], [t]);
    m.markDirty(t.id, "title", "B", "s1");
    expect(m.takeUpdates([{ ...t, title: "B" }])[0]).toMatchObject({ meta: { title: "B" } });
    m.markDirty(t.id, "title", "A", "s1");
    expect(m.takeUpdates([{ ...t, title: "A" }])[0]).toMatchObject({ meta: { title: "A" } });
  });
});
