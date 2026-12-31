import { linkOptions } from "@tanstack/react-router";
import {
  Activity,
  Boxes,
  CalendarClock,
  Coins,
  Inbox,
  Library,
  ListChecks,
  Settings,
} from "lucide-react";

/** The one screen that covers every place at once. */
export const inboxScreen = linkOptions([
  { to: "/inbox", name: "inbox", icon: Inbox },
]);
/** Where the work of one Workspace is. */
export const workScreens = (ws: string) =>
  linkOptions([
    { to: "/w/$ws/tasks", params: { ws }, name: "tasks", icon: ListChecks },
    {
      to: "/w/$ws/duties",
      params: { ws },
      name: "duties",
      icon: CalendarClock,
    },
    { to: "/w/$ws/library", params: { ws }, name: "library", icon: Library },
    {
      to: "/w/$ws/monitoring",
      params: { ws },
      name: "monitoring",
      icon: Activity,
    },
  ]);
/** What the Workspaces of one Tenant share. */
export const tenantScreens = (tenant: string) =>
  linkOptions([
    {
      to: "/t/$tenant/registry",
      params: { tenant },
      name: "registry",
      icon: Boxes,
    },
    {
      to: "/t/$tenant/spending",
      params: { tenant },
      name: "spending",
      icon: Coins,
    },
    {
      to: "/t/$tenant/settings",
      params: { tenant },
      name: "settings",
      icon: Settings,
    },
  ]);
export type Screen =
  | (typeof inboxScreen)[number]
  | ReturnType<typeof workScreens>[number]
  | ReturnType<typeof tenantScreens>[number];

const names = [
  "inbox",
  "tasks",
  "duties",
  "library",
  "monitoring",
  "registry",
  "spending",
  "settings",
] as const satisfies Screen["name"][];
/** The screen an address opens: `/inbox`, `/w/<id>/tasks` and the like. */
export const screenOf = (pathname: string): Screen["name"] | undefined => {
  const [, scope, , section] = pathname.split("/");
  return names.find((name) => name === (section ?? scope));
};
