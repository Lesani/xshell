// @vitest-environment happy-dom
import { act, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ProjectInfo } from "../types";
import { Sidebar } from "./Sidebar";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null), Channel: class {} }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const project: ProjectInfo = { path: "/p", name: "p", encoded_name: "-p", session_count: 1, last_active: "" };
const other: ProjectInfo = { path: "/q", name: "q", encoded_name: "-q", session_count: 1, last_active: "" };
const props: ComponentProps<typeof Sidebar> = {
  projects: [project, other], projectIcons: {}, selectedProject: null, activeCountByProject: new Map(), sidebarLayout: [{ kind: "project", path: "/p" }, { kind: "project", path: "/q" }] as ComponentProps<typeof Sidebar>["sidebarLayout"],
  onLayoutChange: () => {}, onSelectProject: () => {}, onGoHome: () => {}, onRemoveProject: () => {}, onEditProject: () => {}, onHoverProject: () => {},
  onOpenSettings: () => {}, onAddProject: () => {}, onCollapse: () => {}, activeTabId: "home", linkedProjectKey: null, showRateLimit: false, showRateLimitCodex: false, updateAvailable: false,
};

let root: Root, container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(() => { act(() => root.unmount()); container.remove(); vi.unstubAllGlobals(); });

it("marks a Project whose Terminals ask for Agent access with a dot and its count", () => {
  act(() => root.render(<Sidebar {...props} asksByProject={new Map([["/p", 2]])} />));
  const dots = container.querySelectorAll("[data-testid=sidebar-access-asks]");
  expect(dots).toHaveLength(1);
  expect(dots[0].getAttribute("aria-label")).toBe("Agent access requests: 2");
  expect(dots[0].closest("[data-drop-path]")?.getAttribute("data-drop-path")).toBe("/p");
  act(() => root.render(<Sidebar {...props} asksByProject={new Map()} />));
  expect(container.querySelector("[data-testid=sidebar-access-asks]")).toBeNull();
});
