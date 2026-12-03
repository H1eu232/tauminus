// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
  type ReactNode,
  useEffect,
  useEffectEvent,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";

import { IconButton } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { composing, trapTab } from "@/design/focus.ts";
import { Folder, More, PanelLeft, TerminalMark, Warning } from "@/design/icons.tsx";
import { menuRestoredFocus, useMenu } from "@/design/Menu.tsx";
import { EDGE, clampToWindow } from "@/design/position.ts";
import type { HostNode } from "@/features/hosts/host-tree.ts";
import { type MenuPresentation, PLACE_LABEL } from "@/features/hosts/HostTree.tsx";
import { TabRenameField } from "@/features/workspace/TabActions.tsx";
import type { ProjectView } from "@/ipc/index.ts";

import { type FlyoutEntry, hostState } from "./rail.ts";

/** The flyout's width and tallest height in CSS px. */
export const FLYOUT_WIDTH = 280;
export const FLYOUT_MAX_HEIGHT = 460;
/** Space between the rail button and the flyout. */
const GAP = 6;

const ROW = "[data-flyout-row]";

export interface HostFlyoutProps {
  host: HostNode;
  /** The rail button that opened it: the flyout sits beside it and gives it focus back. */
  opener: HTMLElement;
  entries: readonly FlyoutEntry[];
  activeTab: string | undefined;
  selectedProject: string | undefined;
  /** What the projects are doing when they are not in, shown above the list. */
  projectsNote: string | undefined;
  titleOf: (tabId: string) => string;
  onPickProject: (project: ProjectView) => void;
  onPickTab: (tabId: string) => void;
  renderProjectMenu?: (project: ProjectView, menu: MenuPresentation) => ReactNode;
  renderTabMenu?: (tabId: string, menu: MenuPresentation, rename: () => void) => ReactNode;
  onRenameTab?: (id: string, name: string) => void;
  /** Shows the full sidebar: the tree, or a narrow window's sheet. */
  onPin: () => void;
  /** `refocus` is true when focus should go back to the opener. */
  onClose: (refocus: boolean) => void;
  /**
   * Called when the flyout goes away while it holds focus and nothing else
   * took it, such as when its host leaves the rail.
   */
  onFocusLost?: () => void;
}

/**
 * One host's projects and tabs beside its rail button (spec 7.4-R6). It is
 * a dialog the size of its list, clamped 8 px inside the window and kept
 * there as the window or its content resizes. Focus starts on the first row; Up, Down,
 * Home and End move it, Tab stays inside. Escape closes and gives the
 * opener focus back; a press outside closes it. Picking a row closes it.
 */
