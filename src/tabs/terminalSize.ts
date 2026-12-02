// A Daemon Terminal's size follows the connection that last typed into it or sized its view
// (`xshelld` SizeArbiter). This Desktop learns the PTY's real size from the Daemon
// (`term.size.desktop`, #128) and decides per Tab:
//   - "own": render at its own fit size (it holds the size, or the size is unknown);
//   - "follow": another connection holds a different size, so render the Terminal at the PTY's
//     cols/rows, scaled down to fit the pane, centred with empty bands, without reflowing it.
// A claim (#127: a click into the Tab, focusing the window with the Tab visible, switching to
// the Tab, typing, or this Tab's own size changing) sends one `term.resize` with the own fit
// size, even when unchanged, so the Daemon gives this Desktop the size.

export interface Size { cols: number; rows: number }
export interface Box { width: number; height: number }

export const sameSize = (a: Size | null | undefined, b: Size | null | undefined): boolean =>
  !!a && !!b && a.cols === b.cols && a.rows === b.rows;

/** How long a claim keeps the own layout while the Daemon's confirming `term.size` is on its
 *  way: covers the 150 ms resize debounce plus a round trip over the Relay. */
export const CLAIM_SETTLE_MS = 1500;

export type SizeMode = { kind: "own" } | { kind: "follow"; size: Size };

/** The size state of one Tab, kept apart from xterm so it can be tested.
 *
 *  Two things are kept apart (review of #128). The PTY size the Daemon reported is the grid
 *  the parser must use for the output after it: it applies at once, also while the Tab is
 *  hidden and while a claim of this Tab is on its way. A claim is only intent: it keeps a
 *  second claim of the same size from going out and keeps the bands from flashing while the
 *  Daemon's confirmation travels; it never changes the grid. */
export class SizeFollower {
  private pty: Size | null = null;
  private pending: { size: Size; until: number } | null = null;
  constructor(private readonly settleMs = CLAIM_SETTLE_MS) {}

  /** The PTY size the Daemon reported (attach or `term.size`), in output order. */
  notice(size: Size) {
    this.pty = { cols: size.cols, rows: size.rows };
    if (this.pending && sameSize(this.pending.size, size)) this.pending = null;
  }

  /** The size is unknown again (a new link or attach, possibly to a Daemon without sizes). */
  forget() {
    this.pty = null;
    this.pending = null;
  }

  /** This Tab sent a `term.resize` with `size`. */
  claimed(size: Size, now: number) {
    this.pending = { size: { cols: size.cols, rows: size.rows }, until: now + this.settleMs };
  }

  /** When the claim in flight stops counting (to look again then), or null. */
  settlesAt(now: number): number | null {
    this.expire(now);
    return this.pending?.until ?? null;
  }

  /** A claim of this Tab is on its way. */
  claiming(now: number): boolean {
    this.expire(now);
    return this.pending !== null;
  }

  /** Whether a claim is worth sending: not when the PTY already has `own` (whoever holds it,
   *  a resize would change nothing) nor while the same claim is in flight. */
  shouldClaim(own: Size, now: number): boolean {
    this.expire(now);
    if (sameSize(this.pty, own)) return false;
    return !(this.pending && sameSize(this.pending.size, own));
  }

  /** The grid xterm parses at: the PTY's when known, else the own fit (null: unknown). */
  grid(own: Size | null): Size | null {
    return this.pty ? { ...this.pty } : own ? { ...own } : null;
  }

  /** How the visible pane shows it: at the own fit, or another size scaled to fit. */
  mode(own: Size): SizeMode {
    if (!this.pty || sameSize(this.pty, own)) return { kind: "own" };
    return { kind: "follow", size: { ...this.pty } };
  }

  /** The last PTY size the Daemon reported. */
  known(): Size | null { return this.pty ? { ...this.pty } : null; }

  private expire(now: number) {
    if (this.pending && now >= this.pending.until) this.pending = null;
  }
}

/** The grid that fits `pane` with cells of `cell` (what xterm's FitAddon computes). */
export function fitGrid(pane: Box, cell: Box, scrollbar: number): Size | null {
  if (!(cell.width > 0 && cell.height > 0) || !(pane.width > 0 && pane.height > 0)) return null;
  return {
    cols: Math.max(2, Math.floor((pane.width - scrollbar) / cell.width)),
    rows: Math.max(1, Math.floor(pane.height / cell.height)),
  };
}

/** Smallest font size a followed Terminal is drawn at. */
export const MIN_FOLLOW_FONT = 3;

/** The font size that draws `size` inside `pane`, from the cell at the own font size (cells
 *  scale with the font). Never larger than the own font: a smaller grid is not magnified. */
export function followFontSize(size: Size, pane: Box, ownCell: Box, ownFont: number, scrollbar: number): number {
  const w = (pane.width - scrollbar) / (size.cols * ownCell.width);
  const h = pane.height / (size.rows * ownCell.height);
  const scale = Math.min(1, w, h);
  if (!Number.isFinite(scale) || scale <= 0) return MIN_FOLLOW_FONT;
  return Math.max(MIN_FOLLOW_FONT, Math.floor(ownFont * scale * 4) / 4);
}

/** Where the drawn grid (`drawn`, the xterm element's size) sits in `pane`: centred, so the
 *  rest of the pane forms equal bands left and right or above and below. A grid that still
 *  does not fit at the smallest font starts at the edge on that axis, and the pane scrolls
 *  (`scrollX`/`scrollY`): never cropped. */
export function letterbox(drawn: Box, pane: Box): { x: number; y: number; scrollX: boolean; scrollY: boolean } {
  return {
    x: Math.max(0, Math.floor((pane.width - drawn.width) / 2)),
    y: Math.max(0, Math.floor((pane.height - drawn.height) / 2)),
    scrollX: drawn.width > pane.width,
    scrollY: drawn.height > pane.height,
  };
}
