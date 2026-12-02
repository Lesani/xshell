import { describe, expect, it } from "vitest";
import { Terminal } from "@xterm/xterm";
import { trackUserInput } from "./emulatorReplies";

const parsed = (term: Terminal, data: string) => new Promise<void>(r => term.write(data, r));

describe("trackUserInput", () => {
  it("tells the emulator's own answers from the person's input", async () => {
    const term = new Terminal({ allowProposedApi: true });
    const tracker = trackUserInput(term);
    const seen: [string, boolean][] = [];
    term.onData(d => seen.push([d, tracker.consume()]));
    // The program asks for the cursor position and the device attributes: xterm answers.
    await parsed(term, "\x1b[6n\x1b[c");
    term.input("x");
    await parsed(term, "\x1b[6n");
    expect(seen).toEqual([
      ["\x1b[1;1R", false],
      ["\x1b[?1;2c", false],
      ["x", true],
      ["\x1b[1;1R", false],
    ]);
    tracker.dispose();
    term.dispose();
  });
});
