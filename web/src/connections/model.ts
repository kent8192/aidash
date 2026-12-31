import type {
  Connection,
  ConnectionPatch,
  ConnectionScope,
  ModelSource,
  NewConnection,
  NewModel,
} from "../api/types.ts";
import type { Locale, StatusTone } from "../ui.tsx";

export const NAME_MAX = 80;
/** Beside every field for a provider's key: Aidash itself stops no spending. */
export const providerLimitNote: Record<Locale, string> = {
  "en-US": "Set any spending limit in your provider account.",
  "ja-JP": "利用上限はプロバイダ側で設定してください。",
};
/**
 * One part of an address: a Script calls a Connection at
 * `http://services.aidash.internal/<name>/`.
 */
export const SERVICE_NAME = "[^\\s\\/?#]+";
export const isServiceName = (name: string): boolean => {
  return new RegExp(`^${SERVICE_NAME}$`, "u").test(name);
};

export const connectionTone: Record<Connection["state"], StatusTone> = {
  pending: "warning",
  active: "success",
  needs_reconnection: "warning",
  revoked: "neutral",
};

/** The Connections a call can go through now. */
export const workingConnections = (all: Connection[]): Connection[] => {
  return all.filter((connection) => connection.state === "active");
};

type KnownModel = { slug: string; label: string };
const gemini: KnownModel = { slug: "gemini-4-neon", label: "Gemini 4 Neon" };
const gpt: KnownModel = { slug: "gpt-6.3-astra", label: "GPT-6.3 Astra" };
const bestModels: Record<string, KnownModel> = {
  chatgpt_plan: gpt,
  anthropic: { slug: "claude-opus-5-6", label: "Claude Opus 5.6" },
  google: gemini,
  gemini,
  openai: gpt,
  openrouter: { slug: "anthropic/claude-opus-5.6", label: "Claude Opus 5.6" },
};
/** The best model of a provider that Aidash knows, as a start for the form. */
export const bestModelOf = (provider: string): KnownModel | undefined => {
  return bestModels[provider.toLowerCase()];
};

/** One entry per line or comma; repeats and blanks fall away. */
export const parseList = (value: string): string[] => {
  return [
    ...new Set(
      value
        .split(/[\n,、]/)
        .map((entry) => entry.trim())
        .filter(Boolean),
    ),
  ];
};
/** A host name, optionally with a port; never a wildcard, scheme or path. */
export const isDestination = (value: string): boolean => {
  return /^(?=.{1,253}(:|$))[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*(:\d{1,5})?$/i.test(
    value,
  );
};

/** Which Workspaces the form lets in, or `null` while it names none of them. */
export const scopeOf = (form: FormData): ConnectionScope | null => {
  if (form.get("scope") !== "selected") return { kind: "all" };
  const workspace_ids = form.getAll("workspace").map(String);
  return workspace_ids.length > 0 ? { kind: "selected", workspace_ids } : null;
};
type Limits = Required<ConnectionPatch>;
/** What an administrator decides about a Connection besides its credential. */
export const connectionLimits = (
  form: FormData,
  workspace_scope: ConnectionScope,
): Limits => {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  return {
    name: value("name"),
    destinations: parseList(value("destinations")),
    operations: parseList(value("operations")),
    workspace_scope,
  };
};
/** The form's values as a request; the credential is left out when empty. */
export const newConnection = (
  form: FormData,
  workspace_scope: ConnectionScope,
): NewConnection => {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const credential = value("credential");
  return {
    ...connectionLimits(form, workspace_scope),
    provider: value("provider"),
    ...(credential && { credential }),
  };
};
/** The model that the form names, paid through `source`. */
export const newModel = (form: FormData, source: ModelSource): NewModel => {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  return { label: value("label"), slug: value("slug"), source };
};
