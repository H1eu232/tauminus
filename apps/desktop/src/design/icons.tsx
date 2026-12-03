// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The one module that imports the icon package. Everything else imports an
// icon from here, so swapping the package or its weight touches this file
// only. oxlint (no-restricted-imports) and primitives-rules.test.ts both
// enforce it. Icons are decorative: the control that holds one carries the
// accessible name.

import {
  AppleLogo as PhAppleLogo,
  AppWindow as PhAppWindow,
  ArrowCounterClockwise as PhArrowCounterClockwise,
  ArrowLeft as PhArrowLeft,
  ArrowUp as PhArrowUp,
  ArrowsIn as PhArrowsIn,
  ArrowsOut as PhArrowsOut,
  ArrowsInLineVertical as PhArrowsInLineVertical,
  ArrowsOutLineVertical as PhArrowsOutLineVertical,
  ArrowsClockwise as PhArrowsClockwise,
  CaretDown as PhCaretDown,
  CaretRight as PhCaretRight,
  ChatCircleDots as PhChatCircleDots,
  Check as PhCheck,
  CheckCircle as PhCheckCircle,
  Circle as PhCircle,
  Columns as PhColumns,
  Copy as PhCopy,
  Crosshair as PhCrosshair,
  Cube as PhCube,
  DotsThree as PhDotsThree,
  Folder as PhFolder,
  FolderPlus as PhFolderPlus,
  GearSix as PhGearSix,
  GithubLogo as PhGithubLogo,
  GitlabLogo as PhGitlabLogo,
  Globe as PhGlobe,
  GlobeSimple as PhGlobeSimple,
  HardDrives as PhHardDrives,
  Info as PhInfo,
  Layout as PhLayout,
  LockKey as PhLockKey,
  LinuxLogo as PhLinuxLogo,
  MagnifyingGlass as PhMagnifyingGlass,
  Minus as PhMinus,
  Pencil as PhPencil,
  Plug as PhPlug,
  Plus as PhPlus,
  Power as PhPower,
  Robot as PhRobot,
  ShareNetwork as PhShareNetwork,
  SidebarSimple as PhSidebarSimple,
  Stack as PhStack,
  Terminal as PhTerminal,
  Trash as PhTrash,
  Warning as PhWarning,
  WarningCircle as PhWarningCircle,
  WifiSlash as PhWifiSlash,
  WindowsLogo as PhWindowsLogo,
  X as PhX,
  type Icon as PhosphorIcon,
  type IconProps,
} from "@phosphor-icons/react";

export type { IconProps };

/** Every icon is 16 px, regular weight and hidden from assistive technology unless a caller says otherwise. */
function adapt(Glyph: PhosphorIcon): (props: IconProps) => React.JSX.Element {
  return function Adapted(props: IconProps) {
    return <Glyph size={16} weight="regular" aria-hidden {...props} />;
  };
}

export const ArrowLeft = adapt(PhArrowLeft);
export const Refresh = adapt(PhArrowsClockwise);
export const Undo = adapt(PhArrowCounterClockwise);
export const AppMark = adapt(PhAppWindow);
export const ChevronDown = adapt(PhCaretDown);
export const ChevronRight = adapt(PhCaretRight);
export const Check = adapt(PhCheck);
export const CheckCircle = adapt(PhCheckCircle);
export const Copy = adapt(PhCopy);
export const More = adapt(PhDotsThree);
export const Info = adapt(PhInfo);
export const Minus = adapt(PhMinus);
export const Pencil = adapt(PhPencil);
export const Plus = adapt(PhPlus);
export const Trash = adapt(PhTrash);
export const Warning = adapt(PhWarning);
export const WarningCircle = adapt(PhWarningCircle);
export const Close = adapt(PhX);
export const Maximize = adapt(PhArrowsOut);
export const Restore = adapt(PhArrowsIn);
export const Share = adapt(PhShareNetwork);
export const SplitPane = adapt(PhColumns);
/** Activity marks: each has its own shape, so none is told apart by color alone. */
export const Dot = adapt(PhCircle);
export const AsksInput = adapt(PhChatCircleDots);
export const Search = adapt(PhMagnifyingGlass);
export const Settings = adapt(PhGearSix);
export const Power = adapt(PhPower);
export const StartScreen = adapt(PhLayout);
export const TerminalMark = adapt(PhTerminal);
/** A coding agent, as the launcher lists one. */
export const AgentMark = adapt(PhRobot);
/** A web page, as the launcher's Web preview. */
export const WebPage = adapt(PhGlobe);
export const CollapseAll = adapt(PhArrowsInLineVertical);
export const ExpandAll = adapt(PhArrowsOutLineVertical);
export const Reveal = adapt(PhCrosshair);
export const Folder = adapt(PhFolder);
export const FolderPlus = adapt(PhFolderPlus);
/** Up one folder, in the folder browser. */
export const ArrowUp = adapt(PhArrowUp);
/** A folder that cannot be opened. */
export const Locked = adapt(PhLockKey);
/** A host that could not be reached. */
export const Offline = adapt(PhWifiSlash);
/** A saved host whose system is not known yet. */
export const Server = adapt(PhHardDrives);
/** Tabs that hold tmux panes. */
export const Layers = adapt(PhStack);
/** A serial port, as a tab's origin. */
export const SerialMark = adapt(PhPlug);
/** A connection to another machine, as a tab's origin. */
export const RemoteMark = adapt(PhGlobeSimple);
/** A project that came from Herdr. */
export const HerdrMark = adapt(PhCube);
export const MacMark = adapt(PhAppleLogo);
export const WindowsMark = adapt(PhWindowsLogo);
export const LinuxMark = adapt(PhLinuxLogo);
/** Forge marks of a project's Git remote. */
export const GithubMark = adapt(PhGithubLogo);
export const GitlabMark = adapt(PhGitlabLogo);
/** A panel on the left edge; mirrored for the Inspector on the right. */
export const PanelLeft = adapt(PhSidebarSimple);
export function PanelRight(props: IconProps) {
  return <PanelLeft mirrored {...props} />;
}
