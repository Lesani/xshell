// @vitest-environment happy-dom
import { act, useSyncExternalStore } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegistrySnapshot } from "../hosts/registry";
import type { TerminalRights } from "../hosts/types";
import type { Tab } from "../types";
import { AgentAccessController } from "../rights/controller";
import { fmt } from "../rights/strings";
import { KEY_LOCAL, KEY_REMOTE, REMOTE, snapshot, tabOf, term, uuid } from "../rights/testKit";
import type { CrossView, RemovalView } from "../hosts/rights";
import { AgentAccessSidePanel, AgentAccessView, accessPanelDeps, terminalMayTakeFocus, type AccessPanelDeps } from "./AgentAccessPanel";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { CROSS_HOST_EVENT } from "../hosts/rights";
import { focusables } from "./useModal";
import { readFileSync } from "node:fs";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const A = uuid(1), B = uuid(2), C = uuid(3), R = uuid(9);
let snap: RegistrySnapshot, tabs: Tab[], ctl: AgentAccessController, send: ReturnType<typeof vi.fn>;
let root: Root, container: HTMLDivElement;

let cross: CrossView = { removals: [] };
function Harness({ n: _n }: { n: number }) {
  const state = useSyncExternalStore(ctl.subscribe, ctl.getSnapshot);
  const tab = state.dialog ? ctl.currentTab() : undefined;
  return state.dialog && tab ? <AgentAccessView dialog={state.dialog} tab={tab} tabs={tabs} snap={snap} controller={ctl} cross={cross} /> : null;
}
let renders = 0;
const render = () => act(() => root.render(<Harness n={++renders} />));
function setRights(terminal: string, rights: TerminalRights | null, host = "local") {
  snap = { ...snap, live: { ...snap.live, [host]: snap.live[host]!.map(t => t.terminal === terminal ? { ...t, rights } : t) } };
  act(() => ctl.invalidate());
  render();
}
const q = <T extends Element = HTMLElement>(sel: string) => document.body.querySelector<T & HTMLElement>(sel);
const qa = (sel: string) => Array.from(document.body.querySelectorAll<HTMLElement>(sel));
const click = (el: HTMLElement | null) => act(() => { el!.click(); });
const link = (terminal: string, answerPrompts = false) => ({ target: { terminal }, answerPrompts, by: { kind: "desktop" as const }, atMs: 1 });

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  cross = { removals: [] };
  snap = snapshot([term(1, { name: "Alpha" }), term(2, { name: "Beta" }), term(3, { name: "Gamma", agent: "codex" }), term(4, { name: "Sh", shell: true })], [term(6, { name: "Far" })]);
  tabs = snap.live.local!.map(t => tabOf(t));
  send = vi.fn(() => new Promise(() => {}));
  ctl = new AgentAccessController(() => tabs, () => snap, send);
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  ctl.open(tabs[0]);
  render();
});
afterEach(() => { act(() => root.unmount()); container.remove(); document.body.innerHTML = ""; vi.unstubAllGlobals(); });

