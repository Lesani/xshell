// @vitest-environment happy-dom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { StartupParametersPopover, type StartupParametersPopoverProps } from "./StartupParametersPopover";
import { fmt } from "../hosts/strings";

let container: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => { await act(async () => root.unmount()); container.remove(); });

const anchor = { left: 900, top: 100, right: 928, bottom: 128, width: 28, height: 28, x: 900, y: 100, toJSON() {} } as DOMRect;
function props(over: Partial<StartupParametersPopoverProps> = {}): StartupParametersPopoverProps {
  return {
    anchor, agent: "claude", agentLabel: "Claude Code", spec: [], offered: [], held: new Set(), blocked: null, working: false,
    applying: false, error: null, onApply: vi.fn(), onRemove: vi.fn(), onClose: vi.fn(), ...over,
  };
}
async function render(p: StartupParametersPopoverProps) { await act(async () => { root.render(<StartupParametersPopover {...p} />); }); return p; }
const $ = <T extends Element = HTMLElement>(sel: string) => document.body.querySelector<T>(sel);
const row = (entry: string) => $(`[data-params-entry="${CSS.escape(entry)}"]`);
const box = (entry: string) => row(entry)!.querySelector<HTMLInputElement>("input[type=checkbox]")!;
const apply = () => $<HTMLButtonElement>("[data-params-apply]")!;
async function click(el: Element) { await act(async () => { (el as HTMLElement).click(); }); }
async function type(text: string) {
  const input = $<HTMLInputElement>("[data-params-input]")!;
  await act(async () => {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    setter.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => { input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })); });
}

