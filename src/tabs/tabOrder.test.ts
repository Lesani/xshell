import { describe, expect, it } from "vitest";
import type { Tab } from "../types";
import { decodeTabOrder, placeTabs, rememberTabOrder } from "./tabOrder";

const tab = (id: string): Tab => ({ id, type: "terminal", title: id });
const tabs = (...ids: string[]) => ids.map(tab);
const ids = (list: readonly Tab[]) => list.map(t => t.id);
const none = new Set<string>();

describe("decodeTabOrder", () => {
  it("keeps strings once and drops everything else", () => {
    expect(decodeTabOrder(["a", 1, "", "b", "a", null])).toEqual(["a", "b"]);
    expect(decodeTabOrder({ a: 1 })).toEqual([]);
    expect(decodeTabOrder(undefined)).toEqual([]);
  });
});

describe("placeTabs", () => {
  it("restores the saved order at a start", () => {
    // Creation order a, b, c, d; the user had moved d to the front and a to the end.
    expect(ids(placeTabs(tabs("a", "b", "c", "d"), ["d", "b", "c", "a"], none))).toEqual(["d", "b", "c", "a"]);
  });
  it("puts Tabs the saved order does not know last, in their own order", () => {
    expect(ids(placeTabs(tabs("new1", "a", "new2", "b"), ["b", "a"], none))).toEqual(["b", "a", "new1", "new2"]);
  });
  it("ignores saved ids that are not shown", () => {
    expect(ids(placeTabs(tabs("a", "b"), ["gone", "b", "closed", "a"], none))).toEqual(["b", "a"]);
  });
  it("returns the same list when the order already matches", () => {
    const list = tabs("a", "b", "c");
    expect(placeTabs(list, ["a", "b", "c"], none)).toBe(list);
    expect(placeTabs(list, [], none)).toBe(list);
  });
  it("never moves a Tab that was already shown", () => {
    const list = tabs("c", "a", "b");
    expect(placeTabs(list, ["a", "b", "c"], new Set(["a", "b", "c"]))).toBe(list);
  });
  it("puts a Tab that arrives later after its remembered predecessor", () => {
    // The user's order is x, a, y, b; Host H (a, b) connects after the start.
    const order = ["x", "a", "y", "b"];
    expect(ids(placeTabs(tabs("x", "y", "a", "b"), order, new Set(["x", "y"])))).toEqual(["x", "a", "y", "b"]);
  });
  it("follows the shown Tabs' current order, not their saved rank", () => {
    // Since the start the user moved y before x; a still follows x.
    expect(ids(placeTabs(tabs("y", "x", "a"), ["x", "a", "y"], new Set(["x", "y"])))).toEqual(["y", "x", "a"]);
  });
  it("puts an arriving Tab with no predecessor before its successor", () => {
    expect(ids(placeTabs(tabs("n", "x", "a"), ["a", "x"], new Set(["n", "x"])))).toEqual(["n", "a", "x"]);
  });
  it("leaves an arriving Tab the order does not know where it is", () => {
    const list = tabs("x", "new");
    expect(placeTabs(list, ["x"], new Set(["x"]))).toBe(list);
  });
});

describe("rememberTabOrder", () => {
  it("is the shown order", () => {
    expect(rememberTabOrder(tabs("b", "a"), ["a", "b"])).toEqual(["b", "a"]);
    expect(rememberTabOrder(tabs("a", "b", "c"), [])).toEqual(["a", "b", "c"]);
  });
  it("returns the same list when nothing changed", () => {
    const order = ["a", "gone", "b"];
    expect(rememberTabOrder(tabs("a", "b"), order)).toBe(order);
  });
  it("keeps a Tab that is not shown after the Tab it followed", () => {
    // h1, h2 belong to a Host that has not connected; the user moves c to the front.
    expect(rememberTabOrder(tabs("c", "a", "b"), ["a", "h1", "b", "h2", "c"])).toEqual(["c", "a", "h1", "b", "h2"]);
    expect(rememberTabOrder(tabs("a"), ["h0", "a", "h1"])).toEqual(["h0", "a", "h1"]);
  });
  it("round-trips: a late Host's Tabs return to their place after a move", () => {
    const remembered = rememberTabOrder(tabs("c", "a", "b"), ["a", "h1", "b", "h2", "c"]);
    expect(ids(placeTabs(tabs("c", "a", "b", "h1", "h2"), remembered, new Set(["a", "b", "c"])))).toEqual(["c", "a", "h1", "b", "h2"]);
  });
  it("bounds the ids of Tabs that are not shown", () => {
    const absent = Array.from({ length: 600 }, (_, i) => `gone${i}`);
    const next = rememberTabOrder(tabs("a"), [...absent, "a"]);
    expect(next).toHaveLength(501);
    expect(next[0]).toBe("gone100");
    expect(next[500]).toBe("a");
  });
});