describe("AgentAccessView (the side panel's content)", () => {
  it("shows the empty sections inline, no dialog", () => {
    expect(q("[data-testid=access-panel]")).not.toBeNull();
    expect(q("[role=dialog]")).toBeNull();
    expect(q("[data-testid=access-links]")?.textContent).toContain("This agent has no Links to other Terminals.");
    expect(q("[data-testid=access-requests]")?.textContent).toContain("No access requests.");
  });

  it("names both Link lists after the Terminal, says what a Link does, and keeps the two empty lines apart", () => {
    expect(q("[data-testid=access-links] h3")?.textContent).toBe("Links from Alpha");
    expect(q("[data-testid=access-inbound] h3")?.textContent).toBe("Links to Alpha");
    expect(q("[data-testid=access-links]")?.textContent).toContain("A Link lets this agent message the other agent, read its conversation and wait for its reply.");
    expect(q("[data-testid=access-links]")?.textContent).not.toContain("Who may use this Terminal");
    expect(q("[data-testid=access-links] .access-empty")?.textContent).not.toBe(q("[data-testid=access-inbound] .access-empty")?.textContent);
  });

  it("the Control confirmation names the Ring actions", () => {
    click(q("[data-testid=access-control-switch]"));
    expect(q("[data-testid=access-confirm-control]")?.textContent).toContain("approve devices joining your Ring, and request device removal");
    expect(q("[data-testid=access-confirm-control]")?.textContent).not.toContain("manage devices");
  });

  it("a Link row: the full name as its title, the controls grouped apart so a narrow dialog puts them below the name", () => {
    const long = "Research handoff for the quarterly product accessibility audit — Reviewer final evidence";
    tabs = tabs.map(t => t.title === "Beta" ? { ...t, customTitle: long } : t);
    setRights(A, { links: [link(B)], inbound: [{ holder: { terminal: B }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }] });
    for (const row of [q("[data-testid=access-link-row]")!, q("[data-testid=access-inbound-row]")!]) {
      const title = row.querySelector(".access-row-title")!;
      expect(title.getAttribute("title")).toBe(title.textContent);
      expect(title.textContent).toBe(long);
      const controls = row.querySelector(".access-row-controls")!;
      expect(controls.querySelector("input[role=switch]")).not.toBeNull();
      expect(controls.querySelector("button")?.textContent).toBe("Remove Link");
      expect(row.querySelector(".access-row-text")?.contains(controls)).toBe(false);
    }
  });

  it("every switch is a real focusable input inside the styled toggle (the focus ring is drawn on its track)", () => {
    setRights(A, { links: [link(B)] });
    const switches = qa("input[role=switch]");
    expect(switches.length).toBeGreaterThanOrEqual(2);
    for (const sw of switches) {
      expect(sw.tabIndex).toBe(0);
      expect(sw.nextElementSibling?.classList.contains("settings-toggle-slider")).toBe(true);
      expect(focusables(q("[data-testid=access-panel]")!)).toContain(sw);
    }
    // happy-dom draws nothing: the stylesheet must give a focused switch the app's focus ring.
    expect(readFileSync(`${process.cwd()}/src/App.css`, "utf8")).toMatch(/\.settings-toggle input:focus-visible \+ \.settings-toggle-slider \{[^}]*outline: 2px solid var\(--focus-ring\)/);
  });

  it("Control on asks first (cancel sends nothing); Control off does not ask", () => {
    click(q("[data-testid=access-control-switch]"));
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-control]")?.textContent).toContain("Turn on Control?");
    click(q("[data-testid=access-confirm-control-cancel]"));
    expect(q("[data-testid=access-confirm-control]")).toBeNull();
    expect(send).not.toHaveBeenCalled();
    expect(q<HTMLInputElement>("[data-testid=access-control-switch]")!.checked).toBe(false);
    click(q("[data-testid=access-control-switch]"));
    click(q("[data-testid=access-confirm-control-confirm]"));
    // The Desktop knows another Host of the Ring: Control is set on every Host, in one call.
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith("host_control_across", { host: "local", terminal: A, on: true, request: null });
    expect(q("[data-testid=access-pending]")?.textContent).toBe("Waiting for Host confirmation…");
  });

  it("Control off is sent at once", () => {
    setRights(A, { control: true });
    expect(q<HTMLInputElement>("[data-testid=access-control-switch]")!.checked).toBe(true);
    click(q("[data-testid=access-control-switch]"));
    expect(send).toHaveBeenCalledWith("host_control_across", { host: "local", terminal: A, on: false, request: null });
  });

  it("Control not taken everywhere: a line per Host (pending, stale); a removal not yet confirmed is owed in its own section", () => {
    const H = { host: KEY_LOCAL, terminal: A };
    // Its Host has Control on at generation 4; Studio does not report it yet (any Desktop spreads
    // it at its next tick), Lab does.
    const held = { on: true, generation: 4, owed: [] };
    cross = { removals: [], held, remote: [{ key: KEY_REMOTE, host: REMOTE, name: "Studio", generation: null }, { key: "k3", host: "r_3", name: "Lab", generation: 4 }] };
    setRights(A, { control: true });
    const line = () => qa("[data-testid=access-control-host]");
    expect(line().map(l => [l.dataset.state, l.textContent])).toEqual([["pending", "Turning on Control on Studio has not been confirmed."]]);
    cross = { removals: [], held, remote: [{ key: KEY_REMOTE, host: REMOTE, name: "Studio", generation: null, blocked: true }] };
    render();
    expect(line()[0].textContent).toBe("A newer Control change on Studio blocked this one. Review Agent access before trying again.");
    // Control off: the removal its Host still owes Studio (whoever turned it off).
    cross = { removals: [], held: { on: false, generation: 3, owed: [{ key: KEY_REMOTE, name: "Studio", state: "pending" }] } };
    setRights(A, {});
    expect(line()).toEqual([]);
    const debt = q("[data-testid=access-debt]")!;
    expect(debt.textContent).toContain("Removals not yet confirmed");
    expect(qa("[data-testid=access-debt-control]").map(l => l.textContent)).toEqual(["Control on StudioThe agent still has Control on Studio until xshell can reach that Host and remove it."]);
    // Control on again while the earlier removal is still owed: the debt stays shown.
    cross = { removals: [], held: { on: true, generation: 4, owed: [{ key: KEY_REMOTE, name: "Studio", state: "pending" }] } };
    setRights(A, { control: true });
    expect(qa("[data-testid=access-debt-control]")).toHaveLength(1);
    cross = { removals: [] };
    render();
    expect(q("[data-testid=access-control-hosts]")).toBeNull();
    expect(q("[data-testid=access-debt]")).toBeNull();
  });

  it("Control another Host still reports shows from that Host's report, without this Desktop's record", () => {
    cross = { removals: [], remote: [{ key: KEY_REMOTE, host: REMOTE, name: "Studio", generation: 4 }, { key: "k3", host: "r_3", name: "Lab", generation: null }, { key: "k4", host: "r_4", name: "Box" }] };
    render();
    expect(qa("[data-testid=access-control-remote]").map(l => l.textContent)).toEqual(["The agent still has Control on Studio."]);
    // While Control is on here it is expected there: no warning.
    setRights(A, { control: true });
    expect(qa("[data-testid=access-control-remote]")).toEqual([]);
  });

  it("a storage problem of the Desktop's record is shown", () => {
    cross = { removals: [], error: "cannot save cross-host.json: disk full" };
    render();
    expect(q("[data-testid=access-store-error]")?.textContent).toBe("xshell couldn’t save its list of pending changes. Some changes may not be retried: cannot save cross-host.json: disk full");
  });

  it("a Link to another Host that is half-linked says so and keeps Remove", () => {
    const H = { host: KEY_LOCAL, terminal: A };
    // G has the Link, H has no copy: half-linked.
    setRights(uuid(6), { inbound: [{ holder: H, answerPrompts: false, by: { kind: "desktop" }, atMs: 1, rev: 1 }] }, REMOTE);
    const row = q("[data-testid=access-link-row]")!;
    expect(row.dataset.health).toBe("halfLinked");
    expect(row.textContent).toContain("Far");
    expect(row.textContent).toContain("On Studio");
    expect(row.querySelector("[data-testid=access-link-reason]")?.textContent).toBe("The agent still has this Link on Studio, but This computer has no copy. You can remove the Link here.");
    expect(row.querySelector<HTMLInputElement>("[data-testid=access-link-answer]")!.disabled).toBe(true);
    click(row.querySelector("[data-testid=access-link-remove]"));
    expect(send).toHaveBeenCalledWith("host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: uuid(6) }, change: { op: "remove", rev: 1 } });
  });

  it("a Link removal waiting for the target's Host is shown on its row and stays owed when the row is gone", () => {
    const far = { target: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 };
    cross = { removals: [{ holder: { host: KEY_LOCAL, terminal: A }, target: far.target, targetName: "Studio", atMs: 1, state: "pending" }] };
    setRights(A, { links: [far] });
    const row = q("[data-testid=access-link-row]")!;
    expect(row.dataset.health).toBe("removal");
    expect(row.textContent).toContain("The agent still has this Link on Studio until xshell can reach that Host and remove it.");
    expect(row.querySelector<HTMLButtonElement>("[data-testid=access-link-remove]")!.disabled).toBe(true);
    // The holder's copy is gone (no row), the removal is still owed: shown in its own section.
    setRights(A, {});
    expect(q("[data-testid=access-link-row]")).toBeNull();
    const debt = qa("[data-testid=access-debt-link]");
    expect(debt.map(d => d.dataset.state)).toEqual(["pending"]);
    expect(debt[0].textContent).toContain("Link to Far");
    expect(debt[0].textContent).toContain("The agent still has this Link on Studio until xshell can reach that Host and remove it.");
    // A removal that met someone else's change asks for a review.
    cross = { removals: [{ ...cross.removals[0], state: "conflict" }] };
    render();
    expect(q("[data-testid=access-debt-link]")!.textContent).toContain("Agent access changed. Review it before trying again.");
  });

  it("a queued removal whose Link changed since is a conflict on its row, and Remove sends the Link as it is now", () => {
    const far = { target: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 };
    cross = { removals: [{ holder: { host: KEY_LOCAL, terminal: A }, target: far.target, targetName: "Studio", atMs: 1, state: "conflict" }] };
    setRights(A, { links: [far] });
    const row = q("[data-testid=access-link-row]")!;
    expect(row.querySelector("[data-testid=access-link-reason]")?.textContent).toBe("Agent access changed. Review it before trying again.");
    expect(row.querySelector<HTMLInputElement>("[data-testid=access-link-answer]")!.disabled).toBe(true);
    const rm = row.querySelector<HTMLButtonElement>("[data-testid=access-link-remove]")!;
    expect(rm.disabled).toBe(false);
    click(rm);
    expect(send).toHaveBeenCalledWith("host_link_across", expect.objectContaining({ change: expect.objectContaining({ op: "remove" }) }));
  });

  it("adds a Link through the picker: grouped by Host, a shell disabled with its reason, itself left out", () => {
    click(q("[data-testid=access-link-add]"));
    expect(q("[data-testid=access-picker]")?.textContent).toContain("Choose a Terminal for this Link");
    expect(qa(".access-picker-group h3").map(h => h.textContent)).toEqual(["This computer", "Studio"]);
    const rows = qa("[data-testid=access-picker-row]");
    expect(rows.map(r => r.dataset.terminal)).toEqual([B, C, uuid(4), uuid(6)]);
    const sh = rows[2] as HTMLButtonElement;
    expect(sh.disabled).toBe(true);
    expect(sh.textContent).toContain("Only Terminals running an agent can receive a Link.");
    // A shell reads as the Tab bar shows it: "Shell" and its shell's icon, never an agent's.
    expect(sh.querySelector(".access-row-detail")?.textContent).toBe("Shell · p");
    expect(sh.textContent).not.toContain("Claude Code");
    expect(sh.querySelector("svg rect")).not.toBeNull();
    expect(rows[0].querySelector(".access-row-detail")?.textContent).toBe("Claude Code · p");
    click(sh); expect(send).not.toHaveBeenCalled();
    click(rows[0]);
    expect(q("[data-testid=access-picker]")).toBeNull();
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "link-add", target: { terminal: B } } });
  });

  it("a Terminal on another Host: a confirmation naming both Terminals and Hosts, then one call for the two-Host sequence", () => {
    click(q("[data-testid=access-link-add]"));
    const far = qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === uuid(6)) as HTMLButtonElement;
    expect(far.disabled).toBe(false);
    click(far);
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-add]")?.textContent).toContain("Alpha on This computer can send messages to Far on Studio, read its conversation, and wait for a reply.");
    click(q("[data-testid=access-confirm-add-confirm]"));
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith("host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: uuid(6) }, change: { op: "add", answerPrompts: false, rev: 0 } });
  });

  it("the cross-Host confirmation names this computer by its Ring name, as Settings → Ring lists it", () => {
    const member = (name: string, me: boolean, daemonKey: string | null) => ({
      name, role: "desktop", signKey: `${name}-sign`, thisApp: me, thisComputer: me, hostId: null, removable: true,
      presence: { kind: "online" }, enrollmentId: null, kind: "computer", daemonKey, daemonPresence: null,
    }) as const;
    const members = [member("studio-box", false, KEY_REMOTE), member("phone", false, null), member("devbox", true, KEY_LOCAL)];
    act(() => root.unmount());
    root = createRoot(container);
    ctl = new AgentAccessController(() => tabs, () => snap, send, undefined, () => members);
    ctl.open(tabs[0]);
    render();
    click(q("[data-testid=access-link-add]"));
    click(qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === uuid(6))!);
    expect(q("[data-testid=access-confirm-add]")?.textContent).toContain("Alpha on devbox can send messages to Far on Studio, read its conversation, and wait for a reply.");
  });

  it("the picker says why another Host's rows are disabled: offline, needs update", () => {
    snap = { ...snap, status: { ...snap.status, [REMOTE]: { ...snap.status[REMOTE]!, daemonCapabilities: ["agent.control"] } } };
    render();
    click(q("[data-testid=access-link-add]"));
    const far = qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === uuid(6))!;
    expect(far.textContent).toContain("Update xshell on this Host to add a Link.");
    click(q("[data-testid=access-picker-cancel]"));
    snap = { ...snap, status: { ...snap.status, [REMOTE]: { ...snap.status[REMOTE]!, status: "offline" } } };
    render();
    click(q("[data-testid=access-link-add]"));
    expect(qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === uuid(6))!.textContent).toContain("This Host is offline.");
  });

  it("Answer prompts on a Link asks first; off and Remove are sent at once", () => {
    setRights(A, { links: [link(B)] });
    const row = q("[data-testid=access-link-row]")!;
    expect(row.textContent).toContain("Beta"); expect(row.textContent).toContain("Given on Desktop");
    click(q("[data-testid=access-link-answer]"));
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-answer]")?.textContent).toContain("Allow answers to Permission Prompts?");
    expect(q("[data-testid=access-confirm-answer]")?.textContent).toContain("Alpha can approve actions in Beta");
    click(q("[data-testid=access-confirm-answer-cancel]"));
    expect(send).not.toHaveBeenCalled();
    click(q("[data-testid=access-link-answer]"));
    click(q("[data-testid=access-confirm-answer-confirm]"));
    expect(send).toHaveBeenLastCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "link-set-answer", target: { terminal: B }, answerPrompts: true } });
  });

  it("Remove a Link", () => {
    setRights(A, { links: [link(B, true)] });
    click(q("[data-testid=access-link-remove]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "link-remove", target: { terminal: B } } });
  });

  it("inbound edits go to the holder on this Host; a holder on another Host shows its Host and is changed here first", () => {
    setRights(A, { inbound: [{ holder: { terminal: C }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }, { holder: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1, rev: 1 }] });
    const [same, far] = qa("[data-testid=access-inbound-row]");
    expect(same.textContent).toContain("Gamma");
    expect(far.textContent).toContain("Far");
    expect(far.textContent).toContain("On Studio");
    // Far's Host has no copy of it: half-linked, and Remove cleans it up.
    expect(far.querySelector("[data-testid=access-inbound-reason]")?.textContent).toBe("The agent still has this Link on This computer, but Studio has no copy. You can remove the Link here.");
    click(far.querySelector("[data-testid=access-inbound-remove]"));
    expect(send).toHaveBeenCalledWith("host_link_across", { ends: { holderHost: REMOTE, holder: uuid(6), targetHost: "local", target: A }, change: { op: "remove", rev: 1 } });
    send.mockClear();
    ctl.dismiss(); ctl.open(tabs[0]); render();
    const [same2] = qa("[data-testid=access-inbound-row]");
    click(same2.querySelector("[data-testid=access-inbound-answer]"));
    expect(send).not.toHaveBeenCalled();
    click(q("[data-testid=access-confirm-answer-cancel]"));
    click(same.querySelector("[data-testid=access-inbound-remove]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: C, change: { op: "link-remove", target: { terminal: A } } });
  });

  it("grants a named request after a confirmation naming holder, target and permission; Answer prompts only by the person's choice", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "link", target: { terminal: B }, answerPrompts: true }, reason: "review the diff", atMs: Date.now() }] });
    const row = q("[data-testid=access-request-row]")!;
    expect(row.textContent).toContain("Asks for a Link to Beta");
    expect(row.textContent).toContain("Also asks to answer Permission Prompts");
    expect(row.textContent).toContain("Reason: review the diff");
    click(q("[data-testid=access-request-grant]"));
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha can message Beta, read its conversation and wait for its reply. Answering Permission Prompts is not included.");
    click(q("[data-testid=access-confirm-grant-cancel]"));
    expect(send).not.toHaveBeenCalled();
    click(q("[data-testid=access-request-answer]"));
    expect(send).not.toHaveBeenCalled();
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha can also approve actions in that Terminal");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: true } });
  });

  it("a grant onto a Terminal it already has a Link to: selectable, and the confirmation says what the grant does", () => {
    setRights(A, { links: [link(B)], requests: [{ id: R, right: { kind: "link", target: { terminal: B }, answerPrompts: true }, atMs: 1 }] });
    // Granted straight from the request (no picker steering elsewhere).
    expect(q("[data-testid=access-request-pick]")).toBeNull();
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha already has a Link to Beta. Giving access won’t change that Link.");
    click(q("[data-testid=access-confirm-grant-cancel]"));
    click(q("[data-testid=access-request-answer]"));
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha already has a Link to Beta. Giving access lets Alpha answer Permission Prompts");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: true } });
  });

  it("the grant picker keeps an already linked Terminal selectable; Add Link does not", () => {
    setRights(A, { links: [link(B)], requests: [{ id: R, right: { kind: "link", targetHint: "the reviewer" }, atMs: 1 }] });
    click(q("[data-testid=access-link-add]"));
    expect((qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === B) as HTMLButtonElement).disabled).toBe(true);
    click(q("[data-testid=access-picker-cancel]"));
    click(q("[data-testid=access-request-pick]"));
    const b = qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === B) as HTMLButtonElement;
    expect(b.disabled).toBe(false);
    expect(b.textContent).toContain("Existing Link");
    click(b);
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Giving access won’t change that Link.");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: false } });
  });

  it("a hint request is granted only after a pick, and sends the picked target", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "link", targetHint: "the codex one" }, atMs: 1 }] });
    expect(q("[data-testid=access-request-row]")?.textContent).toContain("Asks for a Link to “the codex one”");
    expect(q("[data-testid=access-request-grant]")).toBeNull();
    click(q("[data-testid=access-request-pick]"));
    expect(q("[data-testid=access-picker]")?.textContent).toContain("Choose a Terminal for this request");
    click(qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === C)!);
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha can message Gamma");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: C }, answerPrompts: false } });
  });

  it("a named target that is missing must be picked", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "link", target: { terminal: uuid(7) } }, atMs: 1 }] });
    expect(q("[data-testid=access-request-row]")?.textContent).toContain("Can’t find the requested Terminal. Choose a Terminal for this Link.");
    expect(q("[data-testid=access-request-grant]")).toBeNull();
    expect(q("[data-testid=access-request-pick]")).not.toBeNull();
  });

  it("a Control request: the Control warning, then granted on every Host", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
    expect(q("[data-testid=access-request-answer]")).toBeNull();
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Turn on Control?");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_control_across", { host: "local", terminal: A, on: true, request: R });
  });

  it("decline is sent at once", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
    click(q("[data-testid=access-request-decline]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "decline", request: R } });
  });

  it("a request never shows Permission Prompt option buttons", () => {
    setRights(A, { requests: [
      { id: R, right: { kind: "control" }, reason: "1. Yes 2. No", atMs: 1 },
      { id: uuid(8), right: { kind: "link", target: { terminal: B }, answerPrompts: true }, atMs: 1 },
      { id: uuid(10), right: { kind: "link", targetHint: "x" }, atMs: 1 },
    ] });
    for (const row of qa("[data-testid=access-request-row]")) {
      const labels = Array.from(row.querySelectorAll("button")).map(b => b.textContent);
      expect(labels.length).toBe(2);
      expect(["Give access", "Choose Terminal…"]).toContain(labels[0]);
      expect(labels[1]).toBe("Decline");
    }
  });

  describe("a Ring removal request", () => {
    const right = (expiresAtMs: number) => ({ kind: "ring-remove" as const, member: { key: "abcdef0123456789", name: "Old laptop", role: "desktop", kind: "computer" },
      enrollment: "e1", ring: "r1", expiresAtMs, removal: uuid(11) });
    const pending = (expiresAtMs = Date.now() + 600_000) => setRights(A, { control: true, requests: [{ id: R, right: right(expiresAtMs), reason: "it was sold", atMs: Date.now() }] });

    it("shows who asks, the device, the reason and the time left (the warning is in the confirmation)", () => {
      pending();
      const row = q("[data-testid=access-request-row]")!;
      expect(row.dataset.kind).toBe("ring-remove");
      expect(row.textContent).toContain("“Alpha” asks to remove “Old laptop” from the Ring");
      expect(q("[data-testid=access-ring-remove-device]")?.textContent).toBe("Old laptop · Machine · abcdef01");
      expect(row.textContent).toContain("Reason: it was sold");
      expect(q("[data-testid=access-ring-remove-expires]")?.textContent).toMatch(/^Expires in (10:00|9:5\d)$/);
      expect(q("[data-testid=access-ring-remove-warning]")).toBeNull();
      expect(Array.from(row.querySelectorAll("button")).map(b => b.textContent)).toEqual(["Remove", "Decline"]);
      expect(q("[data-testid=access-request-answer]")).toBeNull();
    });

    it("Remove asks first: the device and the warning, Cancel focused; Cancel sends nothing", () => {
      pending();
      click(q("[data-testid=access-request-grant]"));
      const dlg = q("[data-testid=access-confirm-ring-remove]")!;
      expect(dlg.textContent).toContain("Remove “Old laptop” from the Ring?");
      expect(dlg.textContent).toContain(fmt("access.ask.ringRemove.warning"));
      expect(document.activeElement).toBe(q("[data-testid=access-confirm-ring-remove-cancel]"));
      click(q("[data-testid=access-confirm-ring-remove-cancel]"));
      expect(q("[data-testid=access-confirm-ring-remove]")).toBeNull();
      expect(send).not.toHaveBeenCalled();
    });

    it("approve: confirmed, sent without a target, Removing… and every button disabled while it runs, then the outcome from the list", async () => {
      let done!: (v: unknown) => void;
      send.mockImplementationOnce(() => new Promise(r => { done = r; }));
      pending();
      click(q("[data-testid=access-request-grant]"));
      expect(send).not.toHaveBeenCalled();
      click(q("[data-testid=access-confirm-ring-remove-confirm]"));
      expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R } });
      expect(q("[data-testid=access-ring-remove-busy]")?.textContent).toBe("Removing…");
      expect(q<HTMLButtonElement>("[data-testid=access-request-grant]")!.disabled).toBe(true);
      expect(q<HTMLButtonElement>("[data-testid=access-request-decline]")!.disabled).toBe(true);
      click(q("[data-testid=access-request-grant]"));
      expect(send).toHaveBeenCalledTimes(1);
      const answered = { control: true, answered: [{ id: R, right: right(Date.now() + 600_000), state: "given" as const, atMs: 1, answeredAtMs: 2 }] };
      await act(async () => { done(answered); });
      setRights(A, answered);
      expect(q("[data-testid=access-pending]")).toBeNull();
      expect(q("[data-testid=access-request-row]")).toBeNull();
      expect(q("[data-testid=access-answered-row]")?.dataset.state).toBe("given");
      expect(q("[data-testid=access-answered-outcome]")?.textContent).toBe(fmt("access.ask.ringRemove.approved"));
    });

    it("the answered row shows what came of the removal, also when reopened", () => {
      const row = (outcome?: { state: "removed" | "failed" | "uncertain"; code?: string }) =>
        ({ id: R, right: right(1), state: "given" as const, atMs: 1, answeredAtMs: 2, ...(outcome ? { outcome } : {}) });
      for (const [outcome, text] of [
        [{ state: "removed" as const }, fmt("access.ask.ringRemove.removed")],
        [{ state: "failed" as const, code: "no_right" }, fmt("access.ask.ringRemove.err.noRight")],
        [{ state: "failed" as const, code: "odd" }, fmt("access.ask.ringRemove.err.failed", { error: "odd" })],
        [{ state: "uncertain" as const }, fmt("access.ask.ringRemove.err.uncertain")],
      ] as const) {
        setRights(A, { answered: [row(outcome)] });
        expect(q("[data-testid=access-answered-row]")?.dataset.outcome).toBe(outcome.state);
        expect(q("[data-testid=access-answered-outcome]")?.textContent).toBe(text);
      }
    });

    it("decline is sent at once", () => {
      pending();
      click(q("[data-testid=access-request-decline]"));
      expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "decline", request: R } });
    });

    it("an expired request shows as expired with only Decline, and Remove is never sent", () => {
      pending(Date.now() - 1);
      expect(q("[data-testid=access-ring-remove-expired]")?.textContent).toBe("This request has expired.");
      expect(q("[data-testid=access-ring-remove-warning]")).toBeNull();
      expect(q("[data-testid=access-request-grant]")).toBeNull();
      act(() => ctl.grantRingRemove(R));
      expect(send).not.toHaveBeenCalled();
      expect(q("[data-testid=access-error]")?.textContent).toBe("The removal deadline passed.");
      click(q("[data-testid=access-request-decline]"));
      expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "decline", request: R } });
    });

    it.each([
      [{ code: "relay_offline", message: "x" }, "Couldn’t reach the Relay."],
      [{ code: "desktop_busy", message: "x" }, "Another Ring change is in progress."],
      [{ code: "no_desktop", message: "x" }, "Open xshell on the agent’s Host."],
      [{ code: "member_changed", message: "x" }, "The device’s Ring membership changed."],
      [{ code: "timeout", message: "" }, "Couldn’t confirm removal. Check Settings → Ring."],
      [{ code: "remote", message: "caller_stale_run: relaunched" }, "The agent’s Terminal was relaunched or closed."],
      [{ code: "not_found", message: "x" }, "This request is no longer pending."],
      [{ code: "weird", message: "the disk is full" }, "Couldn’t remove the device: the disk is full"],
    ])("an error is shown by its key (%o)", async (err, text) => {
      send.mockImplementationOnce(() => Promise.reject(err));
      pending();
      click(q("[data-testid=access-request-grant]"));
      await act(async () => { click(q("[data-testid=access-confirm-ring-remove-confirm]")); });
      render();
      expect(q("[data-testid=access-error]")?.textContent).toBe(text);
      expect(q("[data-testid=access-ring-remove-busy]")).toBeNull();
      expect(q<HTMLButtonElement>("[data-testid=access-request-grant]")!.disabled).toBe(false);
    });

    it("ended removals stay readable: declined and expired", () => {
      setRights(A, { answered: [
        { id: R, right: right(1), state: "declined", atMs: 1, answeredAtMs: 2 },
        { id: uuid(12), right: right(1), state: "expired", atMs: 1, answeredAtMs: 2 },
      ] });
      expect(qa("[data-testid=access-answered-outcome]").map(e => e.textContent)).toEqual(["Declined", "This request has expired."]);
    });

    it("an unknown request kind is not shown as Control and offers only Decline", () => {
      setRights(A, { requests: [{ id: R, right: { kind: "something-new" } as unknown as { kind: "control" }, atMs: 1 }] });
      const row = q("[data-testid=access-request-row]")!;
      expect(row.textContent).not.toContain("Asks for Control");
      expect(Array.from(row.querySelectorAll("button")).map(b => b.textContent)).toEqual(["Decline"]);
    });
  });

  it("the pending change disables every control until the list shows it", async () => {
    let done!: (v: unknown) => void;
    send.mockImplementationOnce(() => new Promise(r => { done = r; }));
    setRights(A, { links: [link(B)] });
    click(q("[data-testid=access-link-remove]"));
    expect(q<HTMLButtonElement>("[data-testid=access-link-add]")!.disabled).toBe(true);
    expect(q<HTMLInputElement>("[data-testid=access-control-switch]")!.disabled).toBe(true);
    await act(async () => { done({}); });
    render();
    expect(q("[data-testid=access-pending]")).not.toBeNull();
    expect(q("[data-testid=access-link-row]")).not.toBeNull();
    setRights(A, {});
    expect(q("[data-testid=access-pending]")).toBeNull();
    expect(q("[data-testid=access-link-row]")).toBeNull();
  });

  it("after a confirmation, focus goes back to the switch; while the change is pending it is disabled, and it gets focus again when the change settles", async () => {
    let done!: (v: unknown) => void;
    send.mockImplementationOnce(() => new Promise(r => { done = r; }));
    const sw = q<HTMLInputElement>("[data-testid=access-control-switch]")!;
    act(() => sw.focus());
    click(sw);
    expect(document.activeElement).toBe(q("[data-testid=access-confirm-control-cancel]"));
    // The app behind the confirmation is inert while it is open.
    expect(q("[data-testid=access-panel]")!.closest("[inert]")).not.toBeNull();
    click(q("[data-testid=access-confirm-control-confirm]"));
    expect(q("[data-testid=access-confirm-control]")).toBeNull();
    expect(q("[data-testid=access-panel]")!.closest("[inert]")).toBeNull();
    expect(sw.disabled).toBe(true);
    // A disabled control loses focus in a browser (happy-dom keeps it): as a browser does.
    act(() => sw.blur());
    await act(async () => { done({}); });
    setRights(A, { control: true });
    expect(q("[data-testid=access-pending]")).toBeNull();
    expect(sw.disabled).toBe(false);
    expect(document.activeElement).toBe(sw);
  });

  it("a cancelled confirmation gives focus back to the switch", () => {
    const sw = q("[data-testid=access-control-switch]")!;
    act(() => sw.focus());
    click(sw);
    act(() => { window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })); });
    expect(q("[data-testid=access-confirm-control]")).toBeNull();
    expect(q("[data-testid=access-panel]")).not.toBeNull();
    expect(document.activeElement).toBe(sw);
  });

  describe("keyboard: only the topmost modal handles Tab and Escape", () => {
    // happy-dom does not move focus on Tab: do what a browser does when the key is not taken.
    const press = (key: string, shiftKey = false) => act(() => {
      const at = (document.activeElement ?? document.body) as HTMLElement;
      const e = new KeyboardEvent("keydown", { key, shiftKey, bubbles: true, cancelable: true });
      at.dispatchEvent(e);
      if (key !== "Tab" || e.defaultPrevented) return;
      const all = focusables(document.body).filter(el => !el.closest("[inert]"));
      const i = all.indexOf(at);
      all[(i + (shiftKey ? -1 : 1) + all.length) % all.length]?.focus();
    });
    const active = () => document.activeElement as HTMLElement;

    it("a nested confirmation: Tab and Shift+Tab move through it and wrap; Escape closes only it; focus returns", () => {
      const sw = q("[data-testid=access-control-switch]")!;
      act(() => sw.focus());
      click(sw);
      const confirm = q("[data-testid=access-confirm-control]")!;
      const list = focusables(confirm);
      expect(active()).toBe(q("[data-testid=access-confirm-control-cancel]"));
      press("Tab");
      expect(active()).toBe(q("[data-testid=access-confirm-control-confirm]"));
      press("Tab");
      expect(active()).toBe(list[0]);
      press("Tab", true);
      expect(active()).toBe(list[list.length - 1]);
      press("Tab", true);
      expect(active()).toBe(q("[data-testid=access-confirm-control-cancel]"));
      press("Escape");
      expect(q("[data-testid=access-confirm-control]")).toBeNull();
      expect(q("[data-testid=access-panel]")).not.toBeNull();
      expect(send).not.toHaveBeenCalled();
      expect(active()).toBe(sw);
    });

    it("the picker: Tab and Shift+Tab stay in it; Escape closes only it; focus returns", () => {
      const add = q("[data-testid=access-link-add]")!;
      act(() => add.focus());
      click(add);
      const picker = q("[data-testid=access-picker]")!;
      const list = focusables(picker);
      expect(active()).toBe(q("[data-testid=access-picker-search]"));
      press("Tab");
      expect(active()).toBe(list[1]);
      press("Tab", true);
      press("Tab", true);
      expect(active()).toBe(list[list.length - 1]);
      press("Tab");
      expect(active()).toBe(list[0]);
      press("Escape");
      expect(q("[data-testid=access-picker]")).toBeNull();
      expect(q("[data-testid=access-panel]")).not.toBeNull();
      expect(active()).toBe(add);
    });
  });

  it("Escape does not close the panel (it is no dialog); the panel leaves when its Terminal leaves the list", () => {
    act(() => { q("[data-testid=access-panel]")!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
    expect(q("[data-testid=access-panel]")).not.toBeNull();
    snap = { ...snap, live: { ...snap.live, local: snap.live.local!.filter(t => t.terminal !== A) } };
    act(() => ctl.invalidate()); render();
    expect(q("[data-testid=access-panel]")).toBeNull();
  });

  it("a grant between two Terminals on a remote Host omits host", () => {
    act(() => root.unmount());
    snap = snapshot([], [term(1, { name: "Alpha", rights: { requests: [{ id: R, right: { kind: "link", targetHint: "beta" }, atMs: 1 }] } }), term(2, { name: "Beta" })]);
    tabs = snap.live[REMOTE]!.map(t => tabOf(t, REMOTE));
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    root = createRoot(container);
    ctl.open(tabs[0]); render();
    click(q("[data-testid=access-request-pick]"));
    const row = qa("[data-testid=access-picker-row]").find(r => r.dataset.terminal === B)! as HTMLButtonElement;
    expect(row.disabled).toBe(false);
    click(row);
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: REMOTE, terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: false } });
  });
});

