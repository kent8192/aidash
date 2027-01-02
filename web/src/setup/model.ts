import {
  engineObstacle,
  payerOf,
  type EngineSupply,
} from "../agents/engine.ts";
import type {
  Agent,
  AgentEngine,
  AgentHarness,
  Connection,
  NewConnection,
} from "../api/types.ts";

/** A service whose API key is nearly all that an engine needs. */
type Provider = {
  id: string;
  /** As the provider writes it; also what its Connection is called. */
  name: string;
  host: string;
  /** The External Agent that the key can pay for, besides a Model. */
  harness: AgentHarness | null;
};
/** In the order in which Aidash itself would ask them. */
export const providers = [
  {
    id: "anthropic",
    name: "Anthropic",
    host: "api.anthropic.com",
    harness: "claude_code",
  },
  {
    id: "google",
    name: "Google",
    host: "generativelanguage.googleapis.com",
    harness: "antigravity",
  },
  { id: "openai", name: "OpenAI", host: "api.openai.com", harness: "codex" },
  {
    id: "openrouter",
    name: "OpenRouter",
    host: "openrouter.ai",
    harness: null,
  },
] as const satisfies readonly Provider[];
export type ProviderId = (typeof providers)[number]["id"];
/** A new Connection that pays for model calls at `provider`, everywhere. */
export const inferenceConnection = (
  { id, name, host }: Provider,
  others: readonly { name: string }[],
): NewConnection => {
  return {
    name: freeName(name, others),
    provider: id,
    destinations: [host],
    operations: ["inference"],
    workspace_scope: { kind: "all" },
  };
};
/**
 * A Connection like the one that `inferenceConnection` makes, which only lacks
 * a credential that works. Another beside it would leave it broken.
 */
export const renewable = (
  { id, host }: Provider,
  connections: readonly Connection[],
): Connection | undefined => {
  return connections.find(
    ({ provider, state, destinations, operations, workspace_scope }) =>
      provider.toLowerCase() === id &&
      (state === "pending" || state === "needs_reconnection") &&
      destinations.length === 1 &&
      destinations[0] === host &&
      operations.includes("inference") &&
      workspace_scope.kind === "all",
  );
};

/**
 * Whether a provider can send the browser back here after a sign-in. It takes
 * no plain address but `localhost`.
 */
export const takesReturns = ({
  protocol,
  hostname,
}: Pick<Location, "protocol" | "hostname">): boolean => {
  return protocol === "https:" || hostname === "localhost";
};

/** `base`, or the first numbered name after it that none of the others has. */
export const freeName = (
  base: string,
  others: readonly { name: string }[],
  join = "-",
): string => {
  const taken = new Set(others.map(({ name }) => name.toLowerCase()));
  let name = base;
  for (let next = 2; taken.has(name.toLowerCase()); next += 1)
    name = `${base}${join}${next}`;
  return name;
};

/** What worked before and only needs its sign-in or its credential again. */
export type Repair =
  | { kind: "sign_in"; harness: AgentHarness }
  | { kind: "credential"; connection: Connection };
/** The shortest way to get one of these Agents to work, if there is any. */
export const repairOf = (
  agents: Agent[],
  supply: EngineSupply,
): Repair | null => {
  const repair = (engine: AgentEngine): Repair | null => {
    switch (engineObstacle(engine, supply)) {
      case "sign_in":
        return engine.kind === "external_acp" &&
          (engine.harness === "claude_code" || engine.harness === "antigravity")
          ? { kind: "sign_in", harness: engine.harness }
          : null;
      case "connection_inactive": {
        const payer = payerOf(engine, supply);
        const connection = supply.connections.find(({ id }) => id === payer);
        return connection ? { kind: "credential", connection } : null;
      }
      default:
        return null;
    }
  };
  for (const { engine } of agents) {
    const found = repair(engine);
    if (found) return found;
  }
  return null;
};
