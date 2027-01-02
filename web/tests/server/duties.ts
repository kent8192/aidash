/** Duties: what starts Tasks by itself. */
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import {
  found,
  here,
  mayDecide,
  newId,
  refuse,
  same,
  stamp,
  workspaceRoute as ws,
  type Call,
  type Routes,
} from "./call.ts";
import type { Shelf, World } from "./world.ts";

const duty = `${ws}/duties/:duty`;

const openDuty = (call: Call) => {
  const open = here(call);
  const duty = found(
    open.shelf.duties.find(({ id }) => id === call.params.duty),
  );
  return { ...open, duty };
};
const halt = (
  world: World,
  duty: Api.Duty,
  stop_reason: Api.StopReason,
): Api.Duty => {
  const at = stamp(world);
  return Object.assign(duty, {
    status: "stopped",
    stop_reason,
    stopped_at: at,
    updated_at: at,
  });
};
/** Even a draft of someone who left waits for a person to take it over. */
export const stopDutiesOf = (
  world: World,
  shelf: Shelf,
  identity: string,
): void => {
  for (const duty of shelf.duties)
    if (duty.requester_identity_id === identity) {
      duty.requester_identity_id = null;
      halt(world, duty, "requester_left");
    }
};

export const dutyRoutes: Routes = {
  [`GET ${ws}/duties`]: (call) => here(call).shelf.duties,
  [`POST ${ws}/duties`]: (call) => {
    const { shelf } = here(call);
    const id = newId(call.world);
    const definition = call.body as Api.DutyDefinition;
    const kind = definition.trigger.trigger_kind;
    const polls = kind === "poll";
    if (
      polls !== (definition.poll_script_tool_id !== null) ||
      (polls && definition.connection_id === null) ||
      definition.initial_participants > definition.max_concurrency
    )
      refuse(422, "INVALID_DUTY");
    const at = stamp(call.world);
    const made = data.duty({
      id,
      workspace_id: call.params.ws,
      requester_identity_id: call.me,
      definition,
      webhook_url:
        kind === "webhook" ? `https://aidash.example.test/hooks/${id}` : null,
      created_at: at,
      updated_at: at,
    });
    shelf.duties.push(made);
    return made;
  },
  [`POST ${duty}/enable`]: (call) => {
    const { duty } = openDuty(call);
    if (duty.requester_identity_id !== call.me) refuse(403, "requester_only");
    if (!same(duty.definition, call.body)) refuse(409, "DUTY_REVIEW_CHANGED");
    const at = stamp(call.world);
    Object.assign(duty, {
      status: "enabled",
      stop_reason: null,
      stopped_at: null,
      enabled_at: at,
      updated_at: at,
    });
    const webhook_secret = duty.webhook_url && `secret-${++call.world.ids}`;
    return { ...duty, webhook_secret } satisfies Api.EnabledDuty;
  },
  [`POST ${duty}/stop`]: (call) => {
    const { duty, ...open } = openDuty(call);
    mayDecide(call, duty.requester_identity_id, open);
    return halt(call.world, duty, "stopped");
  },
  [`POST ${duty}/takeover`]: (call) => {
    const { duty } = openDuty(call);
    if (duty.requester_identity_id !== null || duty.status !== "stopped")
      refuse(409, "REQUESTER_PRESENT");
    duty.requester_identity_id = call.me;
    return halt(call.world, duty, "awaiting_review");
  },
  [`POST ${duty}/advance-consents`]: (call) => {
    const { duty, role } = openDuty(call);
    if (role === "member") refuse(403, "administrator_only");
    const made = data.advanceConsent({
      ...(call.body as Api.NewAdvanceConsent),
      id: newId(call.world),
    });
    duty.advance_consents.push(made);
    return made;
  },
};
