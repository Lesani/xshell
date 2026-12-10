import { describe, expect, it } from "vitest";
import type { RightRequest } from "../hosts/types";
import { accessMarks, accessTerminalOf, accessUnavailable, accessUnavailableReason, asksByProject, grantorLabel, linkCandidates, nameOfRef, requestView, filterCandidates } from "./model";
import { hostStatus, KEY_LOCAL, KEY_REMOTE, REMOTE, snapshot, tabOf, term, uuid } from "./testKit";

const holderInfo = term(1, { name: "Holder" });
const holderTab = tabOf(holderInfo);

describe("accessMarks", () => {
  it("counts Control, Links and pending requests; nothing for no rights", () => {
    expect(accessMarks(null)).toEqual({ control: false, links: 0, asks: 0 });
    expect(accessMarks({})).toEqual({ control: false, links: 0, asks: 0 });
    expect(accessMarks({ control: true, links: [{ target: { terminal: uuid(2) }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }],
      requests: [{ id: uuid(9), right: { kind: "control" }, atMs: 1 }, { id: uuid(8), right: { kind: "link", targetHint: "x" }, atMs: 1 }] }))
      .toEqual({ control: true, links: 1, asks: 2 });
  });
});

describe("accessUnavailable", () => {
  it("names each reason", () => {
    const snap = snapshot([holderInfo, term(2, { shell: true })]);
    expect(accessUnavailableReason(holderTab, snap)).toBeNull();
    expect(accessUnavailableReason({ ...holderTab, terminal: undefined }, snap)).toBe("inProcess");
    expect(accessUnavailableReason(tabOf(term(2, { shell: true })), snap)).toBe("shell");
    expect(accessUnavailableReason(holderTab, { ...snap, status: { local: hostStatus("local", { status: "offline" }) } })).toBe("offline");
    expect(accessUnavailableReason(holderTab, { ...snap, status: { local: hostStatus("local", { daemonCapabilities: [] }) } })).toBe("unsupported");
    expect(accessUnavailableReason(tabOf(term(5)), snap)).toBe("gone");
    expect(accessUnavailable(tabOf(term(5)), snap)).toBe("This Terminal is no longer available.");
    expect(accessUnavailable({ ...holderTab, terminal: undefined }, snap)).toBe("This Terminal runs in Desktop and doesn’t support Agent access.");
  });
});

describe("linkCandidates", () => {
  const holder = accessTerminalOf(holderTab, snapshot([holderInfo]))!;
  it("lists agent Terminals grouped by Host, this computer first; leaves out shells, ended ones and the holder", () => {
    const snap = snapshot([holderInfo, term(2, { name: "Reviewer" }), term(3, { shell: true }), term(4, { exitCode: 0 }), term(5, { agentStatus: "ended" })],
      [term(6, { name: "Far", agent: "codex" })]);
    const groups = linkCandidates(holder, [holderTab], snap);
    expect(groups.map(g => g.hostName)).toEqual(["This computer", "Studio"]);
    expect(groups[0].candidates.map(c => c.terminal)).toEqual([uuid(2)]);
    expect(groups[0].candidates[0]).toMatchObject({ name: "Reviewer", agent: "claude", project: "p", ref: { terminal: uuid(2) } });
    expect(groups[0].candidates[0].ref).not.toHaveProperty("host");
    expect(groups[0].candidates[0].disabled).toBeUndefined();
  });
  it("disables a Terminal on another Host (otherHost) with ref.host = its sign key", () => {
    const groups = linkCandidates(holder, [], snapshot([holderInfo], [term(6, { agent: "codex" })]));
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0]).toMatchObject({ disabled: "otherHost", ref: { host: KEY_REMOTE, terminal: uuid(6) }, agent: "codex" });
  });
  it("disables an already linked target, an offline Host and a Host without agent.control", () => {
    const linked = { ...holderInfo, rights: { links: [{ target: { terminal: uuid(2) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 }] } };
    let groups = linkCandidates(holder, [], snapshot([linked, term(2), term(3)]));
    expect(groups[0].candidates.map(c => c.disabled)).toEqual(["linked", undefined]);
    const snap = snapshot([holderInfo], [term(6)]);
    groups = linkCandidates(holder, [], { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { status: "offline" }) } });
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0].disabled).toBe("offline");
    groups = linkCandidates(holder, [], { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { daemonCapabilities: [] }) } });
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0].disabled).toBe("unsupported");
  });
  it("on a remote Host, a target on that same Host omits host (D5)", () => {
    const a = term(1, { name: "A" }), b = term(2, { name: "B" });
    const snap = snapshot([], [a, b]);
    const remoteHolder = accessTerminalOf(tabOf(a, REMOTE), snap)!;
    const groups = linkCandidates(remoteHolder, [], snap);
    expect(groups.map(g => g.hostName)).toEqual(["Studio"]);
    expect(groups[0].candidates[0]).toMatchObject({ terminal: uuid(2), ref: { terminal: uuid(2) } });
    expect(groups[0].candidates[0].ref).not.toHaveProperty("host");
    expect(groups[0].candidates[0].disabled).toBeUndefined();
  });
  it("filters by name, project, agent and Host", () => {
    const groups = linkCandidates(holder, [], snapshot([holderInfo, term(2, { name: "Reviewer" }), term(3, { name: "Writer", agent: "codex" })]));
    expect(filterCandidates(groups, "codex")[0].candidates.map(c => c.name)).toEqual(["Writer"]);
    expect(filterCandidates(groups, "nothing")).toEqual([]);
  });
});

