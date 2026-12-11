import { describe, expect, it } from "vitest";
import { skipReason, type SkipReason } from "./hostUpdate";
import type { HostStatus } from "./types";
import cases from "./updateSkipParity.json";

// The shared fixture of "Update all" skip reasons. The Rust side reads the same file and checks
// its mirror of `skipReason` against it, so both sides leave the same machines out.
type Case = {
  name: string;
  status: Pick<HostStatus, "status" | "phase" | "updateUnavailable" | "routeUpdateUnavailable" | "updateAction"> | null;
  reason: SkipReason | null;
};

const neutral = (s: NonNullable<Case["status"]>): HostStatus => ({
  host: "h", lastError: null, errorHint: null, daemonVersion: "1.0.0", desktopVersion: "1.0.0", protocol: 1, os: "linux",
  arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, ...s,
});

describe("updateSkipParity.json", () => {
  const all = cases as Case[];
  it("has the exact field set the Rust mirror reads", () => {
    for (const c of all) {
      expect(Object.keys(c).sort()).toEqual(["name", "reason", "status"]);
      if (c.status) expect(Object.keys(c.status).sort()).toEqual(["phase", "routeUpdateUnavailable", "status", "updateAction", "updateUnavailable"]);
    }
  });
  it("covers every reason", () => {
    expect(new Set(all.map(c => c.reason))).toEqual(new Set([null, "offline", "desktop", "unsupported", "busy", "current"]));
  });
  it.each(all.map(c => [c.name, c] as const))("%s", (_name, c) => {
    expect(skipReason(c.status ? neutral(c.status) : undefined)).toBe(c.reason);
  });
});
