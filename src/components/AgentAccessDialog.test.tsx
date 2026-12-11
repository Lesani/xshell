// @vitest-environment happy-dom
import { act, useSyncExternalStore } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegistrySnapshot } from "../hosts/registry";
import type { TerminalRights } from "../hosts/types";
import type { Tab } from "../types";
import { AgentAccessController } from "../rights/controller";
import { fmt } from "../rights/strings";
import { KEY_REMOTE, REMOTE, snapshot, tabOf, term, uuid } from "../rights/testKit";
import { AgentAccessDialog } from "./AgentAccessDialog";
import { focusables } from "./useModal";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const A = uuid(1), B = uuid(2), C = uuid(3), R = uuid(9);
let snap: RegistrySnapshot, tabs: Tab[], ctl: AgentAccessController, send: ReturnType<typeof vi.fn>;
let root: Root, container: HTMLDivElement;

function Harness({ n: _n }: { n: number }) {
  const state = useSyncExternalStore(ctl.subscribe, ctl.getSnapshot);
  const tab = state.dialog ? ctl.currentTab() : undefined;
  return state.dialog && tab ? <AgentAccessDialog dialog={state.dialog} tab={tab} tabs={tabs} snap={snap} controller={ctl} /> : null;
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
  snap = snapshot([term(1, { name: "Alpha" }), term(2, { name: "Beta" }), term(3, { name: "Gamma", agent: "codex" }), term(4, { name: "Sh", shell: true })], [term(6, { name: "Far" })]);
  tabs = snap.live.local!.map(t => tabOf(t));
  send = vi.fn(() => new Promise(() => {}));
  ctl = new AgentAccessController(() => tabs, () => snap, send);
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
  ctl.open(tabs[0]);
  render();
});
afterEach(() => { act(() => root.unmount()); container.remove(); document.body.innerHTML = ""; vi.unstubAllGlobals(); });