describe("requestView", () => {
  const snap = snapshot([holderInfo, term(2, { name: "Reviewer" })], [term(6)]);
  const holder = accessTerminalOf(holderTab, snap)!;
  const groups = linkCandidates(holder, [], snap);
  const req = (right: RightRequest["right"]): RightRequest => ({ id: uuid(9), right, atMs: 1 });
  it("control", () => { expect(requestView(req({ kind: "control" }), holder, groups, snap)).toEqual({ kind: "control" }); });
  it("named target found", () => {
    const v = requestView(req({ kind: "link", target: { terminal: uuid(2) }, answerPrompts: true }), holder, groups, snap);
    expect(v).toMatchObject({ kind: "link-named", missing: false, asksAnswer: true, candidate: { terminal: uuid(2) } });
  });
  it("named target missing, or on another Host (unavailable)", () => {
    expect(requestView(req({ kind: "link", target: { terminal: uuid(7) } }), holder, groups, snap)).toMatchObject({ kind: "link-named", missing: true, candidate: null });
    expect(requestView(req({ kind: "link", target: { host: KEY_REMOTE, terminal: uuid(6) } }), holder, groups, snap)).toMatchObject({ kind: "link-named", missing: false, unavailable: "otherHost" });
  });
  it("hint only", () => {
    expect(requestView(req({ kind: "link", targetHint: "the claude one" }), holder, groups, snap)).toEqual({ kind: "link-hint", hint: "the claude one", asksAnswer: false });
  });
});

describe("names", () => {
  const snap = snapshot([holderInfo, term(2, { name: "Reviewer" })], [term(6, { name: "Far" })]);
  it("nameOfRef: same Host, another Host by key, an unknown Terminal and an unknown Host", () => {
    expect(nameOfRef({ terminal: uuid(2) }, "local", [], snap)).toBe("Reviewer");
    expect(nameOfRef({ host: KEY_LOCAL, terminal: uuid(2) }, "local", [], snap)).toBe("Reviewer");
    expect(nameOfRef({ host: KEY_REMOTE, terminal: uuid(6) }, "local", [], snap)).toBe("Far");
    expect(nameOfRef({ terminal: uuid(7) }, "local", [], snap)).toBe("00000007");
    expect(nameOfRef({ host: "nope", terminal: uuid(7) }, "local", [], snap)).toBe("00000007 · Unknown Host");
  });
  it("prefers the Tab's custom name", () => {
    expect(nameOfRef({ terminal: uuid(2) }, "local", [tabOf(term(2), undefined, { customTitle: "Mine" })], snap)).toBe("Mine");
  });
  it("grantorLabel", () => {
    expect(grantorLabel({ kind: "desktop" }, "local", [], snap)).toBe("Given on Desktop");
    expect(grantorLabel({ kind: "user" }, "local", [], snap)).toBe("Given on the command line");
    expect(grantorLabel({ kind: "terminal", terminal: { terminal: uuid(2) } }, "local", [], snap)).toBe("Given by Reviewer");
  });
});

describe("asksByProject", () => {
  it("sums pending requests per Project", () => {
    const asking = term(2, { rights: { requests: [{ id: uuid(9), right: { kind: "control" }, atMs: 1 }] } });
    const snap = snapshot([holderInfo, asking]);
    const m = asksByProject([holderTab, tabOf(asking)], snap);
    expect([...m.values()]).toEqual([1]);
  });
});
