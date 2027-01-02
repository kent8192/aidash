import { engineObstacle, harnessNames } from "../agents/engine.ts";
import type { EngineSupply } from "../agents/engine.ts";
import type { RegistryKind } from "../api/queries.ts";
import type {
  Agent,
  AgentHarness,
  Connection,
  ExternalAgentProfile,
  Model,
  Plugin,
  Script,
  Skill,
  TenantImage,
} from "../api/types.ts";
import type { PlanConnectionStatus } from "../plan-connection-api.ts";
import {
  pluginSearch,
  verdictOf,
  type PluginSearch,
} from "../plugins/model.ts";
import { languageNames, scriptLabel } from "../scripts/model.ts";
import { matcher } from "../search.ts";

export const registryKinds = [
  "agents",
  "skills",
  "plugins",
  "scripts",
  "images",
  "connections",
  "models",
] as const satisfies readonly RegistryKind[];

/** What the server calls a person's own ChatGPT Plan among what waits. */
const PLAN_ID = "chatgpt_plan";
/** One row of the Registry. */
export type RegistryEntry =
  | { kind: "agents"; id: string; item: Agent }
  | { kind: "skills"; id: string; item: Skill }
  | { kind: "plugins"; id: string; item: Plugin }
  | { kind: "scripts"; id: string; item: Script }
  | { kind: "images"; id: string; item: TenantImage }
  | { kind: "connections"; id: string; item: Connection }
  | { kind: "models"; id: string; item: Model }
  /** The person's own sign-in to a harness, also while they have none. */
  | { kind: "sign_in"; id: AgentHarness; item: ExternalAgentProfile | null }
  /** Their own ChatGPT Plan; `null` until its state is read. */
  | { kind: "plan"; id: typeof PLAN_ID; item: PlanConnectionStatus | null };

/** What pays for Runs stands together, a person's own sign-ins included. */
export const kindOf = ({ kind }: RegistryEntry): RegistryKind => {
  return kind === "sign_in" || kind === "plan" ? "connections" : kind;
};
export const nameOf = (entry: RegistryEntry): string => {
  switch (entry.kind) {
    case "agents":
    case "skills":
    case "connections":
    case "images":
      return entry.item.name;
    case "plugins":
      return entry.item.package.name;
    case "scripts":
      return scriptLabel(entry.item);
    case "models":
      return entry.item.label;
    case "sign_in":
      return harnessNames[entry.id];
    case "plan":
      return "ChatGPT Plan";
  }
};
/** What else people look for it by. */
const wordsOf = (entry: RegistryEntry): (string | null)[] => {
  switch (entry.kind) {
    case "agents": {
      const { description, engine } = entry.item;
      return engine.kind === "external_acp"
        ? [description, harnessNames[engine.harness], engine.model]
        : [description];
    }
    case "skills":
      return [entry.item.description];
    case "plugins": {
      const { skills, servers } = entry.item.package;
      return [...skills, ...Object.keys(servers)];
    }
    case "scripts":
      return [entry.item.description, languageNames[entry.item.language]];
    case "images":
      return [entry.item.reference, entry.item.digest];
    case "connections":
      return [entry.item.provider, entry.item.account];
    case "models":
      return [entry.item.slug, entry.item.provider];
    case "sign_in":
      return [entry.item?.account_label ?? null];
    case "plan":
      return ["OpenAI"];
  }
};

/** The sign-ins that a person can use, or once stored, in their Personal Tenant. */
export const personalEntries = (
  profiles: ExternalAgentProfile[],
  /** External Agents whose personal subscription can run isolated on this deployment. */
  subscriptionHarnesses: readonly AgentHarness[],
  /** `undefined` where the server offers no Plan at all. */
  plan: PlanConnectionStatus | null | undefined,
): RegistryEntry[] => {
  // Claude Code and Antigravity use personal OAuth profiles (ADR 0295 OA5, ADR 0298);
  // Codex runs on ChatGPT Plan.
  const profileHarnesses = ["claude_code", "antigravity"] as const;
  const signIns: RegistryEntry[] = profileHarnesses.flatMap((harness) => {
    const found = profiles.find((profile) => profile.harness === harness);
    return found || subscriptionHarnesses.includes(harness)
      ? [{ kind: "sign_in", id: harness, item: found ?? null }]
      : [];
  });
  return plan === undefined
    ? signIns
    : [...signIns, { kind: "plan", id: PLAN_ID, item: plan }];
};

/**
 * Whether something keeps it from working until a person acts. What was never
 * set up, such as a sign-in that nobody asked for, is no such thing.
 */
export const needsAttention = (
  entry: RegistryEntry,
  /** `undefined` while it is being read, when nobody can tell. */
  supply: EngineSupply | undefined,
): boolean => {
  switch (entry.kind) {
    case "agents":
      return !!supply && engineObstacle(entry.item.engine, supply) !== null;
    case "models":
      return (
        !!supply &&
        engineObstacle(
          { kind: "internal_model", model_id: entry.id },
          supply,
        ) !== null
      );
    case "connections":
      return (
        entry.item.state === "pending" ||
        entry.item.state === "needs_reconnection"
      );
    case "plugins":
      return verdictOf(entry.item) === "failed";
    case "images":
      return (
        entry.item.withdrawal !== null ||
        entry.item.status === "failed" ||
        entry.item.status === "rejected" ||
        entry.item.status === "held" ||
        entry.item.decision === "approval_required" ||
        entry.item.decision === "block" ||
        entry.item.decision === "reject_malware" ||
        (entry.item.status === "ready" && entry.item.approvals.length === 0)
      );
    case "sign_in":
      return entry.item?.state === "needs_reconnection";
    case "plan":
      return (
        entry.item?.connection != null &&
        entry.item.connection.state !== "active"
      );
    case "skills":
    case "scripts":
      return false;
  }
};

const order: RegistryEntry["kind"][] = [
  "agents",
  "skills",
  "plugins",
  "scripts",
  "images",
  "sign_in",
  "plan",
  "connections",
  "models",
];
/** Rows of the same kind together, each part by name. */
const arrange = (entries: RegistryEntry[]): RegistryEntry[] => {
  return [...entries].sort(
    (left, right) =>
      order.indexOf(left.kind) - order.indexOf(right.kind) ||
      nameOf(left).localeCompare(nameOf(right)),
  );
};
export const findEntries = (
  entries: RegistryEntry[],
  query: string,
  kind?: RegistryKind,
): RegistryEntry[] => {
  const finds = matcher(query);
  return arrange(
    entries.filter(
      (entry) =>
        (!kind || kindOf(entry) === kind) &&
        finds(nameOf(entry), ...wordsOf(entry)),
    ),
  );
};

/** What the address of the Registry can name. */
export type RegistrySearch = {
  kind?: RegistryKind;
  /** The row that is open. */
  item?: string;
  /** The Tenant Configurator beside the screen: a session of it, or none. */
  configurator?: string;
} & PluginSearch;
export const registrySearch = (
  search: Record<string, unknown>,
): RegistrySearch => {
  const kind = registryKinds.find((known) => known === search.kind);
  return {
    ...(kind && { kind }),
    ...(typeof search.item === "string" && { item: search.item }),
    ...(typeof search.configurator === "string" &&
      search.configurator !== "" && { configurator: search.configurator }),
    ...pluginSearch(search),
  };
};