describe("StartupParametersPopover", () => {
  it("shows the offered and set entries, ticked from the spec; X only on unheld offered entries; held tooltip", async () => {
    await render(props({ spec: ["--model opus"], offered: ["--verbose", "--model opus"], held: new Set(["--model opus"]) }));
    expect([...document.body.querySelectorAll("[data-params-entry]")].map(e => e.getAttribute("data-params-entry"))).toEqual(["--verbose", "--model opus"]);
    expect(box("--model opus").checked).toBe(true);
    expect(box("--verbose").checked).toBe(false);
    expect(row("--verbose")!.querySelector("[data-params-remove]")).not.toBeNull();
    expect(row("--model opus")!.querySelector("[data-params-remove]")).toBeNull();
    expect(row("--model opus")!.querySelector("label")!.getAttribute("title")).toContain(fmt("tab.params.popover.held"));
    expect($("[role=dialog]")!.getAttribute("aria-label")).toBe(fmt("tab.params.popover.title"));
    expect(document.activeElement).toBe($("[data-params-input]"));
  });

  it("shows the empty text without entries", async () => {
    await render(props());
    expect(document.body.textContent).toContain(fmt("tab.params.popover.empty"));
  });

  it("typing and Enter adds a ticked row; invalid text shows the error and adds nothing", async () => {
    await render(props());
    await type("  --model opus ");
    expect(box("--model opus").checked).toBe(true);
    expect($<HTMLInputElement>("[data-params-input]")!.value).toBe("");
    await type("--a\tb");
    expect($("[data-params-input-error]")!.textContent).toBe(fmt("tab.params.invalid.control"));
    expect(document.body.querySelectorAll("[data-params-entry]")).toHaveLength(1);
    await type("-".repeat(201));
    expect($("[data-params-input-error]")!.textContent).toBe(fmt("tab.params.invalid.tooLong"));
  });

  it("refuses a 17th ticked entry", async () => {
    const offered = Array.from({ length: 17 }, (_, i) => `--p${i}`);
    await render(props({ spec: offered.slice(0, 16), offered }));
    await click(box("--p16"));
    expect(box("--p16").checked).toBe(false);
    expect($("[data-params-input-error]")!.textContent).toBe(fmt("tab.params.invalid.tooMany"));
  });

  it("Apply is disabled until the ticked set differs, and again after unticking back", async () => {
    await render(props({ spec: ["--a"], offered: ["--a", "--b"] }));
    expect(apply().disabled).toBe(true);
    expect(apply().title).toBe(fmt("tab.params.popover.noChanges"));
    await click(box("--b"));
    expect(apply().disabled).toBe(false);
    await click(box("--b"));
    expect(apply().disabled).toBe(true);
  });

  it("labels Apply normal, interrupting while working, and applying", async () => {
    const p = props({ spec: [], offered: ["--a"] });
    await render(p);
    expect(apply().textContent).toBe(fmt("tab.params.popover.apply", { agent: "Claude Code" }));
    await render({ ...p, working: true });
    expect(apply().textContent).toBe(fmt("tab.params.popover.applyInterrupts"));
    await render({ ...p, applying: true });
    expect(apply().textContent).toBe(fmt("tab.params.popover.applying", { agent: "Claude Code" }));
    expect(apply().disabled).toBe(true);
    expect($<HTMLInputElement>("[data-params-input]")!.disabled).toBe(true);
  });

  it("onApply receives the list (kept entries in spec order first) and the typed entries", async () => {
    const p = await render(props({ spec: ["--b", "--a"], offered: ["--a", "--b", "--c"] }));
    await click(box("--c"));
    await type("--new");
    await click(apply());
    expect(p.onApply).toHaveBeenCalledWith(["--b", "--a", "--c", "--new"], ["--new"]);
  });

  it("a refusal marks the named row; an unnamed one and other failures show at the popover; it stays", async () => {
    const p = props({ spec: [], offered: ["--resume x"] });
    await render({ ...p, error: { kind: "refused", entry: "--resume x", text: "managed text" } });
    expect(row("--resume x")!.classList.contains("refused")).toBe(true);
    expect(row("--resume x")!.querySelector("[data-params-error]")!.textContent).toBe(fmt("tab.params.refused", { agent: "Claude Code", error: "managed text" }));
    await render({ ...p, error: { kind: "refused", entry: null, text: "secret text" } });
    expect(document.body.querySelector(".refused")).toBeNull();
    expect($("[data-params-error]")!.textContent).toBe(fmt("tab.params.refused", { agent: "Claude Code", error: "secret text" }));
    await render({ ...p, error: { kind: "failed", text: "a relaunch is already running" } });
    expect($("[data-params-error]")!.textContent).toBe(fmt("tab.params.failed", { error: "a relaunch is already running" }));
    await render({ ...p, error: { kind: "unknown" } });
    expect($("[data-params-error]")!.textContent).toBe(fmt("tab.params.unknownOutcome"));
    expect($("[data-params-popover]")).not.toBeNull();
    expect(p.onClose).not.toHaveBeenCalled();
  });

  it("Escape, the backdrop and Cancel close, but not while applying", async () => {
    const p = await render(props({ applying: true }));
    await act(async () => { window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })); });
    await click($(".file-ctx-backdrop")!);
    await click($("[data-params-cancel]")!);
    expect(p.onClose).not.toHaveBeenCalled();
    await render({ ...p, applying: false });
    await act(async () => { window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })); });
    await click($(".file-ctx-backdrop")!);
    await click($("[data-params-cancel]")!);
    expect(p.onClose).toHaveBeenCalledTimes(3);
  });

  it("X calls onRemove with the entry", async () => {
    const p = await render(props({ offered: ["--old"] }));
    await click(row("--old")!.querySelector("[data-params-remove]")!);
    expect(p.onRemove).toHaveBeenCalledWith("--old");
  });

  it("blocked disables Apply and shows the reason", async () => {
    await render(props({ offered: ["--a"], blocked: "Dev is not connected." }));
    await click(box("--a"));
    expect(apply().disabled).toBe(true);
    expect($("[data-params-blocked]")!.textContent).toBe("Dev is not connected.");
  });

  it("follows a spec change while untouched; touched keeps the ticks and says it changed elsewhere", async () => {
    const p = props({ spec: ["--a"], offered: ["--a", "--b", "--c"] });
    await render(p);
    await render({ ...p, spec: ["--b"] });
    expect(box("--a").checked).toBe(false);
    expect(box("--b").checked).toBe(true);
    expect($("[data-params-changed]")).toBeNull();
    await click(box("--c"));
    await render({ ...p, spec: ["--a"] });
    expect(box("--b").checked).toBe(true);
    expect(box("--c").checked).toBe(true);
    expect($("[data-params-changed]")!.textContent).toBe(fmt("tab.params.popover.changedElsewhere"));
  });

  it("a refusal whose row left the rows falls back to the popover level (never vanishes)", async () => {
    const p = props({ spec: [], offered: ["--x"] });
    await render({ ...p, error: { kind: "refused", entry: "--x", text: "why" } });
    expect(row("--x")!.classList.contains("refused")).toBe(true);
    await render({ ...p, offered: [], error: { kind: "refused", entry: "--x", text: "why" } });
    expect(row("--x")).toBeNull();
    expect($("[data-params-error]")!.textContent).toBe(fmt("tab.params.refused", { agent: "Claude Code", error: "why" }));
  });

  it("announces refusals and the unknown outcome in a live region", async () => {
    const p = props({ offered: ["--x"] });
    await render({ ...p, error: { kind: "refused", entry: "--x", text: "why" } });
    const live = $("[data-params-live]")!;
    expect(live.getAttribute("aria-live")).toBe("assertive");
    expect(live.textContent).toBe(fmt("tab.params.refused", { agent: "Claude Code", error: "why" }));
    await render({ ...p, error: { kind: "unknown" } });
    expect($("[data-params-live]")!.textContent).toBe(fmt("tab.params.unknownOutcome"));
  });

  it("keeps keyboard focus inside: Tab and Shift+Tab wrap, the app behind is inert, Escape closes and focus returns", async () => {
    const opener = document.createElement("button");
    opener.setAttribute("data-opener", "");
    document.body.prepend(opener);
    opener.focus();
    function Host() {
      const [open, setOpen] = useState(true);
      return open ? <StartupParametersPopover {...props({ offered: ["--a"], onClose: () => setOpen(false) })} /> : null;
    }
    await act(async () => { root.render(<Host />); });
    const dialog = $("[data-params-popover]")!;
    expect(document.activeElement).toBe($("[data-params-input]"));
    expect(container.hasAttribute("inert")).toBe(true);
    expect(opener.hasAttribute("inert")).toBe(true);
    const list = Array.from(dialog.querySelectorAll<HTMLElement>("button:not([disabled]), input:not([disabled])"));
    const first = list[0], last = list[list.length - 1];
    last.focus();
    await act(async () => { last.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true })); });
    expect(document.activeElement).toBe(first);
    await act(async () => { first.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true })); });
    expect(document.activeElement).toBe(last);
    const input = $<HTMLInputElement>("[data-params-input]")!;
    input.focus();
    await act(async () => { input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
    expect($("[data-params-popover]")).toBeNull();
    expect(container.hasAttribute("inert")).toBe(false);
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });

  it("keeps a ticked entry that another Tab removed from the offered list (B11)", async () => {
    const p = props({ offered: ["--a"] });
    await render(p);
    await click(box("--a"));
    await render({ ...p, offered: [] });
    expect(box("--a").checked).toBe(true);
    expect(apply().disabled).toBe(false);
  });
});
