import { describe, expect, it, vi } from "vitest";
const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invoke(...a), Channel: class {} }));
import { RelaunchGuard } from "./relaunchGuard";
import { relaunchTerminal } from "../hosts/terminalTransport";
import type { Tab } from "../types";

const tab: Tab = { id: "remote-u9", type: "terminal", title: "T", host: "h_ab12cd34", terminal: "u9", sessionId: "s" };

describe("RelaunchGuard (B10)", () => {
  it("two submissions before anything renders start one Relaunch", async () => {
    let finish!: () => void;
    invoke.mockImplementation(() => new Promise<void>(r => { finish = r; }));
    const g = new RelaunchGuard();
    const a = g.run(() => relaunchTerminal(tab, { startupParameters: ["--model opus"] }));
    const b = g.run(() => relaunchTerminal(tab, { skipPermissions: true }));
    expect(b).toBeNull();
    expect(g.busy).toBe(true);
    expect(invoke).toHaveBeenCalledTimes(1);
    finish();
    await a;
    expect(g.busy).toBe(false);
    invoke.mockResolvedValue({ pid: 1 });
    await g.run(() => relaunchTerminal(tab, { skipPermissions: true }));
    expect(invoke).toHaveBeenCalledTimes(2);
  });
  it("frees itself after a failure", async () => {
    const g = new RelaunchGuard();
    await expect(g.run(() => Promise.reject(new Error("refused")))).rejects.toThrow("refused");
    expect(g.busy).toBe(false);
    await expect(g.run(() => { throw new Error("sync"); })).rejects.toThrow("sync");
    expect(g.busy).toBe(false);
  });
});

describe("BindingRevision (B9)", () => {
  it("goes up on every change, also back to an earlier key (A -> B -> A)", async () => {
    const { BindingRevision } = await import("./relaunchGuard");
    const r = new BindingRevision();
    const a = r.observe("A");
    expect(r.observe("A")).toBe(a);
    const b = r.observe("B");
    const a2 = r.observe("A");
    expect(new Set([a, b, a2]).size).toBe(3);
    expect(r.current).toBe(a2);
  });
});