describe("AgentAccessDialog", () => {
  it("shows the Terminal's name and the empty sections", () => {
    expect(q("[data-testid=access-dialog]")?.textContent).toContain("Agent access for Alpha");
    expect(q("[data-testid=access-links]")?.textContent).toContain("This agent has no Links to other Terminals.");
    expect(q("[data-testid=access-requests]")?.textContent).toContain("No access requests.");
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
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "control", on: true } });
    expect(q("[data-testid=access-pending]")?.textContent).toBe("Waiting for Host confirmation…");
  });

  it("Control off is sent at once", () => {
    setRights(A, { control: true });
    expect(q<HTMLInputElement>("[data-testid=access-control-switch]")!.checked).toBe(true);
    click(q("[data-testid=access-control-switch]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "control", on: false } });
  });

  it("adds a Link through the picker: shells and itself are left out, another Host is disabled with its reason", () => {
    click(q("[data-testid=access-link-add]"));
    expect(q("[data-testid=access-picker]")?.textContent).toContain("Choose a Terminal for this Link");
    const rows = qa("[data-testid=access-picker-row]");
    expect(rows.map(r => r.dataset.terminal)).toEqual([B, C, uuid(6)]);
    const far = rows[2] as HTMLButtonElement;
    expect(far.disabled).toBe(true);
    expect(far.textContent).toContain("Links to Terminals on another Host aren’t available yet.");
    click(far); expect(send).not.toHaveBeenCalled();
    click(rows[0]);
    expect(q("[data-testid=access-picker]")).toBeNull();
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "link-add", target: { terminal: B } } });
  });

  it("Answer prompts on a Link asks first; off and Remove are sent at once", () => {
    setRights(A, { links: [link(B)] });
    const row = q("[data-testid=access-link-row]")!;
    expect(row.textContent).toContain("Beta"); expect(row.textContent).toContain("Given on Desktop");
    click(q("[data-testid=access-link-answer]"));
    expect(send).not.toHaveBeenCalled();
    expect(q("[data-testid=access-confirm-answer]")?.textContent).toContain("Allow answers to Permission Prompts?");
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

  it("inbound edits go to the holder; a holder on another Host is disabled with its reason", () => {
    setRights(A, { inbound: [{ holder: { terminal: C }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }, { holder: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }] });
    const [same, far] = qa("[data-testid=access-inbound-row]");
    expect(same.textContent).toContain("Gamma");
    expect(far.textContent).toContain("Far");
    expect(far.querySelector("[data-testid=access-inbound-disabled]")?.textContent).toBe("Links from another Host can’t be changed here yet.");
    expect(far.querySelector<HTMLButtonElement>("[data-testid=access-inbound-remove]")!.disabled).toBe(true);
    expect(far.querySelector<HTMLInputElement>("[data-testid=access-inbound-answer]")!.disabled).toBe(true);
    click(far.querySelector("[data-testid=access-inbound-remove]")); expect(send).not.toHaveBeenCalled();
    click(same.querySelector("[data-testid=access-inbound-answer]"));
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
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha can message Beta, read its conversation and wait for it. Answering Permission Prompts is not included.");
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
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha already has a Link to Beta. Giving access leaves that Link as it is.");
    click(q("[data-testid=access-confirm-grant-cancel]"));
    click(q("[data-testid=access-request-answer]"));
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Alpha already has a Link to Beta. Giving access adds answering Permission Prompts");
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
    expect(b.textContent).toContain("Already linked");
    click(b);
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Giving access leaves that Link as it is.");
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

  it("a Control request: the Control warning, then grant without target", () => {
    setRights(A, { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
    expect(q("[data-testid=access-request-answer]")).toBeNull();
    click(q("[data-testid=access-request-grant]"));
    expect(q("[data-testid=access-confirm-grant]")?.textContent).toContain("Turn on Control?");
    click(q("[data-testid=access-confirm-grant-confirm]"));
    expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R } });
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
      expect(row.textContent).toContain("Alpha asks to remove Old laptop");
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
      expect(q("[data-testid=access-error]")?.textContent).toBe("The time to approve this request has ended. The device was not removed.");
      click(q("[data-testid=access-request-decline]"));
      expect(send).toHaveBeenCalledWith("host_term_rights", { host: "local", terminal: A, change: { op: "decline", request: R } });
    });

    it.each([
      [{ code: "relay_offline", message: "x" }, "Couldn’t reach the Relay. The device was not removed. Try again when you’re online."],
      [{ code: "desktop_busy", message: "x" }, "xshell on that Host is busy with another Ring change. Try again in a moment."],
      [{ code: "no_desktop", message: "x" }, "The xshell app isn’t running on the agent’s Host. Open it there and try again."],
      [{ code: "member_changed", message: "x" }, "The device changed after the agent asked. The device was not removed."],
      [{ code: "timeout", message: "" }, "Couldn’t confirm the removal. Check Settings → Ring before trying again."],
      [{ code: "remote", message: "caller_stale_run: relaunched" }, "The agent’s Terminal was relaunched. The device was not removed."],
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
      expect(qa("[data-testid=access-answered-outcome]").map(e => e.textContent)).toEqual(["Declined.", "This request has expired."]);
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

  it("gives focus back to the terminal it was opened over, also after a nested confirmation", () => {
    act(() => root.unmount());
    root = createRoot(container);
    const terminal = document.createElement("textarea");
    terminal.className = "xterm-helper-textarea";
    document.body.append(terminal);
    function WithReturn() {
      const state = useSyncExternalStore(ctl.subscribe, ctl.getSnapshot);
      const tab = state.dialog ? ctl.currentTab() : undefined;
      return state.dialog && tab ? <AgentAccessDialog dialog={state.dialog} tab={tab} tabs={tabs} snap={snap} controller={ctl} returnFocus={terminal} /> : null;
    }
    act(() => root.render(<WithReturn />));
    expect(q("[data-testid=access-dialog]")!.contains(document.activeElement)).toBe(true);
    click(q("[data-testid=access-control-switch]"));
    act(() => { window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })); });
    expect(q("[data-testid=access-confirm-control]")).toBeNull();
    act(() => { q("[data-testid=access-dialog]")!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
    expect(q("[data-testid=access-dialog]")).toBeNull();
    expect(document.activeElement).toBe(terminal);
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
      expect(q("[data-testid=access-dialog]")).not.toBeNull();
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
      expect(q("[data-testid=access-dialog]")).not.toBeNull();
      expect(active()).toBe(add);
    });
  });

  it("closes with Escape, and when its Terminal leaves the list", () => {
    act(() => { q("[data-testid=access-dialog]")!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
    expect(q("[data-testid=access-dialog]")).toBeNull();
    ctl.open(tabs[0]); render();
    expect(q("[data-testid=access-dialog]")).not.toBeNull();
    snap = { ...snap, live: { ...snap.live, local: snap.live.local!.filter(t => t.terminal !== A) } };
    act(() => ctl.invalidate()); render();
    expect(q("[data-testid=access-dialog]")).toBeNull();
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
