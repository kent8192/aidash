import { parseAppPath, type ParsedAppPath } from "../tenant-apps/model.ts";

/** UI projections only. Server policy remains the authority for every operation. */
export const primaryDestinations = ["collaboration", "kanban"] as const;
export const settingsSections = [
  "agents",
  "workingFiles",
  "registry",
  "generation",
  "authorization",
  "semantic",
  "transactions",
  "deployment",
  "providerCredentials",
  "planConnections",
  "marketplace",
  "approvals",
  "schedules",
  "siteSignins",
  "apps",
  "node",
  "nodes",
] as const;
/** Destinations with their own documented surface; other views live in context. */
export const visibleSettingsSections = [
  "node",
  "nodes",
  "agents",
  "registry",
  "deployment",
  "providerCredentials",
  "planConnections",
  "marketplace",
  "approvals",
  "schedules",
  "siteSignins",
  "apps",
] as const;
/** Settings sections about the signed-in person, not the Deployment: a
 *  Deployment Administrator acts as nobody in a Tenant and has none. */
export const personalSettingsSections: Partial<
  Record<(typeof settingsSections)[number], true>
> = {
  approvals: true,
  planConnections: true,
  schedules: true,
  siteSignins: true,
};
/** Settings sections that edit a Tenant's content or settings. A Deployment
 *  Administrator's role grants no authority over them (ADR 0102): they stay
 *  hidden in that context and point at a Tenant Mapping instead. */
export const tenantContentSettingsSections: Partial<
  Record<(typeof settingsSections)[number], true>
> = {
  agents: true,
  registry: true,
  providerCredentials: true,
  nodes: true,
  apps: true,
};
/** The Settings sections the signed-in authority can open. */
export function settingsSectionsFor(
  deploymentAdministrator: boolean,
  deploymentOnly: Partial<Record<(typeof settingsSections)[number], true>>,
) {
  return visibleSettingsSections.filter((value) =>
    deploymentAdministrator
      ? !personalSettingsSections[value] &&
        !tenantContentSettingsSections[value]
      : !deploymentOnly[value],
  );
}
/** Window event asking the shell to open the authority (context) switcher. */
export const OPEN_CONTEXT_SWITCHER = "aidash:open-context-switcher";
export type IntegratedView =
  | "files"
  | "progress"
  | "generation"
  | "authorization"
  | "semantic";
export type Destination =
  | "collaboration"
  | "kanban"
  | "creator"
  | "trust"
  | "settings"
  | "apps";
