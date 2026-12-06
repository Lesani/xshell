// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
import { invoke } from "@tauri-apps/api/core";
import { useReleaseChannel } from "./releaseChannel";
import { fmt } from "./strings";

// The Settings → About row is `SettingRow` + this hook; the select and its error are rendered
// here the same way so the hook's contract (read, set, revert, hidden) is exercised end to end.
function Row() {
  const { channel, busy, error, set } = useReleaseChannel();
  if (!channel) return null;
  return <div>
    <select data-release-channel value={channel} disabled={busy} onChange={e => void set(e.target.value as "stable" | "dev")}>
      <option value="stable">{fmt("update.channel.stable")}</option>
      <option value="dev">{fmt("update.channel.dev")}</option>
    </select>
    {error && <div className="host-row-error" role="alert">{error}</div>}
  </div>;
}

let container: HTMLDivElement, root: Root;
const select = () => container.querySelector<HTMLSelectElement>("[data-release-channel]");
const flush = () => act(async () => { await new Promise(r => setTimeout(r, 0)); });
async function choose(value: string) {
  await act(async () => {
    const el = select()!;
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!.call(el, value);
    el.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await flush();
}
async function mount(handler: (cmd: string, args?: unknown) => unknown) {
  vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => handler(cmd, args) as never);
  await act(async () => { root.render(<Row />); });
  await flush();
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.mocked(invoke).mockReset();
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(() => { act(() => root.unmount()); container.remove(); vi.unstubAllGlobals(); });

describe("Release channel selector", () => {
  it("reads the stored channel and offers Stable and Dev", async () => {
    await mount(cmd => cmd === "hosts_release_channel" ? "dev" : undefined);
    expect(select()!.value).toBe("dev");
    expect([...select()!.options].map(o => o.textContent)).toEqual(["Stable", "Dev"]);
  });

  it("sets the channel through the backend", async () => {
    const calls: unknown[] = [];
    await mount((cmd, args) => { if (cmd === "hosts_release_channel") return "stable"; calls.push([cmd, args]); });
    await choose("dev");
    expect(calls).toEqual([["hosts_set_release_channel", { channel: "dev" }]]);
    expect(select()!.value).toBe("dev");
    expect(container.querySelector("[role=alert]")).toBeNull();
  });

  it("returns to the stored value and shows the error when the backend refuses", async () => {
    await mount(cmd => { if (cmd === "hosts_release_channel") return "stable"; throw "unknown release channel"; });
    await choose("dev");
    expect(select()!.value).toBe("stable");
    expect(container.querySelector("[role=alert]")?.textContent).toBe("unknown release channel");
    expect(select()!.disabled).toBe(false);
  });

  it("is hidden when the backend has no such command", async () => {
    await mount(() => { throw "unknown command hosts_release_channel"; });
    expect(select()).toBeNull();
  });

  it("is hidden for an answer that is no channel", async () => {
    await mount(() => "nightly");
    expect(select()).toBeNull();
  });
});
