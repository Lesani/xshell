import { describe, expect, it, vi } from "vitest";
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
import { HostUpdates, type AllRun } from "./hostUpdate";
import { updateTargetKey } from "./skippedVersions";
import { dismissPlan, fromVersion, hostsNotice, localSwitching, progressKey, pruneAcks, updatable, updateError, type Acks } from "./updateNotice";
import type { HostStatus } from "./types";

// The rules table of the Hosts Update Notice (plan fine-update-notice-slice1, section 2).
const A = { id: "r_a", name: "box-a" }, B = { id: "r_b", name: "box-b" }, C = { id: "r_c", name: "box-c" };
const offered = (host: string, version = "1.7.0", patch: Partial<HostStatus> = {}): HostStatus => ({ host, status: "upgrade-pending", phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0", protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 1, linkGeneration: 1, updateAction: "update", updateSource: "release", updateVersion: version, ...patch });
const current = (host: string): HostStatus => ({ ...offered(host), status: "connected", updateAction: null, updateSource: null, updateVersion: null, daemonVersion: "1.7.0" });
const failed = (host: string, patch: Partial<HostStatus> = {}): HostStatus => ({ ...offered(host), lastError: "stage failed", errorHint: "update-failed", ...patch });
const idle = () => new HostUpdates(vi.fn() as never, () => undefined, () => () => {}).getSnapshot();
type Updates = ReturnType<typeof idle>;
const loaded = (skipped: Record<string, string> = {}) => ({ loaded: true, skipped });
const skipOf = (s: HostStatus) => ({ [s.host]: updateTargetKey(s)! });

function notice(status: Record<string, HostStatus>, opts: { updates?: Partial<Updates>; skips?: ReturnType<typeof loaded>; acks?: Acks; hosts?: { id: string; name: string }[] } = {}) {
  return hostsNotice({ hosts: opts.hosts ?? [A, B, C], status, updates: { ...idle(), ...opts.updates }, skips: opts.skips ?? loaded(), acks: opts.acks ?? {} });
}
const ids = (n: ReturnType<typeof notice>) => n?.machines.map(m => m.host.id);
const run = (patch: Partial<AllRun> = {}): AllRun => ({ queue: [], skipped: [], confirmed: true, current: null, results: [], done: false, ...patch });

describe("listed machines", () => {
  it("lists offered machines in configured order; nothing to show is no notice", () => {
    expect(ids(notice({ r_b: offered("r_b"), r_a: offered("r_a"), r_c: current("r_c") }))).toEqual(["r_a", "r_b"]);
    expect(notice({ r_a: current("r_a") })).toBeNull();
    expect(notice({})).toBeNull();
  });
  it("leaves out machines that cannot take the update here, also with an error", () => {
    for (const patch of [{ updateUnavailable: "desktop-owned" }, { updateUnavailable: "windows-owner" }, { routeUpdateUnavailable: "ring-update-unsupported" }, { routeUpdateUnavailable: "identity-bound-alias" }] as Partial<HostStatus>[]) {
      expect(updatable(offered("r_a", "1.7.0", patch))).toBe(false);
      expect(notice({ r_a: offered("r_a", "1.7.0", patch) })).toBeNull();
      expect(notice({ r_a: failed("r_a", patch) })).toBeNull();
      expect(notice({ r_a: { ...offered("r_a", "1.7.0", patch), phase: "preparing" } })).toBeNull();
    }
    expect(updatable(offered("r_a"))).toBe(true);
  });
  it("never lists a status reported under another id (an alias row)", () => {
    expect(notice({ r_a: offered("h_alias") })).toBeNull();
  });
  it("hides a skipped offer, shows another target", () => {
    const a = offered("r_a");
    expect(ids(notice({ r_a: a, r_b: offered("r_b") }, { skips: loaded(skipOf(a)) }))).toEqual(["r_b"]);
    expect(ids(notice({ r_a: offered("r_a", "1.8.0"), r_b: offered("r_b") }, { skips: loaded(skipOf(a)) }))).toEqual(["r_a", "r_b"]);
  });
  it("keeps a running update visible although its target is skipped", () => {
    const a = offered("r_a");
    const n = notice({ r_a: { ...a, phase: "preparing" } }, { skips: loaded(skipOf(a)) });
    expect(ids(n)).toEqual(["r_a"]);
    expect(n!.machines[0].running).toBe(true);
    expect(ids(notice({ r_a: a }, { skips: loaded(skipOf(a)), updates: { invoking: { r_a: true } } }))).toEqual(["r_a"]);
  });
  it("lists a failure whose target is skipped until it is acknowledged", () => {
    const a = failed("r_a");
    const n = notice({ r_a: a }, { skips: loaded(skipOf(a)) });
    expect(ids(n)).toEqual(["r_a"]);
    expect(n!.machines[0].error).toBe("stage failed");
    const plan = dismissPlan(n!);
    expect(plan.ack).toEqual({ r_a: "stage failed" });
    expect(notice({ r_a: a }, { skips: loaded(skipOf(a)), acks: plan.ack })).toBeNull();
    // Another error is another failure.
    expect(ids(notice({ r_a: failed("r_a", { lastError: "offline: gone" }) }, { skips: loaded(skipOf(a)), acks: plan.ack }))).toEqual(["r_a"]);
    // The request's own error counts too.
    expect(notice({ r_a: { ...a, lastError: null, errorHint: null } }, { skips: loaded(skipOf(a)), updates: { errors: { r_a: "busy" } } })!.machines[0].error).toBe("busy");
  });
  it("hides offers but not running or failed machines until the skips are loaded", () => {
    const skips = { loaded: false, skipped: {} };
    expect(notice({ r_a: offered("r_a") }, { skips })).toBeNull();
    expect(ids(notice({ r_a: { ...offered("r_a"), phase: "upgrading" }, r_b: failed("r_b"), r_c: offered("r_c") }, { skips }))).toEqual(["r_a", "r_b"]);
  });
  it("lists an update from this Desktop's build for an older Host", () => {
    const n = notice({ r_a: offered("r_a", "1.6.0", { updateSource: "desktop" }) });
    expect(n!.machines[0].offer).toBe("update");
    expect(n!.offered).toHaveLength(1);
  });
  it("an older backend's replace offer is no offer", () => {
    expect(notice({ r_a: offered("r_a", "1.6.0", { updateAction: "replace" as never, updateSource: "desktop" }) })).toBeNull();
  });
});

describe("count, single form and Dismiss", () => {
  it("counts only offered machines that are not running", () => {
    const n = notice({ r_a: offered("r_a"), r_b: { ...offered("r_b"), phase: "preparing" }, r_c: failed("r_c", { status: "offline", updateAction: null, updateSource: null, updateVersion: null }) });
    expect(ids(n)).toEqual(["r_a", "r_b", "r_c"]);
    expect(n!.offered.map(m => m.host.id)).toEqual(["r_a"]);
    expect(n!.machines[2].offer).toBeNull();
    expect(n!.single).toBe(false);
  });
  it("is the single form with one machine", () => {
    expect(notice({ r_a: offered("r_a") })!.single).toBe(true);
    expect(notice({ r_a: offered("r_a"), r_b: offered("r_b") })!.single).toBe(false);
  });
  it("cannot be dismissed while an update runs, an Update all is unfinished or a confirmation is open", () => {
    const status = { r_a: offered("r_a"), r_b: offered("r_b") };
    expect(notice(status)!.dismissable).toBe(true);
    expect(notice({ ...status, r_b: { ...offered("r_b"), phase: "upgrading" } })!.dismissable).toBe(false);
    expect(notice(status, { updates: { all: run({ confirmed: false }) } })!.dismissable).toBe(false);
    expect(notice(status, { updates: { all: run() } })!.dismissable).toBe(false);
    expect(notice(status, { updates: { all: run({ done: true }) } })!.dismissable).toBe(true);
    expect(notice(status, { updates: { confirmation: {} as Updates["confirmation"] } })!.dismissable).toBe(false);
  });
  it("Dismiss skips only offers and closes the run only when it is done", () => {
    const offline = failed("r_b", { status: "offline", updateAction: null, updateSource: null, updateVersion: null });
    const n = notice({ r_a: offered("r_a"), r_b: offline });
    const plan = dismissPlan(n!);
    expect(plan.skip.map(s => s.id)).toEqual(["r_a"]);
    expect(plan.ack).toEqual({ r_b: "stage failed" });
    expect(plan.closeRun).toBe(false);
    expect(dismissPlan(notice({ r_a: offered("r_a") }, { updates: { all: run({ done: true }) } })!).closeRun).toBe(true);
    expect(dismissPlan(notice({ r_a: offered("r_a") }, { updates: { all: run() } })!).closeRun).toBe(false);
  });
  it("after a Dismiss returns only for a machine added later, or a newer target", () => {
    const status = { r_a: offered("r_a"), r_b: offered("r_b") };
    const skips = loaded({ ...skipOf(status.r_a), ...skipOf(status.r_b) });
    expect(notice(status, { skips })).toBeNull();
    const added = notice({ ...status, r_c: offered("r_c") }, { skips });
    expect(ids(added)).toEqual(["r_c"]);
    expect(added!.single).toBe(true);
    expect(ids(notice({ ...status, r_b: offered("r_b", "1.8.0") }, { skips }))).toEqual(["r_b"]);
  });
  it("drops the acknowledgement of a machine whose update runs again", () => {
    const acks = { r_a: "stage failed", r_b: "busy" };
    expect(pruneAcks(acks, notice({ r_a: offered("r_a") }))).toBe(acks);
    expect(pruneAcks(acks, null)).toBe(acks);
    expect(pruneAcks(acks, notice({ r_a: { ...offered("r_a"), phase: "preparing" } }))).toEqual({ r_b: "busy" });
  });
});

describe("the shared run and progress", () => {
  it("shows a confirmed run even with no listed machine; not an unconfirmed one", () => {
    expect(notice({}, { updates: { all: run({ queue: [] }) } })!.run).not.toBeNull();
    expect(notice({}, { updates: { all: run({ confirmed: false }) } })).toBeNull();
  });
  it("uses the progress keys Settings uses", () => {
    expect(progressKey(offered("r_a", "1.7.0", { phase: "upgrading" }), "release")).toBe("update.restarting");
    expect(progressKey(offered("r_a", "1.7.0", { phase: "preparing" }), "release")).toBe("update.downloading");
    expect(progressKey(offered("r_a", "1.7.0", { phase: "installing" }), "release")).toBe("update.sending");
    expect(progressKey(offered("r_a", "1.7.0", { phase: "preparing" }), "desktop")).toBe("update.sending");
  });
  it("names the Local Host's switching phase", () => {
    expect(localSwitching(offered("local", "1.7.0", { phase: "upgrading" }))).toBe("update.restarting");
    expect(localSwitching(offered("local", "1.7.0", { phase: "preparing" }))).toBe("update.sending");
    expect(localSwitching(offered("local", "1.7.0", { phase: "installing" }))).toBe("update.sending");
    expect(localSwitching(offered("local", "1.7.0", { phase: "probing" }))).toBeNull();
    expect(localSwitching(offered("local"))).toBeNull();
    expect(localSwitching(undefined)).toBeNull();
  });
  it("has no error once the machine is healthy", () => {
    expect(updateError("r_a", current("r_a"), { errors: { r_a: "old" } })).toBeNull();
    expect(updateError("r_a", failed("r_a"), { errors: {} })).toBe("stage failed");
    expect(updateError("r_a", offered("r_a"), { errors: { r_a: "" } })).toBeNull();
  });
});

describe("the version a machine updates from", () => {
  it("is the older of the Daemon and the app", () => {
    expect(fromVersion(offered("r_a", "1.7.0", { daemonVersion: "1.7.0-rjw.15.dev.2612051045", installedDesktopVersion: "1.6.0" }))).toBe("1.6.0");
    expect(fromVersion(offered("r_a", "1.7.0", { daemonVersion: "1.6.0", installedDesktopVersion: "1.6.0-rjw.15.dev.2612051045" }))).toBe("1.6.0-rjw.15.dev.2612051045");
    expect(fromVersion(offered("r_a", "1.7.0", { daemonVersion: "1.6.0", installedDesktopVersion: "1.6.5" }))).toBe("1.6.0");
    expect(fromVersion(offered("r_a", "1.7.0", { installedDesktopVersion: null }))).toBe("1.6.0");
    expect(fromVersion(offered("r_a", "1.7.0", { daemonVersion: null, installedDesktopVersion: "1.5.0" }))).toBe("1.5.0");
  });
  it("lists only the hosts it is given: the Local Host is not among the Remote Hosts", () => {
    const local = offered("local", "1.7.0", { installedDesktopVersion: "1.5.0", updateIncludesDesktop: true });
    expect(notice({ local, r_a: offered("r_a") }, { hosts: [A] })?.machines.map(m => m.host.id)).toEqual(["r_a"]);
    expect(notice({ local }, { hosts: [A] })).toBeNull();
  });
});
