// Compare a fresh xterm.js on attach with one that observed the entire stream.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import xterm from '@xterm/xterm';

const [, , probe, capture] = process.argv;
const pi = Buffer.from('\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h\x1b[?25l\x1b[?2004h');
const draw = '\x1b[?2026h\x1b[1;1H\x1b[2K' + 'x'.repeat(89) + '\x1b[?2026l';
const long = Buffer.concat([pi, Buffer.from(draw.repeat(20000) + '\x1b[H\x1b[2Klatest\x1b[21;1H')]);
assert(long.length > 2 * 1024 * 1024);

async function view(data, live, inspect) {
  const term = new xterm.Terminal({ cols: 90, rows: 24, scrollback: 10000, allowProposedApi: true });
  try {
    for (const part of [data, live]) {
      if (part.length) await new Promise(resolve => term.write(part, resolve));
    }
    // A matching tracking mode alone is insufficient: Pi needs SGR bytes.
    // Use xterm's mouse service here only, not in application code.
    let wheel = '';
    term.onData(data => { wheel += data; });
    term._core.coreMouseService.triggerMouseEvent({ col: 4, row: 2, x: 32, y: 32, button: 4, action: 0 });
    const b = term.buffer.active;
    return {
      type: b.type, modes: term.modes, wheel, cursor: [b.cursorX, b.cursorY],
      lines: Array.from({ length: b.length }, (_, i) => b.getLine(i).translateToString(true)),
      details: inspect?.(b),
    };
  } finally { term.dispose(); }
}

async function check(label, input, live = '', inspect) {
  const snapshot = execFileSync(probe, { input });
  const expected = await view(input, live, inspect);
  const actual = await view(snapshot, live, inspect);
  if (label === 'long Pi session') assert.equal(expected.wheel, '\x1b[<64;5;3M');
  assert.deepEqual(actual, expected, label);
  console.log(`${label}: ${input.length} -> ${snapshot.length} bytes, ${actual.type}, mouse=${actual.modes.mouseTrackingMode}`);
  return actual;
}

function cellStyle(cell) {
  return { text: cell.getChars(), rgb: cell.isFgRGB(), fg: cell.getFgColor(), bold: !!cell.isBold() };
}

// The last cell is printed in DEC Special Graphics. The SGR change should
// leave the wrap pending, and affect the next cell, not the margin cell.
const edge = Buffer.from('a'.repeat(89) + '\x1b(0\x1b[38;2;12;34;56mq\x1b[1;38;2;78;90;123m');
const wrapped = await check('pending wrap at right margin', edge, 'q', b => ({
  isWrapped: b.getLine(1).isWrapped,
  edge: cellStyle(b.getLine(0).getCell(89)),
  live: cellStyle(b.getLine(1).getCell(0)),
}));
assert.deepEqual(wrapped.cursor, [1, 1]);
assert.deepEqual(wrapped.details, {
  isWrapped: true,
  edge: { text: '─', rgb: true, fg: 0x0c2238, bold: false },
  live: { text: '─', rgb: true, fg: 0x4e5a7b, bold: true },
});

await check('long Pi session', long);
await check('split CSI', Buffer.concat([long, Buffer.from('\x1b[?1003')]), 'l');
await check('split UTF-8', Buffer.from([0x61, 0xc3]), Buffer.from([0xa4]));
await check('shell history', Buffer.from(Array.from({ length: 60 }, (_, i) => `row ${i}\r\n`).join('')));
if (capture) {
  const bytes = readFileSync(capture);
  const start = bytes.indexOf('\x1b[?2026h');
  assert(start > 0, 'expected a Pi startup followed by a synchronized redraw');
  const redraw = bytes.subarray(start);
  await check('local Pi capture', bytes);
  // Repeat only rendering, never the one-off mouse setup.
  await check('long local Pi capture', Buffer.concat([bytes, ...Array(Math.ceil(2300000 / redraw.length)).fill(redraw)]));
}
await check('return to shell', Buffer.from('before Pi\r\n$ \x1b[?1049h\x1b[Hfullscreen'), '\x1b[?1049lafter');
