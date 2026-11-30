import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ATTENDED_IDLE_MS, ATTENDED_RENEW_MS, ATTENDED_TTL_MS, ATTENDED_WITHDRAW_RETRY_MS, AttendanceReporter, attendedTerminals, recentlyActive, type VisibleTerminal } from "./attended";

const a: VisibleTerminal = { host: "local", terminal: "t-a", link: 1 };
const b: VisibleTerminal = { host: "local", terminal: "t-b", link: 1 };
const r: VisibleTerminal = { host: "h_remote00", terminal: "t-r", link: 4 };

describe("which Terminals are attended", () => {
  const base = { focused: true, visible: [b, a, r, a], lastActivity: 1000, now: 2000 };
  it("needs focus, a visible Tab and recent activity, all at once", async () => {
    expect([...attendedTerminals(base)]).toEqual([["local", { link: 1, terminals: ["t-a", "t-b"] }], ["h_remote00", { link: 4, terminals: ["t-r"] }]]);
    expect(attendedTerminals({ ...base, focused: false }).size).toBe(0);
    expect(attendedTerminals({ ...base, visible: [] }).size).toBe(0);
    expect(attendedTerminals({ ...base, lastActivity: null }).size).toBe(0);
  });
  it("stops after five idle minutes, to the millisecond", async () => {
    expect(ATTENDED_IDLE_MS).toBe(300_000);
    expect(attendedTerminals({ ...base, now: 1000 + ATTENDED_IDLE_MS - 1 }).size).toBe(2);
    expect(attendedTerminals({ ...base, now: 1000 + ATTENDED_IDLE_MS }).size).toBe(0);
  });
  it("treats a clock that went backwards as idle", async () => {
    expect(recentlyActive(1000, 999)).toBe(false);
    expect(recentlyActive(1000, 1000)).toBe(true);
  });
  it("the lease outlives two missed renewals but not a dead Desktop for long", async () => {
    expect(ATTENDED_TTL_MS).toBe(90_000);
    expect(ATTENDED_RENEW_MS).toBe(30_000);
  });
});

