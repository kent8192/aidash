import type {
  AdvanceConsent,
  Connection,
  Duty,
  DutyDefinition,
  DutyTrigger,
  JsonObject,
  NewAdvanceConsent,
  Workspace,
} from "../api/types.ts";
import { administers } from "../tenants/model.ts";
import type { StatusTone } from "../ui.tsx";
import { answersFor } from "../workspaces/model.ts";

export const TITLE_MAX = 200;
export const GOAL_MAX = 16_000;
export const TOPIC_MAX = 256;
export const MAX_GAP_SECONDS = 366 * 86_400;
export const MIN_POLL_SECONDS = 60;

/** What a person picks from: both kinds of schedule stand on their own. */
export type TriggerChoice =
  | "cron"
  | "interval"
  | Exclude<DutyTrigger["trigger_kind"], "schedule">;
/** Whether a trigger brings events, which a filter can tell apart. */
export const bringsEvents = (choice: TriggerChoice): boolean => {
  return choice !== "cron" && choice !== "interval";
};
/** The Duty a form describes; a trigger reads only the fields it needs. */
export const newDuty = (form: FormData, input: JsonObject): DutyDefinition => {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const choice = value("trigger") as TriggerChoice;
  const every_seconds = Number(value("every")) * Number(value("unit"));
  const triggers: Record<TriggerChoice, DutyTrigger> = {
    cron: {
      trigger_kind: "schedule",
      trigger_config: {
        kind: "cron",
        expression: value("expression"),
        time_zone: value("time_zone"),
      },
    },
    interval: {
      trigger_kind: "schedule",
      trigger_config: { kind: "interval", every_seconds },
    },
    webhook: { trigger_kind: "webhook", trigger_config: {} },
    workspace_event: {
      trigger_kind: "workspace_event",
      trigger_config: { topic: value("topic") },
    },
    poll: { trigger_kind: "poll", trigger_config: { every_seconds } },
  };
  const roster = form.getAll("agent").flatMap((key) => {
    const id = String(key);
    const count = Number(value("count-" + id));
    if (!count && !form.has("helper-" + id)) return [];
    return [
      {
        agent: { agent_id: id, agent_version: value("version-" + id) },
        count,
        auto_update: form.has("update-" + id),
      },
    ];
  });
  const polls = choice === "poll";
  return {
    title: value("title"),
    goal: value("goal"),
    input,
    trigger: triggers[choice],
    connection_id: polls ? value("poll_connection") : null,
    poll_script_tool_id: polls ? value("poll_script") : null,
    filter_script_tool_id: value("filter_script") || null,
    coalesce_by_key: form.has("coalesce_by_key"),
    roster,
    initial_participants: roster.reduce((sum, entry) => sum + entry.count, 0),
    max_concurrency: Number(value("concurrency")),
  };
};

export const dutyTone: Record<Duty["status"], StatusTone> = {
  draft: "warning",
  enabled: "brand",
  stopped: "neutral",
};
type DutyActions = {
  enable: boolean;
  stop: boolean;
  takeOver: boolean;
  consentInAdvance: boolean;
};
/**
 * Who can act on a Duty now. The Requester enables it, administrators can stop
 * it, and once its Requester left somebody has to take it over before anyone
 * can enable it again. Only administrators consent to an action in advance.
 */
export const dutyActions = (
  duty: Duty,
  workspace: Workspace,
  identity: string,
): DutyActions => {
  const requester = duty.requester_identity_id;
  const enabled = duty.status === "enabled";
  return {
    enable: requester === identity && !enabled,
    stop: answersFor(requester, workspace, identity) && enabled,
    takeOver: requester === null,
    consentInAdvance: administers(workspace.my_tenant_role),
  };
};

/** Whether a consent no longer covers anything: its end came, or was brought. */
export const isLapsed = (consent: AdvanceConsent, now: number): boolean => {
  return consent.revoked_at !== null || Date.parse(consent.expires_at) <= now;
};
export const ADVANCE_CONSENT_MAX_MS = 365 * 86_400_000;
export type AdvanceConsentField = keyof NewAdvanceConsent;
/**
 * Fields that would leave an advance consent unbounded. It names one thing
 * the Connection already allows and one target, and ends within a year.
 */
export const unboundedFields = (
  consent: NewAdvanceConsent,
  connection:
    | Pick<Connection, "id" | "destinations" | "operations">
    | undefined,
  now: number,
): AdvanceConsentField[] => {
  const target = consent.target.trim();
  const expiry = Date.parse(consent.expires_at);
  const bounds: Record<AdvanceConsentField, boolean> = {
    connection_id: connection?.id === consent.connection_id,
    destination: !!connection?.destinations.includes(consent.destination),
    operation: !!connection?.operations.includes(consent.operation),
    target: target !== "" && !target.includes("*"),
    expires_at: expiry > now && expiry <= now + ADVANCE_CONSENT_MAX_MS,
  };
  return (Object.keys(bounds) as AdvanceConsentField[]).filter(
    (field) => !bounds[field],
  );
};
/** A time as `datetime-local` inputs write it, in the person's own zone. */
export const localInput = (time: number): string => {
  const offset = new Date(time).getTimezoneOffset() * 60_000;
  return new Date(time - offset).toISOString().slice(0, 16);
};
