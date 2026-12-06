import { expect, it, vi } from "vitest";
vi.mock("@tauri-apps/plugin-store", () => ({ load: async () => ({ get: async () => undefined, set: async () => {} }) }));
import { SkippedVersions, SKIPPED_VERSIONS_SETTING, isVersionSkipped, updateTargetKey } from "./skippedVersions";
import type { HostStatus } from "./types";

const offer = (host: string) => ({ host, status: "connected", updateAction: "update", updateSource: "release", updateVersion: "1.6.0", desktopVersion: "1.6.0" }) as unknown as HostStatus;

it("a slow earlier write never replaces a later skip", async () => {
  const disk: Record<string, unknown> = {};
  let releaseFirst!: () => void;
  const first = new Promise<void>(r => { releaseFirst = r; });
  let writes = 0;
  const store = { get: async <T,>(k: string) => disk[k] as T | undefined, set: async (k: string, v: unknown) => { const copy = JSON.parse(JSON.stringify(v)); if (writes++ === 0) await first; disk[k] = copy; } };
  const skips = new SkippedVersions(async () => store);
  skips.skip("r_a", offer("r_a"));
  await new Promise(r => setTimeout(r, 0));
  skips.skip("r_b", offer("r_b"));
  await new Promise(r => setTimeout(r, 0));
  releaseFirst();
  await new Promise(r => setTimeout(r, 10));
  expect(Object.keys(disk[SKIPPED_VERSIONS_SETTING] as object).sort()).toEqual(["r_a", "r_b"]);
});

it("a machine that continues under another row id keeps its skipped target (#119)", async () => {
  const disk: Record<string, unknown> = { [SKIPPED_VERSIONS_SETTING]: { h_aaaaaaaa: "release:1.6.0", h_bbbbbbbb: "release:1.5.0", r_b: "release:1.7.0" } };
  const store = { get: async <T,>(k: string) => disk[k] as T | undefined, set: async (k: string, v: unknown) => { disk[k] = JSON.parse(JSON.stringify(v)); } };
  const skips = new SkippedVersions(async () => store);
  expect(await skips.moved("h_aaaaaaaa", "r_a")).toEqual({ r_a: "release:1.6.0", h_bbbbbbbb: "release:1.5.0", r_b: "release:1.7.0" });
  // The Ring row's own skip stays; a machine that skipped nothing changes nothing.
  expect(await skips.moved("h_bbbbbbbb", "r_b")).toEqual({ h_aaaaaaaa: "release:1.6.0", r_b: "release:1.7.0" });
  expect(await skips.moved("h_cccccccc", "r_c")).toBeNull();
  // Computing writes nothing; the caller saves, then the bar follows.
  expect(Object.keys(disk[SKIPPED_VERSIONS_SETTING] as object)).toHaveLength(3);
  skips.adopt({ r_a: "release:1.6.0" });
  expect(skips.getSnapshot().skipped).toEqual({ r_a: "release:1.6.0" });
});

it("a key stored by an older version (desktop:replace:...) stays readable and never matches", () => {
  const status = { host: "r_a", status: "upgrade-pending", updateAction: "update", updateSource: "desktop", desktopVersion: "1.6.0" } as unknown as HostStatus;
  expect(updateTargetKey(status)).toBe("desktop:update:1.6.0");
  const snapshot = { loaded: true, skipped: { r_a: "desktop:replace:1.6.0:85ee920a1b2c" } };
  expect(isVersionSkipped(snapshot, "r_a", status)).toBe(false);
  // An older backend's "replace" offer is nothing offered, so nothing to skip.
  expect(updateTargetKey({ ...status, updateAction: "replace" as never })).toBeNull();
});