export function HostFlyout({
  host,
  opener,
  entries,
  activeTab,
  selectedProject,
  projectsNote,
  titleOf,
  onPickProject,
  onPickTab,
  renderProjectMenu,
  renderTabMenu,
  onRenameTab,
  onPin,
  onClose,
  onFocusLost,
}: HostFlyoutProps) {
  const ref = useRef<HTMLDialogElement>(null);
  const menuId = useId();

  // Placed beside the opener, then kept in the window as the window or the
  // flyout's own size changes, such as a list that grows or an error that
  // wraps. O(1) per resize.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return undefined;
    const place = () => {
      const anchor = opener.getBoundingClientRect();
      const view = { w: window.innerWidth, h: window.innerHeight };
      el.style.maxHeight = `${Math.max(0, Math.min(FLYOUT_MAX_HEIGHT, view.h - 2 * EDGE))}px`;
      const used = getComputedStyle(el);
      const at = clampToWindow(
        anchor.right + GAP,
        anchor.top,
        { w: parseFloat(used.width), h: parseFloat(used.height) },
        view,
      );
      el.style.left = `${at.left}px`;
      el.style.top = `${at.top}px`;
      el.style.visibility = "visible";
    };
    place();
    window.addEventListener("resize", place);
    // Moving the box leaves its size alone and the max height only changes
    // with the window, so the observer settles after one placement.
    const grown = new ResizeObserver(place);
    grown.observe(el);
    return () => {
      window.removeEventListener("resize", place);
      grown.disconnect();
    };
  }, [opener]);

  // Focus moves in once, to the row of what shows, else the first row.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const rows = el.querySelectorAll<HTMLElement>(ROW);
    const current = el.querySelector<HTMLElement>(`${ROW}[aria-current="true"]`);
    (current ?? rows[0] ?? el).focus();
    // Only on open: a list that changes later keeps the focus where the user put it.
  }, []);

  const close = useEffectEvent((refocus: boolean) => onClose(refocus));
  const lost = useEffectEvent(() => onFocusLost?.());

  // The flyout is non-modal and adds no layer, so app shortcuts still run
  // while it shows. It closes once a press or the keyboard goes elsewhere,
  // such as into a palette a shortcut opened.
  useEffect(() => {
    const root = ref.current;
    const outside = (t: EventTarget | null) =>
      t instanceof Node &&
      !root?.contains(t) &&
      !opener.contains(t) &&
      !(t instanceof Element && t.closest('[role="menu"]')?.id === menuId);
    const away = (e: PointerEvent) => {
      if (!menuRestoredFocus(e) && outside(e.target)) close(false);
    };
    const left = (e: FocusEvent) => {
      if (outside(e.relatedTarget)) close(false);
    };
    window.addEventListener("pointerdown", away);
    root?.addEventListener("focusout", left);
    return () => {
      window.removeEventListener("pointerdown", away);
      root?.removeEventListener("focusout", left);
    };
  }, [menuId, opener]);

  // Keys go to the dialog's own listener: Escape, Tab kept inside, and
  // Up, Down, Home and End through the rows.
  useEffect(() => {
    const root = ref.current;
    if (!root) return undefined;
    const onKey = (e: KeyboardEvent) => flyoutKey(e, root, close);
    root.addEventListener("keydown", onKey);
    return () => root.removeEventListener("keydown", onKey);
  }, []);

  // Focus inside a flyout that goes away, with nothing taking it, would
  // fall to the page; the owner gets to place it. A layout cleanup runs
  // before React removes the dialog, so focus is still where the user left it.
  useLayoutEffect(() => {
    const root = ref.current;
    return () => {
      if (!root?.contains(document.activeElement)) return;
      queueMicrotask(() => {
        const now = document.activeElement;
        if (!now || now === document.body || !now.isConnected) lost();
      });
    };
  }, []);

  const state = hostState(host);
  return createPortal(
    // Shown without a backdrop: the rail and the work area stay usable.
    <dialog
      ref={ref}
      open
      aria-label={`${host.label} projects and tabs`}
      className="tm-flyout"
      tabIndex={-1}
      style={{ left: 0, top: 0, width: FLYOUT_WIDTH, visibility: "hidden" }}
    >
      <div className="tm-flyout-head">
        {host.gone !== undefined && <Warning className="shrink-0 text-error" />}
        <strong className="min-w-0 flex-1 truncate">{host.label}</strong>
        <span className="shrink-0 text-[12px] text-faint">{state}</span>
        <IconButton size="sm" label="Pin sidebar open" icon={<PanelLeft />} onClick={onPin} />
      </div>
      <div className="tm-flyout-body">
        {projectsNote && (
          <output className="block px-2 py-1.5 text-[12px] text-faint">{projectsNote}</output>
        )}
        {entries.length === 0 ? (
          <p className="px-2 py-1.5 text-faint">No projects or tabs on {host.label}.</p>
        ) : (
          <ul className="flex flex-col">
            {entries.map((entry) => (
              <li
                key={entry.kind === "project" ? `p:${entry.project.id}` : `x:${entry.place}`}
                className="flex flex-col"
              >
                {entry.kind === "project" ? (
                  <FlyoutRow
                    menuId={menuId}
                    label={entry.project.name}
                    current={
                      selectedProject === entry.project.id &&
                      !entry.tabs.some((t) => t.id === activeTab)
                    }
                    selected={selectedProject === entry.project.id}
                    onPick={() => onPickProject(entry.project)}
                    {...(renderProjectMenu && {
                      menu: (props: MenuPresentation) => renderProjectMenu(entry.project, props),
                    })}
                  >
                    <Folder className="shrink-0 text-muted" />
                    <span className="min-w-0 flex-1 truncate font-medium">
                      {entry.project.name}
                    </span>
                    {entry.tabs.length > 0 && (
                      <span className="shrink-0 text-[12px] text-faint" aria-hidden="true">
                        {entry.tabs.length}
                      </span>
                    )}
                  </FlyoutRow>
                ) : (
                  <span className="tm-flyout-place">{PLACE_LABEL[entry.place]}</span>
                )}
                {entry.tabs.length > 0 && (
                  <ul className="flex flex-col">
                    {entry.tabs.map((tab) => (
                      <li key={tab.id} className="flex flex-col">
                        <FlyoutRow
                          menuId={menuId}
                          label={titleOf(tab.id) || "Terminal"}
                          current={tab.id === activeTab}
                          selected={tab.id === activeTab}
                          tab
                          onPick={() => onPickTab(tab.id)}
                          {...(renderTabMenu && {
                            menu: (props: MenuPresentation, rename: () => void) =>
                              renderTabMenu(tab.id, props, rename),
                          })}
                          {...(onRenameTab && {
                            onRename: (name: string) => onRenameTab(tab.id, name),
                          })}
                        >
                          <TerminalMark className="shrink-0 text-muted" />
                          <span className="min-w-0 flex-1 truncate">
                            {titleOf(tab.id) || "Terminal"}
                          </span>
                        </FlyoutRow>
                      </li>
                    ))}
                  </ul>
                )}
              </li>
            ))}
          </ul>
        )}
      </div>
    </dialog>,
    document.body,
  );
}

