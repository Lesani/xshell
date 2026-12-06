import { describe, expect, it } from "vitest";
import { compareVersions } from "./semver";

describe("compareVersions", () => {
  it("orders by core, then prerelease, ignoring build metadata", () => {
    expect(compareVersions("1.5.0", "1.6.0")).toBeLessThan(0);
    expect(compareVersions("1.10.0", "1.9.0")).toBeGreaterThan(0);
    expect(compareVersions("1.6.0", "1.6.0+abc")).toBe(0);
    expect(compareVersions("1.6.0-rjw.15.dev.2612051045", "1.6.0")).toBeLessThan(0);
    expect(compareVersions("1.6.0", "1.6.0-rjw.15.dev.2612051045")).toBeGreaterThan(0);
    expect(compareVersions("1.6.0-rjw.15.dev.2612051045", "1.6.0-rjw.15.dev.2612051100")).toBeLessThan(0);
    expect(compareVersions("1.6.0-rjw.9.dev.1", "1.6.0-rjw.15.dev.1")).toBeLessThan(0);
    expect(compareVersions("1.6.0-rjw.15", "1.6.0-rjw.15.dev.1")).toBeLessThan(0);
    expect(compareVersions("1.5.9", "1.6.0-rjw.1.dev.1")).toBeLessThan(0);
    expect(compareVersions("1.6.0-1", "1.6.0-a")).toBeLessThan(0);
  });
  it("treats unparseable versions as equal", () => {
    expect(compareVersions("dev", "1.6.0")).toBe(0);
  });
});
