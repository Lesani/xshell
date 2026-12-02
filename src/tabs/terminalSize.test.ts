import { describe, expect, it } from "vitest";
import { CLAIM_SETTLE_MS, MIN_FOLLOW_FONT, SizeFollower, fitGrid, followFontSize, letterbox, sameSize } from "./terminalSize";

const own = { cols: 80, rows: 20 };
const wide = { cols: 160, rows: 40 };

describe("SizeFollower", () => {
  it("parses at the own size while the PTY size is unknown (a Daemon without term.size)", () => {
    const f = new SizeFollower();
    expect(f.grid(own)).toEqual(own);
    expect(f.grid(null)).toBeNull();
    expect(f.mode(own)).toEqual({ kind: "own" });
    expect(f.shouldClaim(own, 0)).toBe(true);
  });

  it("parses at another connection's size, also hidden, and shows it scaled", () => {
    const f = new SizeFollower();
    f.notice(wide);
    expect(f.grid(own)).toEqual(wide);
    expect(f.grid(null)).toEqual(wide); // a hidden Tab parses at the reported grid too
    expect(f.mode(own)).toEqual({ kind: "follow", size: wide });
    f.notice(own);
    expect(f.grid(own)).toEqual(own);
    expect(f.mode(own)).toEqual({ kind: "own" });
  });

  it("claims only when the PTY size differs, once per claim in flight", () => {
    const f = new SizeFollower();
    f.notice(own);
    expect(f.shouldClaim(own, 0)).toBe(false); // already this size: nothing to take
    f.notice(wide);
    expect(f.shouldClaim(own, 0)).toBe(true);
    f.claimed(own, 0);
    // A click and the window focus together: one term.resize.
    expect(f.shouldClaim(own, 10)).toBe(false);
    expect(f.claiming(10)).toBe(true);
    // Still not confirmed after the settle time: worth another try.
    expect(f.shouldClaim(own, CLAIM_SETTLE_MS)).toBe(true);
    expect(f.claiming(CLAIM_SETTLE_MS)).toBe(false);
  });

  // Review of #128: a claim is intent, never the parser grid.
  it("a claim in flight never holds the parser at the claimed size", () => {
    const f = new SizeFollower();
    f.notice({ cols: 100, rows: 30 });
    f.claimed(own, 0);
    expect(f.grid(own)).toEqual({ cols: 100, rows: 30 });
    // Another Desktop's claim wins and its confirmation replaced ours on the wire.
    f.notice(wide);
    expect(f.grid(own)).toEqual(wide);
    expect(f.mode(own)).toEqual({ kind: "follow", size: wide });
    expect(f.claiming(5)).toBe(true); // the bands stay hidden only while ours travels
    f.notice(own);
    expect(f.settlesAt(6)).toBeNull();
    expect(f.grid(own)).toEqual(own);
  });

  it("forgets the size for a new link or attach", () => {
    const f = new SizeFollower();
    f.notice(wide);
    f.claimed(own, 0);
    f.forget();
    expect(f.known()).toBeNull();
    expect(f.claiming(0)).toBe(false);
    expect(f.grid(own)).toEqual(own);
    expect(f.mode(own)).toEqual({ kind: "own" });
  });
});

describe("geometry", () => {
  it("fits the grid like xterm's FitAddon", () => {
    expect(fitGrid({ width: 814, height: 400 }, { width: 10, height: 20 }, 14)).toEqual({ cols: 80, rows: 20 });
    expect(fitGrid({ width: 0, height: 400 }, { width: 10, height: 20 }, 14)).toBeNull();
    expect(fitGrid({ width: 800, height: 400 }, { width: 0, height: 20 }, 14)).toBeNull();
  });

  it("scales the font so the followed grid fits the pane, never above the own font", () => {
    const pane = { width: 814, height: 400 }, cell = { width: 10, height: 20 };
    // Twice as wide and tall: half the font.
    expect(followFontSize(wide, pane, cell, 14, 14)).toBe(7);
    // Wider only: the width decides; the height leaves bands above and below.
    expect(followFontSize({ cols: 160, rows: 20 }, pane, cell, 14, 14)).toBe(7);
    // Smaller than the pane: drawn at the own font, with bands all round.
    expect(followFontSize({ cols: 40, rows: 10 }, pane, cell, 14, 14)).toBe(14);
    expect(followFontSize({ cols: 4000, rows: 2000 }, pane, cell, 14, 14)).toBe(MIN_FOLLOW_FONT);
  });

  it("centres the drawn grid with equal bands", () => {
    expect(letterbox({ width: 400, height: 200 }, { width: 800, height: 300 })).toEqual({ x: 200, y: 50, scrollX: false, scrollY: false });
  });

  // Review of #128: a 300-column grid in a 300px split overflows even at the smallest font
  // (a 2px cell): it starts at the edge and the pane scrolls, never cropped.
  it("a grid too large at the smallest font scrolls instead of being cropped", () => {
    const pane = { width: 300, height: 400 };
    expect(followFontSize({ cols: 300, rows: 80 }, pane, { width: 8, height: 16 }, 14, 14)).toBe(MIN_FOLLOW_FONT);
    expect(letterbox({ width: 614, height: 320 }, pane)).toEqual({ x: 0, y: 40, scrollX: true, scrollY: false });
    expect(letterbox({ width: 200, height: 900 }, pane)).toEqual({ x: 50, y: 0, scrollX: false, scrollY: true });
  });

  it("compares sizes", () => {
    expect(sameSize(own, { cols: 80, rows: 20 })).toBe(true);
    expect(sameSize(own, wide)).toBe(false);
    expect(sameSize(null, own)).toBe(false);
  });
});
