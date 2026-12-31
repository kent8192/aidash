import type {
  AgentEngine,
  AgentHarness,
  Connection,
  EngineKind,
  ExternalAgentProfile,
  Model,
  TenantKind,
} from "../api/types.ts";
import { usableModels, usesPersonalSignIn } from "../tenants/model.ts";

export const harnesses = [
  "claude_code",
  "codex",
  "antigravity",
] as const satisfies readonly AgentHarness[];
export const engineKinds = [
  "internal_model",
  ...harnesses,
] as const satisfies readonly EngineKind[];

/** Product names, which no language translates. */
export const harnessNames: Record<AgentHarness, string> = {
  claude_code: "Claude Code",
  codex: "Codex",
  antigravity: "Antigravity",
};
/** Whose API each harness speaks: the Connections made for it, by provider. */
export const harnessProviders: Record<
  AgentHarness,
  readonly [string, ...string[]]
> = {
  claude_code: ["anthropic"],
  codex: ["openai"],
  antigravity: ["google", "gemini"],
};

export const engineKindOf = (engine: AgentEngine): EngineKind => {
  return engine.kind === "internal_model" ? "internal_model" : engine.harness;
};

/**
 * The Connections that can pay for a harness. A gateway can stand in for a
 * vendor, so the others stay a choice behind those of the vendor itself.
 */
export const payingConnections = (
  harness: AgentHarness,
  connections: Connection[],
): { fitting: Connection[]; others: Connection[] } => {
  const active = connections.filter(({ state }) => state === "active");
  const fits = ({ provider }: Connection) =>
    harnessProviders[harness].includes(provider.toLowerCase());
  return {
    fitting: active.filter(fits),
    others: active.filter((connection) => !fits(connection)),
  };
};

/** What engines of either kind run on in one Tenant. */
export type EngineSupply = {
  kind: TenantKind;
  models: Model[];
  connections: Connection[];
  profiles: ExternalAgentProfile[];
  /** The External Agents that this deployment can run at all. */
  harnesses: readonly AgentHarness[];
};
export type EngineObstacle =
  | "unsupported"
  | "no_model"
  | "no_connection"
  | "connection_inactive"
  | "sign_in";
/** The Connection that pays for an engine, by id; `null` when none does. */
export const payerOf = (
  engine: AgentEngine,
  { models }: Pick<EngineSupply, "models">,
): string | null => {
  if (engine.kind === "external_acp") return engine.connection_id;
  const source = models.find(({ id }) => id === engine.model_id)?.source;
  return source?.kind === "connection" ? source.connection_id : null;
};
/** Why an Agent could not start now, or `null` when nothing is in its way. */
export const engineObstacle = (
  engine: AgentEngine,
  supply: EngineSupply,
): EngineObstacle | null => {
  if (
    engine.kind === "external_acp" &&
    !supply.harnesses.includes(engine.harness)
  )
    return "unsupported";
  if (
    engine.kind === "internal_model" &&
    !usableModels(supply.kind, supply.models).some(
      ({ id }) => id === engine.model_id,
    )
  )
    return "no_model";
  const payer = payerOf(engine, supply);
  if (payer !== null) {
    const connection = supply.connections.find(({ id }) => id === payer);
    if (!connection || connection.state === "revoked") return "no_connection";
    return connection.state === "active" ? null : "connection_inactive";
  }
  if (engine.kind === "internal_model") return null;
  if (!usesPersonalSignIn(supply.kind)) return "no_connection";
  return supply.profiles.some(
    ({ harness, state }) => harness === engine.harness && state === "active",
  )
    ? null
    : "sign_in";
};

/**
 * Something that a new Agent could run on right away, or `null`. The person's
 * own sign-ins come first, as they are paid for already; then a harness with a
 * Connection of its vendor, and then a Model.
 */
export const workingEngine = (supply: EngineSupply): AgentEngine | null => {
  const external = (
    harness: AgentHarness,
    connection_id: string | null,
  ): AgentEngine => ({
    kind: "external_acp",
    harness,
    model: null,
    connection_id,
  });
  const engines: AgentEngine[] = [
    ...harnesses.map((harness) => external(harness, null)),
    ...harnesses.flatMap((harness) =>
      payingConnections(harness, supply.connections).fitting.map(({ id }) =>
        external(harness, id),
      ),
    ),
    ...supply.models.map(
      ({ id }): AgentEngine => ({ kind: "internal_model", model_id: id }),
    ),
  ];
  return (
    engines.find((engine) => engineObstacle(engine, supply) === null) ?? null
  );
};

/** The engine that the Agent form describes, or `null` while it is not whole. */
export const engineOf = (
  kind: EngineKind,
  chosen: { model_id: string; model: string; connection_id: string },
): AgentEngine | null => {
  if (kind === "internal_model")
    return chosen.model_id
      ? { kind: "internal_model", model_id: chosen.model_id }
      : null;
  return {
    kind: "external_acp",
    harness: kind,
    model: chosen.model.trim() || null,
    connection_id: chosen.connection_id || null,
  };
};
