/** Each command consumes and produces one JSON value. */
export {
  AidashError,
  type ScriptContext,
  scriptContext,
  WorkspaceClient,
} from "./client.ts";

type Handler<T> = (input: unknown) => T | Promise<T>;

export const runScript = async (handler: Handler<unknown>) => {
  const input: unknown = await new Response(Deno.stdin.readable).json();
  const result = JSON.stringify(await handler(input));
  if (result === undefined) throw new TypeError("expected JSON output");
  console.log(result);
};

export type DutyEvent = { external_event_key: string; payload: unknown };

const event = (value: unknown): DutyEvent => {
  if (
    !value ||
    typeof value !== "object" ||
    !("external_event_key" in value) ||
    typeof value.external_event_key !== "string" ||
    !value.external_event_key.trim() ||
    !("payload" in value)
  ) {
    throw new TypeError("expected an external_event_key and payload");
  }
  return {
    external_event_key: value.external_event_key,
    payload: value.payload,
  };
};

/** Only the event payload informs eligibility. The host owns delivery. */
export const dutyFilter = (predicate: Handler<boolean>) => {
  return runScript(async (input) => {
    const result = await predicate(event(input).payload);
    if (typeof result !== "boolean") {
      throw new TypeError("a Duty filter must return a boolean");
    }
    return result;
  });
};

/** Poll once from the supplied cursor. Preserve ordering and replay keys. */
export const dutyPoll = (
  watcher: Handler<{ events: DutyEvent[]; cursor: unknown }>,
) => {
  return runScript(async (request) => {
    if (!request || typeof request !== "object" || !("cursor" in request)) {
      throw new TypeError("expected a cursor");
    }
    const result = await watcher(request.cursor);
    if (!Array.isArray(result.events) || !("cursor" in result)) {
      throw new TypeError("a Duty poll must return events and a cursor");
    }
    return { events: result.events.map(event), cursor: result.cursor };
  });
};