export type SettingsSection = (typeof settingsSections)[number];
export type Location = {
  section: Destination;
  settings: SettingsSection;
  channel: string;
  focus: string;
  legacy: boolean;
  integration?: IntegratedView;
  app?: ParsedAppPath;
};
export function parseQuery(search: string): Record<string, string> {
  return Object.fromEntries(new URLSearchParams(search));
}
export function stringifyQuery(search: Record<string, unknown>): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(search)) {
    if (typeof value === "string" && value) params.set(key, value);
  }
  return params.size ? `?${params}` : "";
}
export function resolveLocation(pathname: string, search = ""): Location {
  const path = pathname.replace(/\/+$/, "") || "/";
  const params = parseQuery(search);
  const settings = settingsSections.includes(params.view as SettingsSection)
    ? (params.view as SettingsSection)
    : "node";
  const common = {
    settings,
    channel: params.channel || "",
    focus: params.focus || "",
    legacy: false,
  };
  const app = parseAppPath(path);
  if (app) {
    return {
      ...common,
      section: "apps",
      app,
      legacy: false,
    };
  }
  const name = path.split("/")[1] || "collaboration";
  const previous = name === "settings" ? params.view : name;
  const integrations: Record<
    string,
    { section: Destination; integration: IntegratedView }
  > = {
    workingFiles: { section: "collaboration", integration: "files" },
    generation: { section: "creator", integration: "generation" },
    authorization: { section: "trust", integration: "authorization" },
    semantic: { section: "settings", integration: "semantic" },
    transactions: { section: "collaboration", integration: "progress" },
  };
  if (previous && integrations[previous]) {
    const target = integrations[previous];
    // Already canonical Creator/Trust URLs use the same contextual view value.
    return {
      ...common,
      ...target,
      settings: target.integration === "semantic" ? "registry" : "node",
      legacy: true,
    };
  }
  const integration =
    (name === "collaboration" && ["files", "progress"].includes(params.view)) ||
    (name === "creator" && params.view === "generation") ||
    (name === "trust" && params.view === "authorization") ||
    (name === "settings" &&
      params.view === "registry" &&
      params.focus === "semantic")
      ? ((params.focus === "semantic"
          ? "semantic"
          : params.view) as IntegratedView)
      : undefined;
  if (
    name === "collaboration" ||
    name === "kanban" ||
    name === "creator" ||
    name === "trust" ||
    name === "settings"
  ) {
    return { ...common, section: name, integration };
  }
  if (name === "mesh" || name === "graph")
    return {
      ...common,
      channel: "",
      focus: "",
      section: "kanban",
      legacy: true,
    };
  if (settingsSections.includes(name as SettingsSection)) {
    return {
      ...common,
      section: "settings",
      settings: name as SettingsSection,
      legacy: true,
    };
  }
  return { ...common, section: "collaboration", legacy: true };
}
export function destination(
  section: Destination,
  context: {
    channel?: string;
    focus?: string;
    settings?: string;
    integration?: IntegratedView;
  } = {},
): string {
  return `/${section}${stringifyQuery({
    channel: context.channel,
    focus:
      section === "creator" ||
      section === "trust" ||
      context.integration === "semantic"
        ? context.focus
        : undefined,
    view:
      context.integration && context.integration !== "semantic"
        ? context.integration
        : section === "settings" &&
            settingsSections.includes(context.settings as SettingsSection)
          ? context.settings
          : undefined,
  })}`;
}
export type ThreadRef = { id: string; title: string };
export type TaskRef = {
  id: string;
  thread_id: string;
  status: string;
  created_by?: string;
  owner?: string | null;
};
export function chooseChannel(
  channels: readonly ThreadRef[],
  requested: string,
): ThreadRef | undefined {
  return requested
    ? channels.find((channel) => channel.id === requested)
    : channels[0];
}
/**
 * The request a Thread was opened with (#1008): the description of its
 * earliest Root Task. A Thread opened without a request has none.
 */
export function threadRequest(
  tasks: readonly {
    thread_id: string;
    parent_id?: string | null;
    description: string;
    created_at: string;
  }[],
  channel: string,
): string | undefined {
  return tasks
    .filter((task) => task.thread_id === channel && !task.parent_id)
    .reduce<
      (typeof tasks)[number] | undefined
    >((first, task) => (!first || task.created_at < first.created_at ? task : first), undefined)
    ?.description;
}

export function taskProgress(
  tasks: readonly TaskRef[],
  channel: string,
): { total: number; completed: number; active: number; attention: number } {
  const scoped = tasks.filter((task) => task.thread_id === channel);
  return {
    total: scoped.length,
    completed: scoped.filter((task) => task.status === "COMPLETED").length,
    active: scoped.filter((task) =>
      ["CLAIMED", "RUNNING"].includes(task.status),
    ).length,
    attention: scoped.filter((task) =>
      ["BLOCKED", "FAILED"].includes(task.status),
    ).length,
  };
}
export function senderLabel(sender: string): {
  kind: "agent" | "human";
  name: string;
} {
  const marker = sender.indexOf("/agents/");
  return sender.startsWith("aidash://") && marker > "aidash://".length
    ? { kind: "agent", name: sender.slice(marker + "/agents/".length) }
    : { kind: "human", name: sender };
}
