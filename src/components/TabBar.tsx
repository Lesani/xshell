import { flattenEntries, projectDrop, projectDropGap, type TabBarEntry } from "../tabs/projectOrder";
import type { ReorderDrop } from "../hooks/useDragReorder";
import { projectIconContrast, isProjectIconText } from "../projectIconContrast";
import { tabName } from "../tabs/tabName";
import { CustomTitleController, customTitleUnavailable, captureCustomTitleTarget, customTitleTargetMatches, type CustomTitleTarget, type SaveInProcessTitle } from "../tabs/customTitle";
import { TabNameMenu } from "./TabNameMenu";
import { RenameTabDialog } from "./RenameTabDialog";
import { useState, useEffect, useRef, useLayoutEffect, useCallback, useSyncExternalStore } from "react";
import { loadProjectSessions } from "../hosts/projectSessions";
import { lookupProjectValue, keyOf, keyOfTab, lookupKey, sessionKeyOf, type ProjectKey } from "../hosts/projectKey";
import { X, Minus, Square, X as XIcon, Plus, ChevronDown, ChevronLeft, ChevronRight, Terminal as TerminalIcon, Command, Settings, Bot } from "lucide-react";
import { accessMarks } from "../rights/model";
import { isTopModal } from "./useModal";
import { AccessIcons, accessLines, accessSummary } from "./AccessMarks";
import { fmt as accessFmt } from "../rights/strings";
import { ShellIcon } from "./ShellIcon";
import { AGENT_IDS, AGENTS, AgentIcon, type AgentId } from "../agents";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { timeAgo, processSessions } from "../utils";
import type { ProjectInfo, ProjectSettings, SessionInfo, Tab } from "../types";
import { getAvailableShells, shellsForPlatform } from "../shells";
import { registry, resolveHostAlias } from "../hosts/registry";
import { useHostsSnapshot } from "../hosts/useHosts";
import { fmt } from "../hosts/strings";
import { agentStatusOf, agentStatusTooltip } from "../tabs/agentStatus";
import { daemonHost } from "../hosts/localHost";
import { localAgentStatus, useLocalAgentStatuses } from "../tabs/localAgentStatus";
import { attentionKey, attentionRing, ringRemoveAsks, type CompletionSeen } from "../tabs/attention";
import { collectLeafIds } from "../layout";
import { Layers } from "lucide-react";
import { useDragReorder } from "../hooks/useDragReorder";
import { QuickActionsDialog } from "./QuickActionsDialog";
import { ClaudeChatIcon } from "./ClaudeChatIcon";
import { useProjectImage } from "../hooks/useProjectImage";
import { useWorkingRingClock } from "../tabs/useWorkingRingClock";