describe("AgentAccessSidePanel (the side panel slot)", () => {
  let deps: AccessPanelDeps;
  let refresh: ReturnType<typeof vi.fn>;
  type Opts = { reveal?: number; onScreen?: boolean; active?: boolean };
  const panel = (tab: Tab, o: Opts = {}) => <AgentAccessSidePanel key={tab.id} tab={tab} snap={snap} deps={deps} reveal={o.reveal ?? 0} onScreen={o.onScreen} active={o.active} />;
  const mount = (tab: Tab, reveal = 0, o: Opts = {}) => act(() => root.render(panel(tab, { ...o, reveal })));
  const close = () => act(() => root.render(<></>));
  const withRights = (rights: TerminalRights) => { snap = { ...snap, live: { ...snap.live, local: snap.live.local!.map(t => t.terminal === A ? { ...t, rights } : t) } }; };
  const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd).length;
  beforeEach(() => {
    act(() => root.unmount()); root = createRoot(container);
    refresh = vi.fn(async () => {});
    deps = accessPanelDeps({ tabs: () => tabs, snapshot: () => snap, send, refresh });
    vi.mocked(invoke).mockClear(); vi.mocked(listen).mockClear();
  });
  afterEach(() => { deps.bindings.dispose(); });

  it("its title names the Terminal (ellipsis, the full text as tooltip) and the content is inline", () => {
    mount(tabs[0]);
    const title = q("[data-testid=access-panel-title]")!;
    expect(title.textContent).toBe("Agent access for Alpha");
    expect(title.getAttribute("title")).toBe("Agent access for Alpha");
    expect(q("[data-testid=access-side-panel] [data-testid=access-panel]")?.getAttribute("aria-labelledby")).toBe(title.id);
    expect(q("[data-testid=access-control-switch]")).not.toBeNull();
    expect(q("[role=dialog]")).toBeNull();
  });

  it("a Terminal it can't manage shows the one-line reason instead of controls", () => {
    mount({ ...tabs[0], host: undefined, terminal: undefined, id: "in-process" });
    expect(q("[data-testid=access-unavailable]")?.textContent).toBe(fmt("access.menu.unavailable.inProcess"));
    expect(q("[data-testid=access-panel]")).toBeNull();
    expect(q("input[role=switch]")).toBeNull();
  });

  it("a Host that is offline: the reason; when it is back, the controls", () => {
    snap = { ...snap, status: { ...snap.status, local: { ...snap.status.local!, status: "offline" } } };
    mount(tabs[0]);
    expect(q("[data-testid=access-unavailable]")?.textContent).toBe(fmt("access.menu.unavailable.offline"));
    snap = { ...snap, status: { ...snap.status, local: { ...snap.status.local!, status: "connected" } } };
    mount(tabs[0]);
    expect(q("[data-testid=access-unavailable]")).toBeNull();
    expect(q("[data-testid=access-control-switch]")).not.toBeNull();
  });

  describe("a change in flight belongs to the Terminal binding, not to the mounted panel", () => {
    const ringRight = { kind: "ring-remove" as const, member: { key: "abcdef0123456789", name: "Old laptop", role: "desktop", kind: "computer" }, enrollment: "e1", ring: "r1", expiresAtMs: Date.now() + 600_000, removal: uuid(11) };
    const cases = [
      { name: "a Ring removal", rights: { control: true, requests: [{ id: R, right: ringRight, atMs: 1 }] } as TerminalRights, again: "[data-testid=access-request-grant]",
        start: () => { click(q("[data-testid=access-request-grant]")); click(q("[data-testid=access-confirm-ring-remove-confirm]")); },
        after: { control: true, answered: [{ id: R, right: ringRight, state: "given" as const, atMs: 1, answeredAtMs: 2 }] } as TerminalRights },
      { name: "a Link write", rights: { links: [link(B)] } as TerminalRights, again: "[data-testid=access-link-remove]",
        start: () => click(q("[data-testid=access-link-remove]")), after: {} as TerminalRights },
      { name: "a Control change", rights: {} as TerminalRights, again: "[data-testid=access-control-switch]",
        start: () => { click(q("[data-testid=access-control-switch]")); click(q("[data-testid=access-confirm-control-confirm]")); }, after: { control: true } as TerminalRights },
    ];
    it.each(cases)("$name: closed and opened again it still shows pending, is not offered again, and its outcome arrives once", async c => {
      let done!: (v: unknown) => void;
      send.mockImplementationOnce(() => new Promise(r => { done = r; }));
      withRights(c.rights);
      mount(tabs[0]);
      c.start();
      expect(send).toHaveBeenCalledTimes(1);
      expect(q("[data-testid=access-pending]")).not.toBeNull();
      close();
      expect(q("[data-testid=access-panel]")).toBeNull();
      mount(tabs[0]);
      expect(q("[data-testid=access-pending]")).not.toBeNull();
      const again = q<HTMLButtonElement | HTMLInputElement>(c.again)!;
      expect(again.disabled).toBe(true);
      click(again);
      expect(send).toHaveBeenCalledTimes(1);
      close();
      await act(async () => { done({}); });
      withRights(c.after);
      mount(tabs[0]);
      expect(q("[data-testid=access-pending]")).toBeNull();
      expect(qa("[data-testid=access-error]")).toHaveLength(0);
      expect(send).toHaveBeenCalledTimes(1);
    });

    it("a failure that arrives while the panel is closed shows once when it opens again", async () => {
      let fail!: (e: unknown) => void;
      send.mockImplementationOnce(() => new Promise((_, r) => { fail = r; }));
      withRights({ links: [link(B)] });
      mount(tabs[0]);
      click(q("[data-testid=access-link-remove]"));
      close();
      await act(async () => { fail({ code: "store_failed", message: "disk full" }); });
      mount(tabs[0]);
      expect(qa("[data-testid=access-error]")).toHaveLength(1);
      expect(q("[data-testid=access-pending]")).toBeNull();
      expect(q<HTMLButtonElement>("[data-testid=access-link-remove]")!.disabled).toBe(false);
      // Seen: closed and opened again, it is gone (as when the dialog closed).
      close(); mount(tabs[0]);
      expect(qa("[data-testid=access-error]")).toHaveLength(0);
    });

    it("a note of a finished change (the holder's copy updated later) goes once the panel was shown and closed", async () => {
      send.mockImplementationOnce(async () => ({ holderError: { code: "offline", message: "x" } }));
      const far = { target: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 };
      withRights({ links: [far] });
      mount(tabs[0]);
      click(q("[data-testid=access-link-remove]"));
      await act(async () => {});
      withRights({}); mount(tabs[0]);
      expect(q("[data-testid=access-note]")?.textContent).toBe("The change took effect, but xshell couldn’t update its copy on This computer.");
      close(); mount(tabs[0]);
      expect(q("[data-testid=access-note]")).toBeNull();
    });

    it("an unknown outcome (timeout) is seen once too: closed and opened again, its error is gone", async () => {
      send.mockImplementationOnce(async () => { throw { code: "timeout", message: "x" }; });
      withRights({ links: [link(B)] });
      mount(tabs[0]);
      click(q("[data-testid=access-link-remove]"));
      await act(async () => {});
      expect(qa("[data-testid=access-error]")).toHaveLength(1);
      close(); mount(tabs[0]);
      expect(qa("[data-testid=access-error]")).toHaveLength(0);
      expect(deps.bindings.get(tabs[0]).getSnapshot().dialog?.unconfirmed ?? null).toBeNull();
    });

    it("the fallback timers end with the binding: a closed Tab refreshes nothing later", async () => {
      vi.useFakeTimers();
      try {
        send.mockImplementationOnce(async () => ({}));
        withRights({ links: [link(B)] });
        mount(tabs[0]);
        click(q("[data-testid=access-link-remove]"));
        await act(async () => {}); // replied; the list does not show it yet: the 1.5 s wait runs
        expect(q("[data-testid=access-pending]")).not.toBeNull();
        close();
        expect(deps.bindings.size).toBe(1);
        deps.bindings.prune(tabs.slice(1)); // Alpha's Tab closed
        expect(deps.bindings.size).toBe(0);
        await act(async () => { vi.advanceTimersByTime(10_000); });
        expect(refresh).not.toHaveBeenCalled();
      } finally { vi.useRealTimers(); }
    });

    it("a Tab that stays keeps its binding; one whose Terminal is replaced gets a new one", () => {
      mount(tabs[0]);
      deps.bindings.prune(tabs);
      expect(deps.bindings.size).toBe(1);
      deps.bindings.prune([{ ...tabs[0], terminal: uuid(42) }, ...tabs.slice(1)]);
      expect(deps.bindings.size).toBe(0);
    });
  });

  describe("C8d: the note of a Link removal still owed follows the Desktop's record", () => {
    const owedLink = { target: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 };
    const owed: RemovalView = { holder: { host: KEY_LOCAL, terminal: A }, target: owedLink.target, targetName: "Studio", atMs: 1, state: "pending" };
    const NOTE = "The agent still has this Link on Studio until xshell can reach that Host and remove it.";
    let record: CrossView;
    let handlers: Array<(e: unknown) => void>;
    const fire = () => act(async () => { for (const h of [...handlers]) h({}); });
    beforeEach(() => {
      record = { removals: [] };
      handlers = [];
      vi.mocked(invoke).mockImplementation(async (cmd: string) => cmd === "cross_host_pending" ? record : null);
      vi.mocked(listen).mockImplementation((async (e: string, h: (e: unknown) => void) => {
        if (e === CROSS_HOST_EVENT) handlers.push(h);
        return () => { const i = handlers.indexOf(h); if (i >= 0) handlers.splice(i, 1); };
      }) as unknown as typeof listen);
    });
    afterEach(() => { vi.mocked(invoke).mockImplementation(async () => null); vi.mocked(listen).mockImplementation(async () => () => {}); });

    // Remove the Link while its target's Host is down: the reply says the removal is owed, the
    // backend records it and announces the change; the holder's copy is gone.
    const removeWhileDown = async () => {
      send.mockImplementationOnce(async () => ({ pending: true }));
      withRights({ links: [owedLink] });
      mount(tabs[0]); await act(async () => {});
      click(q("[data-testid=access-link-remove]"));
      await act(async () => {});
      record = { removals: [owed] }; await fire();
      withRights({}); mount(tabs[0]); await act(async () => {});
      expect(q("[data-testid=access-note]")?.textContent).toBe(NOTE);
      expect(qa("[data-testid=access-debt-link]")).toHaveLength(1);
    };

    it("panel open: the Host comes back, the removal is delivered, the event's read drops the note and the debt", async () => {
      await removeWhileDown();
      // Another read that still has it keeps the note.
      await fire();
      expect(q("[data-testid=access-note]")?.textContent).toBe(NOTE);
      record = { removals: [] }; await fire();
      expect(q("[data-testid=access-debt]")).toBeNull();
      expect(q("[data-testid=access-note]")).toBeNull();
    });

    it("panel hidden while it is delivered, then shown: it reads at once and the note is gone", async () => {
      await removeWhileDown();
      mount(tabs[0], 0, { onScreen: false });
      record = { removals: [] }; await fire();
      const before = calls("cross_host_pending");
      mount(tabs[0], 0, { onScreen: true }); await act(async () => {});
      expect(calls("cross_host_pending")).toBe(before + 1);
      expect(q("[data-testid=access-debt]")).toBeNull();
      expect(q("[data-testid=access-note]")).toBeNull();
    });

    it("panel closed while it is delivered, then opened (scenario C8d): no stale note; while still owed it stays", async () => {
      await removeWhileDown();
      close(); mount(tabs[0]); await act(async () => {});
      expect(q("[data-testid=access-note]")?.textContent).toBe(NOTE); // still owed: still true
      close();
      record = { removals: [] };
      mount(tabs[0]); await act(async () => {});
      expect(q("[data-testid=access-debt]")).toBeNull();
      expect(q("[data-testid=access-note]")).toBeNull();
    });

    it("a read that fails keeps the note (a failed read is never taken for nothing owed)", async () => {
      await removeWhileDown();
      vi.mocked(invoke).mockImplementation(async (cmd: string) => { if (cmd === "cross_host_pending") throw new Error("disk"); return null; });
      await fire();
      expect(q("[data-testid=access-note]")?.textContent).toBe(NOTE);
      expect(q("[data-testid=access-store-error]")).not.toBeNull();
    });
  });

  describe("off screen and inactive", () => {
    it("a hidden panel reads nothing and its countdown does not tick; on screen again it reads", () => {
      const interval = vi.spyOn(globalThis, "setInterval");
      try {
        withRights({ requests: [{ id: R, right: { kind: "ring-remove", member: { key: "abcdef0123456789", name: "Old laptop", role: "desktop", kind: "computer" }, enrollment: "e1", ring: "r1", expiresAtMs: Date.now() + 600_000, removal: uuid(11) }, atMs: 1 }] });
        mount(tabs[0], 0, { onScreen: false });
        expect(calls("cross_host_pending")).toBe(0);
        expect(calls("host_control_report")).toBe(0);
        expect(vi.mocked(listen)).not.toHaveBeenCalledWith(CROSS_HOST_EVENT, expect.anything());
        expect(interval).not.toHaveBeenCalled();
        mount(tabs[0], 0, { onScreen: true });
        expect(calls("cross_host_pending")).toBe(1);
        expect(calls("host_control_report")).toBe(1);
        expect(interval).toHaveBeenCalledTimes(1);
      } finally { interval.mockRestore(); }
    });

    it("the pending-removals read is shared: two panels on screen read it once per change", () => {
      vi.mocked(listen).mockClear();
      act(() => root.render(<>{panel(tabs[0])}{panel(tabs[1])}</>));
      expect(calls("cross_host_pending")).toBe(1);
      expect(calls("host_control_report")).toBe(2);
      // One listener for the shared read, one per panel for its own Control report.
      expect(vi.mocked(listen).mock.calls.filter(([e]) => e === CROSS_HOST_EVENT)).toHaveLength(3);
    });

    it("an unsubmitted confirmation is cancelled when its Terminal stops being the active one; nothing is sent", () => {
      mount(tabs[0], 0, { active: true });
      click(q("[data-testid=access-control-switch]"));
      expect(q("[data-testid=access-confirm-control]")).not.toBeNull();
      mount(tabs[0], 0, { active: false });
      expect(q("[data-testid=access-confirm-control]")).toBeNull();
      expect(document.querySelector("[inert]")).toBeNull();
      mount(tabs[0], 0, { active: true });
      expect(q("[data-testid=access-confirm-control]")).toBeNull();
      expect(send).not.toHaveBeenCalled();
    });

    it("a split pane that is not the active one still asks; its confirmation goes when it leaves the screen", () => {
      mount(tabs[0], 0, { active: false });
      click(q("[data-testid=access-control-switch]"));
      expect(q("[data-testid=access-confirm-control]")).not.toBeNull();
      mount(tabs[0], 0, { active: false, onScreen: false });
      expect(q("[data-testid=access-confirm-control]")).toBeNull();
      expect(send).not.toHaveBeenCalled();
    });

    it("an open picker is closed when its Terminal stops being the active one", () => {
      mount(tabs[0], 0, { active: true });
      click(q("[data-testid=access-link-add]"));
      expect(q("[data-testid=access-picker]")).not.toBeNull();
      mount(tabs[0], 0, { active: false });
      expect(q("[data-testid=access-picker]")).toBeNull();
      mount(tabs[0], 0, { active: true });
      expect(q("[data-testid=access-picker]")).toBeNull();
      expect(send).not.toHaveBeenCalled();
    });
  });

  describe("focus", () => {
    it("a mark that reveals it focuses its title", () => {
      mount(tabs[0], 0);
      expect(document.activeElement).not.toBe(q("[data-testid=access-panel-title]"));
      mount(tabs[0], 1);
      expect(document.activeElement).toBe(q("[data-testid=access-panel-title]"));
      // Another Tab's reveal sets this one back to 0: nothing moves.
      const sw = q("[data-testid=access-control-switch]")!;
      act(() => sw.focus());
      mount(tabs[0], 0);
      expect(document.activeElement).toBe(sw);
      mount(tabs[0], 2);
      expect(document.activeElement).toBe(q("[data-testid=access-panel-title]"));
    });

    it("a mark that opens a closed panel: it mounts with the reveal set and has the focus at once", () => {
      mount(tabs[0], 3);
      expect(document.activeElement).toBe(q("[data-testid=access-panel-title]"));
      // Closed and opened again (the rail button) for the same reveal: it does not take focus again.
      const other = document.createElement("button"); document.body.append(other);
      close(); act(() => other.focus());
      mount(tabs[0], 3);
      expect(document.activeElement).toBe(other);
    });

    it("the terminal that becomes visible leaves the focus to a revealed panel; another split pane keeps its focus later", () => {
      vi.useFakeTimers();
      try {
        mount(tabs[0], 1);
        const title = q("[data-testid=access-panel-title]")!;
        expect(terminalMayTakeFocus()).toBe(false);
        // The person moves on to another pane's terminal: nothing takes it back.
        const xterm = document.createElement("textarea");
        xterm.className = "xterm-helper-textarea";
        document.body.append(xterm);
        act(() => xterm.focus());
        expect(terminalMayTakeFocus()).toBe(true);
        act(() => { vi.advanceTimersByTime(5000); });
        expect(document.activeElement).toBe(xterm);
        expect(document.activeElement).not.toBe(title);
      } finally { vi.useRealTimers(); }
    });

    it("after a grant its request row is gone: focus goes to the panel's title, not to nothing", async () => {
      send.mockImplementation(async () => null);
      withRights({ requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
      mount(tabs[0]);
      const give = q("[data-testid=access-request-grant]")!;
      act(() => give.focus());
      click(give);
      await act(async () => { click(q("[data-testid=access-confirm-grant-confirm]")); });
      act(() => (document.activeElement as HTMLElement | null)?.blur());
      withRights({ control: true });
      mount(tabs[0]);
      expect(q("[data-testid=access-pending]")).toBeNull();
      expect(q("[data-testid=access-request-row]")).toBeNull();
      expect(document.activeElement).toBe(q("[data-testid=access-panel-title]"));
    });

    it("focus inside the confirmation never replaces the control that opened it: after OK it returns there", async () => {
      let done!: (v: unknown) => void;
      send.mockImplementationOnce(() => new Promise(r => { done = r; }));
      withRights({ links: [link(B)] });
      mount(tabs[0]);
      const answer = q<HTMLInputElement>("[data-testid=access-link-answer]")!;
      act(() => answer.focus());
      click(answer);
      const ok = q<HTMLButtonElement>("[data-testid=access-confirm-answer-confirm]")!;
      act(() => ok.focus()); // focus events of the portaled modal reach the panel in React
      click(ok);
      expect(answer.disabled).toBe(true);
      act(() => answer.blur());
      await act(async () => { done({}); });
      withRights({ links: [link(B, true)] });
      mount(tabs[0]);
      expect(q("[data-testid=access-pending]")).toBeNull();
      expect(document.activeElement).toBe(answer);
    });

    it("a cancelled picker gives focus back to the button that opened it, also when it was clicked without focus", () => {
      mount(tabs[0]);
      const add = q("[data-testid=access-link-add]")!;
      click(add);
      expect(document.activeElement).toBe(q("[data-testid=access-picker-search]"));
      act(() => { document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })); });
      expect(q("[data-testid=access-picker]")).toBeNull();
      expect(document.activeElement).toBe(add);
    });
  });
});
