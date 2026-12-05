/** Connect actions use the full authorized request payload, never truncated notice text. */
export type ConnectionAction = {
  tenant: string;
  resource: string;
  scopes: string[];
  key?: { name: string; requestId: string };
};
export function connectionAction(
  request:
    | { id?: string; kind: string; prompt: string; response: unknown }
    | undefined,
  tenant: string | undefined,
): ConnectionAction | null {
  if (
    !tenant ||
    request?.kind !== "MCP_CONNECTION" ||
    request.response !== null
  )
    return null;
  try {
    const payload: unknown = JSON.parse(request.prompt);
    if (!payload || typeof payload !== "object") return null;
    const { resource, scopes, key } = payload as {
      resource?: unknown;
      scopes?: unknown;
      key?: unknown;
    };
    if (typeof resource !== "string" || !resource) return null;
    if (
      scopes !== undefined &&
      (!Array.isArray(scopes) ||
        !scopes.every((scope) => typeof scope === "string"))
    )
      return null;
    const action: ConnectionAction = {
      tenant,
      resource,
      scopes: (scopes as string[] | undefined) ?? [],
    };
    if (typeof key === "string" && key && request.id)
      action.key = { name: key, requestId: request.id };
    return action;
  } catch {
    return null;
  }
}
