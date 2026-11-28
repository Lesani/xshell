import type { Tab } from "../types";

// The Tab bar's order as the user left it, by Tab id. Daemon Tabs are rebuilt at every start
// from each Host's `terminals` list, which knows nothing of this Desktop's Tab bar, so the
// order is saved here. It is this Desktop's view only: no Daemon or Mobile sees it.
export const TAB_ORDER_SETTING = "tab_order";

// Ids of Tabs that are not shown now keep their place (a Host that connects later brings
// them back). They are never listed again once closed, so only the newest are kept.
const MAX_ABSENT = 500;

export function decodeTabOrder(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return [...new Set(value.filter((id): id is string => typeof id === "string" && id.length > 0))];
}

// Moves the Tabs that just arrived (`wasShown` lacks them) to their remembered place. Tabs
// already shown never move: their order is the user's current one. An arriving Tab goes
// right after its nearest remembered predecessor that is shown, else before its nearest
// successor; with no remembered Tab shown it leads, so unknown Tabs end up last. Returns
// `tabs` itself when nothing moves.
export function placeTabs(tabs: Tab[], order: readonly string[], wasShown: ReadonlySet<string>): Tab[] {
  const rank = new Map(order.map((id, i) => [id, i]));
  const arriving = tabs.filter(t => !wasShown.has(t.id) && rank.has(t.id)).sort((a, b) => rank.get(a.id)! - rank.get(b.id)!);
  if (arriving.length === 0) return tabs;
  const moving = new Set(arriving.map(t => t.id));
  const out = tabs.filter(t => !moving.has(t.id));
  for (const tab of arriving) {
    const r = rank.get(tab.id)!;
    let before = -1, beforeRank = -1, after = -1, afterRank = Infinity;
    out.forEach((t, i) => {
      const x = rank.get(t.id);
      if (x === undefined) return;
      if (x < r && x > beforeRank) { beforeRank = x; before = i; }
      if (x > r && x < afterRank) { afterRank = x; after = i; }
    });
    out.splice(before >= 0 ? before + 1 : after >= 0 ? after : 0, 0, tab);
  }
  return out.every((t, i) => t === tabs[i]) ? tabs : out;
}

// The order to remember: the shown Tabs as they are, and each remembered Tab that is not
// shown right after the Tab it followed. Returns `order` itself when nothing changes.
export function rememberTabOrder(tabs: readonly Tab[], order: readonly string[]): readonly string[] {
  const shown = new Set(tabs.map(t => t.id));
  let absent = order.filter(id => !shown.has(id));
  if (absent.length > MAX_ABSENT) absent = absent.slice(absent.length - MAX_ABSENT);
  const kept = new Set(absent);
  // Each absent id follows its nearest predecessor in the old order that is still listed.
  const followers = new Map<string | null, string[]>();
  let anchor: string | null = null;
  for (const id of order) {
    if (shown.has(id)) anchor = id;
    else if (kept.has(id)) followers.set(anchor, [...(followers.get(anchor) ?? []), id]);
  }
  const next = [...(followers.get(null) ?? [])];
  for (const tab of tabs) next.push(tab.id, ...(followers.get(tab.id) ?? []));
  return next.length === order.length && next.every((id, i) => id === order[i]) ? order : next;
}
