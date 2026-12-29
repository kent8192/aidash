import type { Connection, NewConnection } from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

export const LABEL_MAX = 80;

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
    label: value("label"),
    provider: value("provider"),
    destinations: parseList(value("destinations")),
    operations: parseList(value("operations")),
    ...(credential && { credential }),
  };
}
