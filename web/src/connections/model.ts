import type { Connection, NewConnection } from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

export const NAME_MAX = 80;
/**
 * One part of an address: a Script calls a Connection at
 * `http://services.aidash.internal/<name>/`.
 */
export const SERVICE_NAME = "[^\\s\\/?#]+";
export function isServiceName(name: string): boolean {
  return new RegExp(`^${SERVICE_NAME}$`, "u").test(name);
}

export const connectionTone: Record<Connection["state"], StatusTone> = {
  pending: "warning",
  active: "success",
  needs_reconnection: "warning",
  revoked: "neutral",
};

/** The Connections a call can go through now. */
export function workingConnections(all: Connection[]): Connection[] {
  return all.filter((connection) => connection.state === "active");
}

/** One entry per line or comma; repeats and blanks fall away. */
export function parseList(value: string): string[] {
  return [
    ...new Set(
      value
        .split(/[\n,、]/)
        .map((entry) => entry.trim())
        .filter(Boolean),
    ),
  ];
}
/** A host name, optionally with a port; never a wildcard, scheme or path. */
export function isDestination(value: string): boolean {
  return /^(?=.{1,253}(:|$))[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*(:\d{1,5})?$/i.test(
    value,
  );
}

/** The form's values as a request; the credential is left out when empty. */
export function newConnection(form: FormData): NewConnection {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const credential = value("credential");
  return {
    name: value("name"),
    provider: value("provider"),
    destinations: parseList(value("destinations")),
    operations: parseList(value("operations")),
    ...(credential && { credential }),
  };
}