function tabInitials(name: string): string {
  const parts = name.replace(/[^a-zA-Z0-9\s\-_.]/g, "").split(/[\s\-_.]+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return name.slice(0, 2).toUpperCase();
}

// The icon remains stationary; attention is drawn outside its clipped artwork.
function TabProjectIcon({ iconValue, color, name }: { iconValue?: string; color?: string; name: string }) {
  const imgSrc = useProjectImage(iconValue);
  if (imgSrc) return <div className="tab-project-icon"><img src={imgSrc} className="tab-project-img" alt="" /></div>;
  return <div className="tab-project-icon" style={{ background: color, color: isProjectIconText(iconValue) ? projectIconContrast(color) : undefined }}>{iconValue || tabInitials(name)}</div>;
}

// Tab bar shows tabs and groups interleaved. A group is one "entry" representing
// its bundled tabs; the individual tabs inside it don't appear standalone.
export type { TabBarEntry } from "../tabs/projectOrder";

interface TabBarProps {
  onDialogOpenChange?: (open: boolean) => void;
  // Shows a Terminal's Agent access panel: a click on the Tab's Agent access marks or its request ring.
  onOpenAccess?: (tabId: string) => void;
  completionSeen?: CompletionSeen;
  viewingIds?: ReadonlySet<string>;
  onSaveInProcessTitle?: SaveInProcessTitle;
  tabs: Tab[];
  entries: TabBarEntry[];
  groupTabsByProject?: boolean;
  closingTabIds: Set<string>;
  activeTabId: string;
  selectedProject: ProjectInfo | null;
  hoveredProjectKey: ProjectKey | null;
  linkedProjectKey: ProjectKey | null;
  activeTabProject: ProjectInfo | null;
  openSessionIds: Set<string>; // session keys (host-qualified for remote sessions)
  projectIcons: Record<string, ProjectSettings>;
  pinnedProjects: ProjectInfo[];
  sidebarCollapsed: boolean;
  defaultShell: string;
  updateAvailable: boolean;
  onExpandSidebar: () => void;
  onSelectTab: (id: string) => void;
  onCloseTab: (id: string) => void;
  onReorderTabs: (tabs: Tab[]) => void;
  onNewChat: (project: ProjectInfo, agent?: AgentId) => void;
  onNewChatInActive: (agent?: AgentId) => void;
  installedAgents: Record<AgentId, boolean>;
  onNewShellInContext: () => void;
  onOpenSession: (session: SessionInfo, project: ProjectInfo) => void;
  onNewShell: (project: ProjectInfo | null, shellId: string, shellName: string) => void;
  onRenameGroup: (groupId: string, name: string) => void;
  onGoHome: () => void;
  onOpenSettings: () => void;
  onToggleSidebar: () => void;
}

export function RecentSessionsDropdown({ project, displayName, openSessionIds, anchorRect, anchorEl, installedAgents, onPick, onPickShell, onNewChat, onClose }: { project: ProjectInfo | null; displayName: string; openSessionIds: Set<string>; anchorRect: DOMRect; anchorEl: HTMLElement; installedAgents: Record<AgentId, boolean>; onPick: (s: SessionInfo) => void; onPickShell: (shellId: string, shellName: string) => void; onNewChat: (agent?: AgentId) => void; onClose: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  const [sessions, setSessions] = useState<SessionInfo[] | null>(null);

  // Fetch fresh sessions on open (only when a project is in context)
  useEffect(() => {
    if (!project?.path) { setSessions([]); return; }
    let alive = true;
    loadProjectSessions(project)
      .then(result => { if (alive) setSessions(result.sessions); })
      .catch(() => { if (alive) setSessions([]); });
    return () => { alive = false; };
  }, [project?.encoded_name, project?.path, project?.host]);

  // Close on click outside (ignore clicks on the anchor so toggling works)
  useEffect(() => {
    const handle = (e: PointerEvent) => {
      const target = e.target as Node;
      if (ref.current?.contains(target)) return;
      if (anchorEl.contains(target)) return;
      onClose();
    };
    const handleKey = (e: KeyboardEvent) => { if (e.key === "Escape") onClose(); };
    document.addEventListener("pointerdown", handle, true);
    document.addEventListener("keydown", handleKey);
    return () => { document.removeEventListener("pointerdown", handle, true); document.removeEventListener("keydown", handleKey); };
  }, [onClose, anchorEl]);

  // Filter out sessions that are already open in tabs
  const filtered = (sessions || []).filter(s => !openSessionIds.has(sessionKeyOf(s)));
  const sorted = processSessions(filtered).slice(0, 5);

  // Prefer opening rightward from the anchor (readable when anchor is far left).
  // Fall back to leftward anchoring only if the dropdown would overflow the viewport.
  const dropdownWidth = Math.min(280, window.innerWidth * 0.92); // matches .tab-dropdown min-width
  const top = anchorRect.bottom + 4;
  const canOpenRight = anchorRect.left + dropdownWidth + 4 <= window.innerWidth;
  const maxLeft = Math.max(4, window.innerWidth - dropdownWidth - 4);
  const positionStyle: React.CSSProperties = {
    top, maxHeight: Math.max(80, window.innerHeight - top - 8),
    ...(canOpenRight ? { left: Math.max(4, anchorRect.left) } : { left: Math.min(maxLeft, Math.max(4, anchorRect.right - dropdownWidth)) }),
  };

  // A Remote Host offers its own OS's shells, never the Desktop's. Read on every render: the
  // TabBar that renders this dropdown re-renders on each Host snapshot (`useHostsSnapshot`),
  // so the list follows the OS as it becomes known.
  const shells = project?.host ? shellsForPlatform(registry.getStatus(project.host)?.os ?? "linux") : getAvailableShells();
  // If there's no project, collapsing the shells makes no sense — there's nothing else in the dropdown.
  const [shellsOpen, setShellsOpen] = useState(!project);
  // Zero or one installed harness keeps the generic New chat action (Ask still shows
  // the picker). Multiple harnesses get named shortcuts with explicit selections.
  const agents = AGENT_IDS.filter(id => installedAgents[id]).map(id => AGENTS[id]);
  const [agentsOpen, setAgentsOpen] = useState(true);

  return (
    <div className="tab-dropdown" ref={ref} style={positionStyle}>
      {project && agents.length > 1 ? (
        <>
          <div className={`tab-dropdown-group-header ${agentsOpen ? "open" : ""}`} onClick={() => setAgentsOpen(v => !v)}>
            <ChevronRight size={11} className="tab-dropdown-group-chev" />
            <Bot size={11} />
            <span className="tab-dropdown-group-label">Start new Agent CLI</span>
            <span className="tab-dropdown-group-count">{agents.length}</span>
          </div>
          {agentsOpen && (
            <div className="tab-dropdown-group-body">
              {agents.map(a => (
                <div key={a.id} className="tab-dropdown-item tab-dropdown-item-nested" onClick={() => { onNewChat(a.id); onClose(); }}>
                  <AgentIcon agent={a.id} size={14} className={`tab-dropdown-shell-icon ${a.neutralIcon ? "tab-dropdown-icon-neutral" : ""}`} />
                  <div className="tab-dropdown-item-content">
                    <div className="tab-dropdown-item-title">{a.label} in {displayName}</div>
                  </div>
                </div>
              ))}
            </div>
          )}
          <div className="tab-dropdown-divider" />
        </>
      ) : project && (
        <>
          <div className="tab-dropdown-item" onClick={() => { onNewChat(); onClose(); }}>
            <AgentIcon agent={agents[0]?.id} size={14} className={`tab-dropdown-shell-icon ${agents[0]?.neutralIcon ? "tab-dropdown-icon-neutral" : ""}`} />
            <div className="tab-dropdown-item-content">
              <div className="tab-dropdown-item-title tab-dropdown-title-ui">New chat in {displayName}</div>
            </div>
          </div>
          <div className="tab-dropdown-divider" />
        </>
      )}
      <div className={`tab-dropdown-group-header ${shellsOpen ? "open" : ""}`} onClick={() => setShellsOpen(v => !v)}>
        <ChevronRight size={11} className="tab-dropdown-group-chev" />
        <TerminalIcon size={11} />
        <span className="tab-dropdown-group-label">{project ? "Start new shell" : "Start new shell in ~"}</span>
        <span className="tab-dropdown-group-count">{shells.length}</span>
      </div>
      {shellsOpen && (
        <div className="tab-dropdown-group-body">
          {shells.map(sh => (
            <div key={sh.id} className="tab-dropdown-item tab-dropdown-item-nested" onClick={() => { onPickShell(sh.id, sh.name); onClose(); }}>
              <ShellIcon id={sh.id} size={14} />
              <div className="tab-dropdown-item-content">
                <div className="tab-dropdown-item-title">{sh.name}</div>
              </div>
            </div>
          ))}
        </div>
      )}

      {project && (
        <>
          <div className="tab-dropdown-divider" />
          <div className="tab-dropdown-header">Recent in {displayName}</div>
          {sessions === null && <div className="tab-dropdown-loading"><div className="spinner-small" /></div>}
          {sessions !== null && sorted.length === 0 && <div className="tab-dropdown-empty">{sessions.length === 0 ? "No sessions yet" : "All sessions are already open"}</div>}
          {sorted.map(s => (
            <div key={sessionKeyOf(s)} className="tab-dropdown-item" onClick={() => { onPick(s); onClose(); }}>
              <AgentIcon agent={s.agent} size={13} className={`tab-dropdown-prompt ${AGENTS[s.agent || "claude"].neutralIcon ? "tab-dropdown-icon-neutral" : ""}`} />
              <div className="tab-dropdown-item-content">
                <div className="tab-dropdown-item-title">{s.title}</div>
                <div className="tab-dropdown-item-time">{timeAgo(s.timestamp)}</div>
              </div>
            </div>
          ))}
        </>
      )}
    </div>
  );
}

function TabTooltip({ text, rect }: { text: string; rect: DOMRect }) {
  const ref = useRef<HTMLDivElement>(null);
  const [style, setStyle] = useState<React.CSSProperties>({ top: rect.bottom + 6, left: -9999 });
  useLayoutEffect(() => {
    if (!ref.current) return;
    const w = ref.current.offsetWidth;
    const half = w / 2;
    const preferred = rect.left + rect.width / 2;
    const left = Math.max(half + 4, Math.min(preferred, window.innerWidth - half - 4));
    setStyle({ top: rect.bottom + 6, left });
  }, [rect, text]);
  return <div className="tab-tooltip" ref={ref} style={style}>{text}</div>;
}

export function TabBar({ onOpenAccess, onSaveInProcessTitle, onDialogOpenChange, completionSeen = {}, viewingIds = new Set(), tabs, entries, groupTabsByProject = true, closingTabIds, activeTabId, selectedProject, hoveredProjectKey, linkedProjectKey, activeTabProject, openSessionIds, projectIcons, pinnedProjects, sidebarCollapsed, defaultShell, installedAgents, updateAvailable, onExpandSidebar, onSelectTab, onCloseTab, onReorderTabs, onNewChat, onNewChatInActive, onNewShellInContext, onOpenSession, onNewShell, onRenameGroup, onGoHome, onOpenSettings, onToggleSidebar }: TabBarProps) {
  const appWindow = getCurrentWindow();
  const attentionRoot = useWorkingRingClock();
  const tabsRef = useRef(tabs);
  tabsRef.current = tabs;
  const closingRef = useRef(closingTabIds);
  closingRef.current = closingTabIds;
  const saveLocalRef = useRef(onSaveInProcessTitle);
  saveLocalRef.current = onSaveInProcessTitle;
  const [names] = useState(() => new CustomTitleController(
    () => tabsRef.current.filter(t => !closingRef.current.has(t.id)), registry.getSnapshot, undefined,
    (target, value) => {
      if (!saveLocalRef.current) return Promise.reject(new Error("Local name saving is unavailable"));
      return saveLocalRef.current(target, value);
    }));
  const nameState = useSyncExternalStore(names.subscribe, names.getSnapshot);
  const [nameMenu, setNameMenu] = useState<{ tabId: string; target: CustomTitleTarget | null; anchor: HTMLElement; x: number; y: number } | null>(null);
  const nameTrigger = useRef<HTMLElement | null>(null);
  const closeNameMenu = useCallback(() => setNameMenu(null), []);
  const hostsSnap = useHostsSnapshot();
  // `hostsSnap` re-renders on changes; the name never falls back to the raw Host id.
  const hostNameOf = (h: string) => registry.hostName(h);
  const localAgentStatuses = useLocalAgentStatuses();
  useEffect(() => { names.invalidate(); }, [names, tabs, hostsSnap, closingTabIds]);
  const menuTab = nameMenu ? tabs.find(t => t.id === nameMenu.tabId && (!nameMenu.target || customTitleTargetMatches(nameMenu.target, t, hostsSnap)) && !t.groupId && !closingTabIds.has(t.id)) : undefined;
  useEffect(() => { if (nameMenu && !menuTab) closeNameMenu(); }, [nameMenu, menuTab, closeNameMenu]);
  const dialogTab = nameState.dialog ? tabs.find(t => t.id === nameState.dialog!.target.tabId && !closingTabIds.has(t.id)) : undefined;
  useEffect(() => { if (nameState.dialog && !dialogTab) names.dismiss(); }, [names, nameState.dialog, dialogTab]);
  const openNameDialog = (tab: Tab, clear: boolean) => {
    if (nameMenu) nameTrigger.current = nameMenu.anchor;
    closeNameMenu();
    if (names.open(tab, nameMenu?.target) && clear) void names.submit(null);
  };
  const [dropdown, setDropdown] = useState<{ rect: DOMRect; el: HTMLElement } | null>(null);
  const [tooltip, setTooltip] = useState<{ text: string; rect: DOMRect } | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const dialogOpen = !!nameState.dialog || searchOpen;
  useLayoutEffect(() => { onDialogOpenChange?.(dialogOpen); }, [dialogOpen, onDialogOpenChange]);
  const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.userAgent);
  const shortcutLabel = isMac ? "⌘ K" : "Ctrl K";

  // Global Cmd/Ctrl+K toggles the tab search dialog. Capture-phase + preventDefault so
  // the active terminal (xterm) doesn't also see the keystroke as kill-to-end-of-line.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const mod = isMac ? e.metaKey : e.ctrlKey;
      if (!mod || e.shiftKey || e.altKey) return;
      if (e.key.toLowerCase() !== "k") return;
      e.preventDefault();
      e.stopPropagation();
      // Not while a modal (an Agent access confirmation or picker, …) is open.
      if (nameState.dialog || nameMenu || !isTopModal(null)) return;
      setSearchOpen(v => !v);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [isMac, nameState.dialog, nameMenu]);
  const [renamingGroupId, setRenamingGroupId] = useState<string | null>(null);
  const [renameDraft, setRenameDraft] = useState("");
  const commitRename = () => {
    if (renamingGroupId) {
      const trimmed = renameDraft.trim();
      if (trimmed) onRenameGroup(renamingGroupId, trimmed);
    }
    setRenamingGroupId(null);
  };
  const scrollRef = useRef<HTMLDivElement>(null);
  const [overflow, setOverflow] = useState({ left: false, right: false });

  // Reorder tabs/groups within the bar. We reorder at the entry level (treating each
  // group as an atomic slot), then expand back to a flat `tabs` array so the existing
  // entry-derivation in App.tsx reproduces the new order.
  const handleEntryReorder = useCallback((newEntries: TabBarEntry[], drop: ReorderDrop) => {
    const next = flattenEntries(groupTabsByProject ? projectDrop(entries, tabs, drop) : newEntries, tabs);
    if (next.length === tabs.length) onReorderTabs(next);
  }, [tabs, entries, groupTabsByProject, onReorderTabs]);

  const { dragIdx, overIdx, drop, onPointerDown: onEntryPointerDown } = useDragReorder<TabBarEntry>({
    items: entries,
    itemKey: entry => entry.id,
    direction: "horizontal",
    itemSelector: ".tab-item[data-idx]",
    onReorder: handleEntryReorder,
  });

  const insertionGap = groupTabsByProject && drop ? projectDropGap(entries, tabs, drop) : overIdx;

  const checkOverflow = () => {
    const el = scrollRef.current;
    if (!el) return;
    const hasOverflow = el.scrollWidth > el.clientWidth + 1;
    setOverflow({
      left: hasOverflow && el.scrollLeft > 2,
      right: hasOverflow && el.scrollLeft < el.scrollWidth - el.clientWidth - 2,
    });
  };

  useLayoutEffect(() => {
    checkOverflow();
    const el = scrollRef.current;
    if (!el) return;
    const ro = new ResizeObserver(checkOverflow);
    ro.observe(el);
    for (const child of Array.from(el.children)) ro.observe(child);
    el.addEventListener("scroll", checkOverflow);
    return () => { ro.disconnect(); el.removeEventListener("scroll", checkOverflow); };
  }, [tabs.length]);

  const scrollBy = (delta: number) => scrollRef.current?.scrollBy({ left: delta, behavior: "smooth" });

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const active = el.querySelector(".tab-item.active") as HTMLElement | null;
    if (active) {
      const elRect = el.getBoundingClientRect();
      const activeRect = active.getBoundingClientRect();
      if (activeRect.left < elRect.left) active.scrollIntoView({ block: "nearest", inline: "start", behavior: "smooth" });
      else if (activeRect.right > elRect.right) active.scrollIntoView({ block: "nearest", inline: "end", behavior: "smooth" });
    }
  }, [activeTabId]);

  const showTooltip = (text: string, el: HTMLElement) => setTooltip({ text, rect: el.getBoundingClientRect() });
  const hideTooltip = () => setTooltip(null);

  return (
    <div className="tab-bar" ref={attentionRoot}>
      <button className="tb-sidebar-toggle" onClick={onToggleSidebar} onMouseEnter={(e) => showTooltip(sidebarCollapsed ? "Show sidebar" : "Hide sidebar", e.currentTarget)} onMouseLeave={hideTooltip} aria-label={sidebarCollapsed ? "Show sidebar" : "Hide sidebar"}>
        {sidebarCollapsed ? <ChevronRight size={14} /> : <ChevronLeft size={14} />}
      </button>
      <div className="tab-bar-scroll-wrapper">
        {overflow.left && (
          <button className="tab-scroll-btn tab-scroll-left" onClick={() => scrollBy(-200)}><ChevronLeft size={12} /></button>
        )}
        <div className="tab-bar-tabs" ref={scrollRef}>
          {entries.map((entry, i) => {
            const isDragging = dragIdx === i;
            const showDropBefore = dragIdx !== null && insertionGap === i && insertionGap !== dragIdx && insertionGap !== dragIdx + 1;
            const showDropAfter = dragIdx !== null && insertionGap === i + 1 && insertionGap !== dragIdx && insertionGap !== dragIdx + 1;
            if (entry.kind === "group") {
              const g = entry.group;
              const leafIds = collectLeafIds(g.layout);
              const leafCount = leafIds.length;
              const isActive = g.id === activeTabId;
              const tooltipText = `${g.name} — ${leafCount} pane${leafCount === 1 ? "" : "s"}`;
              const isRenaming = renamingGroupId === g.id;
              const startRename = () => { setRenamingGroupId(g.id); setRenameDraft(g.name); setTooltip(null); };
              return (
                <div key={g.id} data-idx={i} data-drag-id={g.id} className={`tab-item tab-group-item ${isActive ? "active" : ""} ${isDragging ? "tab-dragging" : ""}`} onPointerDown={(e) => onEntryPointerDown(e, i)} onClick={() => { if (!isRenaming) onSelectTab(g.id); }} onDoubleClick={startRename} onContextMenu={(e) => { e.preventDefault(); startRename(); }} onMouseEnter={(e) => { if (!isRenaming) setTooltip({ text: tooltipText, rect: e.currentTarget.getBoundingClientRect() }); }} onMouseLeave={() => setTooltip(null)}>
                  {showDropBefore && <div className="tab-drop-line tab-drop-line-before" />}
                  <Layers size={13} className="tab-group-icon" />
                  <div className="tab-item-text">
                    {isRenaming ? (
                      <input autoFocus className="tab-group-rename-input" value={renameDraft} onChange={(e) => setRenameDraft(e.target.value)} onBlur={commitRename} onKeyDown={(e) => { if (e.key === "Enter") commitRename(); else if (e.key === "Escape") setRenamingGroupId(null); }} onClick={(e) => e.stopPropagation()} />
                    ) : (
                      <span className="tab-item-title truncate">{g.name}</span>
                    )}
                    <span className="tab-item-project">{leafCount} panes</span>
                  </div>
                  <div className="tab-item-close" onClick={(e) => { e.stopPropagation(); onCloseTab(g.id); }}>
                    <X size={11} />
                  </div>
                  {showDropAfter && <div className="tab-drop-line tab-drop-line-after" />}
                </div>
              );
            }
            const tab = entry.tab;
            const tabKey = keyOfTab(tab);
            const isClosing = closingTabIds.has(tab.id);
            const projectSettings = tabKey ? lookupProjectValue(projectIcons, tabKey) : undefined;
            const customName = projectSettings?.customName;
            const projectDisplayName = customName || tab.projectName || "";
            const isRawShell = tab.shellMode === "raw";
            const { primary: displayTitle, secondary: displaySubtitle, tooltip: baseTooltip } = tabName(tab, projectDisplayName);
            const hostTooltip = tab.host ? `${baseTooltip} · ${fmt("tab.tooltip.onHost", { host: hostNameOf(tab.host) })}` : baseTooltip;
            const permsTooltip = tab.skipPermissions ? `${hostTooltip} · ${fmt("tab.skipPerms.tabTooltip")}` : hostTooltip;
            const liveHost = daemonHost(tab);
            const agentStatus = agentStatusOf(tab, {
              live: liveHost ? hostsSnap.live[resolveHostAlias(hostsSnap, liveHost)] : undefined,
              status: liveHost ? hostsSnap.status[resolveHostAlias(hostsSnap, liveHost)] : undefined,
              local: localAgentStatuses,
            });
            const info = liveHost ? hostsSnap.live[resolveHostAlias(hostsSnap, liveHost)]?.find(i => i.terminal === tab.terminal) : undefined;
            const observed = liveHost ? info?.completionAttention?.completionId : localAgentStatus.completionOf(tab.id);
            const marks = accessMarks(info?.rights);
            const ring = attentionRing(agentStatus, info, completionSeen[attentionKey(tab)], observed, viewingIds.has(tab.id), isClosing, marks.asks);
            const statusHost = tab.host ? hostNameOf(tab.host) : liveHost ? fmt("picker.group.local") : "";
            const tooltipText = [agentStatus ? `${permsTooltip}\n${agentStatusTooltip(agentStatus, statusHost)}` : permsTooltip, ...accessLines(marks), ...(ringRemoveAsks(info?.rights) ? [accessFmt("tabs.attention.ringRemove")] : [])].join("\n");
            return (
              <div key={tab.id}
                onContextMenu={e => {
                  if (tab.type !== "terminal" || isClosing) return;
                  e.preventDefault(); setTooltip(null);
                  const main = e.currentTarget.querySelector<HTMLElement>(".tab-item-main") ?? e.currentTarget;
                  setNameMenu({ tabId: tab.id, target: captureCustomTitleTarget(tab, registry.getSnapshot()), anchor: main, x: e.clientX, y: e.clientY });
                }} data-idx={i} data-drag-id={tab.id} className={`tab-item ${tab.id === activeTabId ? "active" : ""} ${isClosing ? "tab-closing" : ""} ${isRawShell ? "tab-raw-shell" : `tab-agent-${tab.agent || "claude"}`} ${tab.skipPermissions ? "tab-skip-perms" : ""} ${isDragging ? "tab-dragging" : ""}`} onPointerDown={(e) => { if (e.button === 0) onEntryPointerDown(e, i); }} onClick={() => { if (!isClosing) onSelectTab(tab.id); }} onMouseEnter={(e) => setTooltip({ text: tooltipText, rect: e.currentTarget.getBoundingClientRect() })} onMouseLeave={() => setTooltip(null)}>
                {showDropBefore && <div className="tab-drop-line tab-drop-line-before" />}
                {/* The ring of a Tab with pending requests and its marks are buttons of their own,
                    beside the Tab's own button (never inside it): they show its Agent access panel. */}
                {(() => {
                  const icon = isRawShell
                    ? <ShellIcon id={tab.shellId} size={14} className="tab-shell-icon" />
                    : projectDisplayName
                      ? <TabProjectIcon iconValue={projectSettings?.icon} color={projectSettings?.color} name={projectDisplayName} />
                      : <div className="tab-dot" />;
                  const cls = `tab-attention-icon${ring ? ` tab-attention-${ring}` : ""}`;
                  return marks.asks > 0 && onOpenAccess && !isClosing
                    ? <button type="button" className={cls} data-access-ring aria-label={accessSummary(marks)}
                      onPointerDown={e => e.stopPropagation()} onClick={e => { e.stopPropagation(); onOpenAccess(tab.id); }}>{icon}</button>
                    : <span className={cls} aria-hidden="true">{icon}</span>;
                })()}
                <div className="tab-item-main" role="button" tabIndex={0} aria-label={tooltipText} aria-haspopup={tab.type === "terminal" ? "menu" : undefined}
                  onKeyDown={e => {
                    if (isClosing) return;
                    if (tab.type === "terminal" && (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10"))) {
                      e.preventDefault(); setTooltip(null);
                      const rect = e.currentTarget.getBoundingClientRect();
                      setNameMenu({ tabId: tab.id, target: captureCustomTitleTarget(tab, registry.getSnapshot()), anchor: e.currentTarget, x: rect.left, y: rect.bottom });
                    } else if (e.key === "Enter" || e.key === " ") { e.preventDefault(); onSelectTab(tab.id); }
                  }}>
                  <div className="tab-item-text">
                    <span className="tab-item-title-row"><span className="tab-item-title truncate">{displayTitle}</span></span>
                    {displaySubtitle && <span className="tab-item-project">{displaySubtitle}</span>}
                  </div>
                </div>
                <AccessIcons marks={marks} onOpen={onOpenAccess && !isClosing ? () => onOpenAccess(tab.id) : undefined} />
                <div className="tab-item-close" onClick={(e) => { e.stopPropagation(); onCloseTab(tab.id); }}>
                  <X size={11} />
                </div>
                {showDropAfter && <div className="tab-drop-line tab-drop-line-after" />}
              </div>
            );
          })}
        </div>
        {overflow.right && (
          <button className="tab-scroll-btn tab-scroll-right" onClick={() => scrollBy(200)}><ChevronRight size={12} /></button>
        )}
      </div>

      {(() => {
        const activeDisplayName = activeTabProject ? (lookupProjectValue(projectIcons, keyOf(activeTabProject))?.customName || activeTabProject.name) : null;
        const defaultShellName = activeTabProject
          ? `Open ${defaultShell} in ${activeDisplayName}`
          : `Open ${defaultShell} in home`;
        // The + button starts a new Claude Code session in the active project — the action that
        // used to live only behind the chevron dropdown's "New chat in …". With no active project
        // there's no cwd for a session, so it falls back to opening the default shell in home.
        const newChatTip = activeTabProject ? `New chat in ${activeDisplayName}` : defaultShellName;
        const dropdownTip = activeTabProject ? "New chat · recent sessions · shells" : "New shell";
        return (
          <div className="tab-actions">
            <button className="tab-action-btn" onClick={() => (activeTabProject ? onNewChatInActive() : onNewShellInContext())} onMouseEnter={(e) => showTooltip(newChatTip, e.currentTarget)} onMouseLeave={hideTooltip}>
              <Plus size={12} />
            </button>
            <button className={`tab-action-btn ${dropdown ? "active" : ""}`} onClick={(e) => { const el = e.currentTarget as HTMLElement; setDropdown(prev => prev ? null : { rect: el.getBoundingClientRect(), el }); }} onMouseEnter={(e) => showTooltip(dropdownTip, e.currentTarget)} onMouseLeave={hideTooltip}>
              <ChevronDown size={12} />
            </button>
          </div>
        );
      })()}

      <div className="tab-bar-drag" data-tauri-drag-region />

      <button className={`tb-search-btn ${searchOpen ? "active" : ""}`} onClick={() => setSearchOpen(v => !v)} onMouseEnter={(e) => showTooltip(`Quick Actions (${shortcutLabel})`, e.currentTarget)} onMouseLeave={hideTooltip} aria-label="Quick Actions">
        <Command size={13} />
        <span className="tb-search-kbd">{shortcutLabel}</span>
      </button>

      <button className={`tb-settings-btn ${activeTabId === "settings" ? "active" : ""}`} onClick={onOpenSettings} onMouseEnter={(e) => showTooltip(updateAvailable ? fmt("update.badge") : "Settings", e.currentTarget)} onMouseLeave={hideTooltip} aria-label="Settings">
        <Settings size={15} />
        {updateAvailable && <span className="tb-settings-badge" title={fmt("update.badge")}>+1</span>}
      </button>

      <div className="window-controls">
        <button className="wc-btn" onClick={() => appWindow.minimize()}><Minus size={13} /></button>
        <button className="wc-btn" onClick={() => appWindow.toggleMaximize()}><Square size={10} /></button>
        <button className="wc-btn wc-close" onClick={() => appWindow.close()}><XIcon size={13} /></button>
      </div>

      {dropdown && (
        <RecentSessionsDropdown project={activeTabProject} displayName={activeTabProject ? (lookupProjectValue(projectIcons, keyOf(activeTabProject))?.customName || activeTabProject.name) : ""} openSessionIds={openSessionIds} anchorRect={dropdown.rect} anchorEl={dropdown.el} installedAgents={installedAgents} onPick={(s) => activeTabProject && onOpenSession(s, activeTabProject)} onPickShell={(id, name) => onNewShell(activeTabProject, id, name)} onNewChat={onNewChatInActive} onClose={() => setDropdown(null)} />
      )}

      {nameMenu && menuTab && <TabNameMenu anchor={nameMenu.anchor} x={nameMenu.x} y={nameMenu.y}
        unavailable={customTitleUnavailable(menuTab, hostsSnap)} hasCustomTitle={!!menuTab.customTitle} busy={nameState.pending}
        onRename={() => openNameDialog(menuTab, false)} onAutomatic={() => openNameDialog(menuTab, true)} onClose={closeNameMenu}
        />}
      {nameState.dialog && dialogTab && nameTrigger.current && <RenameTabDialog inProcess={nameState.dialog.target.kind === "in-process"} returnFocus={nameTrigger.current}
        seed={nameState.dialog.seed} operation={nameState.dialog.operation} error={nameState.dialog.error}
        unavailable={customTitleUnavailable(dialogTab, hostsSnap)} hasCustomTitle={!!dialogTab.customTitle || nameState.dialog.retryClear}
        onSubmit={names.submit} onClose={names.dismiss} />}

      {tooltip && <TabTooltip text={tooltip.text} rect={tooltip.rect} />}

      {searchOpen && (
        <QuickActionsDialog
          tabs={tabs}
          activeTabId={activeTabId}
          projectIcons={projectIcons}
          pinnedProjects={pinnedProjects}
          contextProject={activeTabProject}
          hoveredProjectKey={hoveredProjectKey}
          linkedProjectKey={linkedProjectKey}
          selectedProjectKey={selectedProject ? keyOf(selectedProject) : null}
          hasActiveTab={!!tabs.find(t => t.id === activeTabId)}
          installedAgents={installedAgents}
          onSelectTab={onSelectTab}
          onCloseTab={onCloseTab}
          onNewChat={onNewChat}
          onNewShell={onNewShell}
          onGoHome={onGoHome}
          onOpenSettings={onOpenSettings}
          onToggleSidebar={onToggleSidebar}
          onClose={() => setSearchOpen(false)}
        />
      )}
    </div>
  );
}
