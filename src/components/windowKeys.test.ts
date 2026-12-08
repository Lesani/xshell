import { describe, expect, it } from "vitest";
import { isWindowCloseKey } from "./windowKeys";

const key = (key: string, mods: { altKey?: boolean; ctrlKey?: boolean; metaKey?: boolean } = {}) =>
  ({ key, altKey: false, ctrlKey: false, metaKey: false, ...mods });

describe("isWindowCloseKey", () => {
  it("leaves Alt+F4 to the window on Windows", () => {
    expect(isWindowCloseKey(key("F4", { altKey: true }), "windows")).toBe(true);
  });

  it("keeps every other key for the Terminal on Windows", () => {
    for (const ev of [
      key("F4"), key("b", { altKey: true }), key("f", { altKey: true }), key("F3", { altKey: true }),
      key("F4", { altKey: true, ctrlKey: true }), key("F4", { ctrlKey: true }),
    ]) expect(isWindowCloseKey(ev, "windows")).toBe(false);
  });

  it("does not close on AltGr+F4 (Windows reports AltGr as Ctrl+Alt)", () => {
    expect(isWindowCloseKey(key("F4", { altKey: true, ctrlKey: true }), "windows")).toBe(false);
  });

  it("changes nothing on Linux and macOS", () => {
    expect(isWindowCloseKey(key("F4", { altKey: true }), "linux")).toBe(false);
    expect(isWindowCloseKey(key("F4", { altKey: true }), "macos")).toBe(false);
  });
});