describe("AttendanceReporter", () => {
  let sent: [string, string[], number][];
  let fail: boolean;
  let reporter: AttendanceReporter;
  const setTimeoutSpy = vi.fn((cb: () => void, ms: number) => setTimeout(cb, ms));
  beforeEach(() => {
    vi.useFakeTimers(); vi.setSystemTime(1_000_000);
    sent = []; fail = false; setTimeoutSpy.mockClear();
    reporter = new AttendanceReporter({
      now: () => Date.now(),
      send: async (host, terminals, ttlMs) => { sent.push([host, terminals, ttlMs]); if (fail) throw new Error("offline"); },
      setTimeout: setTimeoutSpy,
      clearTimeout: h => clearTimeout(h as ReturnType<typeof setTimeout>),
    });
  });
  afterEach(() => { reporter.dispose(); vi.useRealTimers(); });
  const take = () => sent.splice(0);
  const flush = () => vi.advanceTimersByTimeAsync(0);
  // What the Daemon holds, given the reports that went out.
  const blur = () => reporter.update(false, [a]);

  it("reports nothing until there is focus, a visible Terminal and activity", async () => {
    reporter.update(true, [a]);
    expect(take()).toEqual([]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
    reporter.activity();
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
    await flush(); expect(vi.getTimerCount()).toBe(1);
  });

  it("ends the lease at once on blur and takes it again on focus", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    reporter.update(false, [a]);
    expect(take()).toEqual([["local", [], 0]]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(take()).toEqual([]);
    // Focus alone, after the idle time, is not attendance; the first input is.
    reporter.update(true, [a]);
    expect(take()).toEqual([]);
    reporter.activity();
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
  });

  it("sends the changed set at once on a Tab or group switch, per Host", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    reporter.update(true, [b]);
    expect(take()).toEqual([["local", ["t-b"], ATTENDED_TTL_MS]]);
    // A group with panes of two Hosts.
    reporter.update(true, [b, r]);
    expect(take()).toEqual([["h_remote00", ["t-r"], ATTENDED_TTL_MS]]);
    // Only the remote Tab stays: the local Daemon's lease ends, the remote one is unchanged.
    reporter.update(true, [r]);
    expect(take()).toEqual([["local", [], 0]]);
    // The Tab is closed.
    reporter.update(true, []);
    expect(take()).toEqual([["h_remote00", [], 0]]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
  });

  it("sends the same set again on a new link", async () => {
    reporter.activity(); reporter.update(true, [r]); take();
    reporter.update(true, [{ ...r }]);
    expect(take()).toEqual([]);
    reporter.update(true, [{ ...r, link: 5 }]);
    expect(take()).toEqual([["h_remote00", ["t-r"], ATTENDED_TTL_MS]]);
  });

  it("renews every 30 s while in use, with one timer", async () => {
    reporter.activity(); reporter.update(true, [a, r]); take();
    for (let i = 1; i <= 4; i++) {
      await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS - 1);
      expect(take()).toEqual([]);
      reporter.activity();
      await vi.advanceTimersByTimeAsync(1);
      expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS], ["h_remote00", ["t-r"], ATTENDED_TTL_MS]]);
      await flush(); expect(vi.getTimerCount()).toBe(1);
    }
  });

  it("ends the lease when five minutes pass without activity, and not before", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS - 1);
    // Renewed nine times meanwhile, never ended.
    const renewals = take();
    expect(renewals).toHaveLength(9);
    expect(renewals.every(([, t, ttl]) => t.length === 1 && ttl === ATTENDED_TTL_MS)).toBe(true);
    await vi.advanceTimersByTimeAsync(1);
    expect(take()).toEqual([["local", [], 0]]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS);
    expect(take()).toEqual([]);
    reporter.activity();
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
  });

  it("activity while active sends nothing and moves the idle deadline", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    await vi.advanceTimersByTimeAsync(10_000);
    const timers = setTimeoutSpy.mock.calls.length;
    for (let i = 0; i < 100; i++) reporter.activity();
    expect(take()).toEqual([]);
    expect(setTimeoutSpy.mock.calls.length).toBe(timers);
    await vi.advanceTimersByTimeAsync(ATTENDED_IDLE_MS - 1);
    expect(take().some(([, t]) => t.length === 0)).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(take()).toEqual([["local", [], 0]]);
  });

  it("sends a failed report again at the next renewal", async () => {
    fail = true;
    reporter.activity(); reporter.update(true, [a]);
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
    await vi.advanceTimersByTimeAsync(0);
    fail = false;
    // Not on every render or input: once per renewal interval.
    reporter.update(true, [a]);
    await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS - 1);
    expect(take().length).toBeLessThanOrEqual(1);
    await vi.advanceTimersByTimeAsync(1);
    reporter.activity();
    await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS);
    expect(take().pop()).toEqual(["local", ["t-a"], ATTENDED_TTL_MS]);
  });

  it("withdraws a lease whose renewal failed: blur", async () => {
    reporter.activity(); reporter.update(true, [a]);
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
    // The renewal fails; the lease delivered before it is still running at the Daemon.
    fail = true;
    await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS);
    expect(take()).toEqual([["local", ["t-a"], ATTENDED_TTL_MS]]);
    fail = false;
    await vi.advanceTimersByTimeAsync(1000);
    take();
    blur();
    expect(take()).toEqual([["local", [], 0]]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
  });

  it("withdraws a lease whose renewal failed: Tab close", async () => {
    reporter.activity(); reporter.update(true, [a, r]); take();
    fail = true;
    await vi.advanceTimersByTimeAsync(ATTENDED_RENEW_MS);
    take();
    fail = false;
    await vi.advanceTimersByTimeAsync(1000);
    take();
    reporter.update(true, [r]);
    // The closed Tab's Daemon is told; the other Host's failed renewal is sent again.
    expect(take()).toEqual([["local", [], 0], ["h_remote00", ["t-r"], ATTENDED_TTL_MS]]);
  });

  it("keeps trying a withdrawal that does not go out, until the lease is over", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    fail = true;
    blur();
    expect(take()).toEqual([["local", [], 0]]);
    // Renders meanwhile do not send it again and again.
    blur(); blur();
    expect(take()).toEqual([]);
    await vi.advanceTimersByTimeAsync(ATTENDED_WITHDRAW_RETRY_MS);
    expect(take()).toEqual([["local", [], 0]]);
    fail = false;
    await vi.advanceTimersByTimeAsync(ATTENDED_WITHDRAW_RETRY_MS);
    expect(take()).toEqual([["local", [], 0]]);
    await vi.advanceTimersByTimeAsync(ATTENDED_TTL_MS);
    expect(take()).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
    // Never delivered: it stops when the lease has run out by itself.
    reporter.activity(); reporter.update(true, [a]); take();
    fail = true;
    blur();
    await vi.advanceTimersByTimeAsync(ATTENDED_TTL_MS + ATTENDED_WITHDRAW_RETRY_MS);
    const tries = take();
    expect(tries.length).toBe(ATTENDED_TTL_MS / ATTENDED_WITHDRAW_RETRY_MS);
    expect(tries.every(([, t]) => t.length === 0)).toBe(true);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("a person who comes back while a withdrawal is on its way is reported again", async () => {
    reporter.activity(); reporter.update(true, [a]); take();
    blur();
    reporter.update(true, [a]);
    expect(take()).toEqual([["local", [], 0], ["local", ["t-a"], ATTENDED_TTL_MS]]);
    await flush();
    // The withdrawal's answer does not forget the new lease.
    blur();
    expect(take()).toEqual([["local", [], 0]]);
  });

  it("ends every lease when disposed", async () => {
    reporter.activity(); reporter.update(true, [a, r]); take();
    reporter.dispose();
    expect(take()).toEqual([["local", [], 0], ["h_remote00", [], 0]]);
    await flush(); expect(vi.getTimerCount()).toBe(0);
  });
});
