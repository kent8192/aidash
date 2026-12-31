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
  EngineKind,
} from "../api/types.ts";

/** A service whose API key is nearly all that an engine needs. */
type Provider = {
  id: string;
  /** As the provider writes it; also what its Connection is called. */
  name: string;
  host: string;
  /** What the key pays for. */
  pays: EngineKind;
};
/** Those that need nothing but the key come first. */
export const providers = [
  {
    id: "anthropic",
    name: "Anthropic",
    host: "api.anthropic.com",
    pays: "claude_code",
  },
  { id: "openai", name: "OpenAI", host: "api.openai.com", pays: "codex" },
  {
    id: "google",
    name: "Google",
    host: "generativelanguage.googleapis.com",
    pays: "antigravity",
  },
  {
    id: "openrouter",
    name: "OpenRouter",
    host: "openrouter.ai",
    pays: "internal_model",
  },
] as const satisfies readonly Provider[];
export type ProviderId = (typeof providers)[number]["id"];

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
        return engine.kind === "external_acp"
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