function FlyoutRow({
  menuId,
  label,
  current,
  selected,
  tab = false,
  onPick,
  menu,
  onRename,
  children,
}: {
  menuId: string;
  label: string;
  current: boolean;
  selected: boolean;
  tab?: boolean;
  onPick: () => void;
  menu?: (props: MenuPresentation, rename: () => void) => ReactNode;
  onRename?: (name: string) => void;
  children: ReactNode;
}) {
  const actions = useMenu();
  const button = useRef<HTMLButtonElement>(null);
  const [renaming, setRenaming] = useState(false);
  return (
    <div data-flyout-item className="group flex min-w-0 items-center">
      {renaming ? (
        <TabRenameField
          className="ml-7 w-full"
          initial={label}
          onDone={(name, unchanged) => {
            if (name !== undefined && !unchanged) onRename?.(name);
            setRenaming(false);
            requestAnimationFrame(() => {
              if (document.activeElement === document.body) button.current?.focus();
            });
          }}
        />
      ) : (
        <button
          ref={button}
          type="button"
          data-flyout-row
          aria-current={current ? "true" : undefined}
          className={cx("tm-flyout-row min-w-0", selected && "is-selected", tab && "tm-flyout-tab")}
          onClick={onPick}
          {...(menu && actions.triggerProps)}
          onKeyDown={(event) => {
            if (event.key === "F2" && onRename) {
              event.preventDefault();
              setRenaming(true);
            } else if (menu) actions.triggerProps.onKeyDown(event);
          }}
        >
          {children}
        </button>
      )}
      {menu && (
        <IconButton
          size="sm"
          label={`More actions for ${label}`}
          icon={<More />}
          className="shrink-0 opacity-0 group-focus-within:opacity-100 group-hover:opacity-100 aria-expanded:opacity-100 pointer-coarse:opacity-100"
          {...actions.buttonProps}
        />
      )}
      {menu &&
        actions.at &&
        menu(
          {
            id: menuId,
            focusDisabled: true,
            x: actions.at.x,
            y: actions.at.y,
            label: `Actions for ${label}`,
            opener: actions.at.opener,
            onClose: (refocus) => {
              actions.close(false);
              if (refocus) {
                actions.at?.opener
                  .closest("[data-flyout-item]")
                  ?.querySelector<HTMLElement>(ROW)
                  ?.focus();
              }
            },
          },
          () => setRenaming(true),
        )}
    </div>
  );
}

/**
 * A key in the flyout: Escape closes it, Tab stays inside, and Up, Down,
 * Home and End move through the rows. O(R) for R rows.
 */
function flyoutKey(e: KeyboardEvent, root: HTMLElement, close: (refocus: boolean) => void): void {
  if (composing(e) || (e.target instanceof HTMLInputElement && e.key !== "Tab")) return;
  if (e.key === "Escape") {
    e.preventDefault();
    e.stopPropagation();
    close(true);
    return;
  }
  if (e.key === "Tab") {
    trapTab(e, root);
    return;
  }
  const rows = Array.from(root.querySelectorAll<HTMLElement>(ROW));
  if (rows.length === 0) return;
  const i = rows.findIndex((row) => row === document.activeElement);
  const to =
    e.key === "ArrowDown"
      ? i + 1
      : e.key === "ArrowUp"
        ? i < 0
          ? rows.length - 1
          : i - 1
        : e.key === "Home"
          ? 0
          : e.key === "End"
            ? rows.length - 1
            : undefined;
  if (to === undefined) return;
  e.preventDefault();
  rows[((to % rows.length) + rows.length) % rows.length]?.focus();
}
