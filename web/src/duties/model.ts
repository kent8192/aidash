import type {
  AdvanceConsent,
  Connection,
  Duty,
  DutyTrigger,
  JsonObject,
  NewAdvanceConsent,
  NewDuty,
  Workspace,
} from "../api/types.ts";
import { parseCredits } from "../format.ts";
import type { StatusTone } from "../ui.tsx";

export const TITLE_MAX = 200;
export const GOAL_MAX = 16_000;
export const MAX_GAP_SECONDS = 366 * 86_400;
export const MIN_POLL_SECONDS = 60;

export type TriggerKind = DutyTrigger["kind"];
/** Whether a trigger brings events, which a filter can tell apart. */
export function bringsEvents(kind: TriggerKind): boolean {
  return kind !== "cron" && kind !== "interval";
}
/** The Duty a form describes; a trigger reads only the fields it needs. */
export function newDuty(form: FormData, input: JsonObject): NewDuty {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const every_seconds = Number(value("every")) * Number(value("unit"));
  const triggers: Record<TriggerKind, DutyTrigger> = {
    cron: {
      kind: "cron",
      expression: value("expression"),
      time_zone: value("time_zone"),
    },
    interval: { kind: "interval", every_seconds },
    webhook: { kind: "webhook" },
    workspace_event: { kind: "workspace_event", event: value("event") },
    poll: {
      kind: "poll",
      script_id: value("poll_script"),
      connection_id: value("poll_connection") || null,
      every_seconds,
    },
  };
  return {
    title: value("title"),
    goal: value("goal"),
    input,
    trigger: triggers[value("trigger") as TriggerKind],
    filter_script_id: value("filter_script") || null,
    initial_participants: Number(value("participants")),
    task_budget_limit_nanocredits: parseCredits(value("limit")),
    coalesce_by_key: form.has("coalesce_by_key"),
  };
}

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
 * Who can act on a Duty now. The Requester enables it, the Owner can stop it,
 * and once its Requester left somebody has to take it over before anyone can
 * enable it again. Only the Owner consents to an action in advance.
 */
export function dutyActions(
  duty: Duty,
  workspace: Workspace,
  identity: string,
): DutyActions {
  const requester = duty.requester_identity_id === identity;
  const owner = workspace.owner_identity_id === identity;
  const enabled = duty.status === "enabled";
  return {
    enable: requester && !enabled,
    stop: (requester || owner) && enabled,
    takeOver: duty.requester_identity_id === null,
    consentInAdvance: owner,
  };
}

export function isLapsed(consent: AdvanceConsent, now: number): boolean {
  return Date.parse(consent.expires_at) <= now;
}
export const ADVANCE_CONSENT_MAX_MS = 365 * 86_400_000;
export type AdvanceConsentField = keyof NewAdvanceConsent;
/**
 * Fields that would leave an advance consent unbounded. It names one thing
 * the Connection already allows and one target, and ends within a year.
 */
export function unboundedFields(
  consent: NewAdvanceConsent,
  connection:
    | Pick<Connection, "id" | "destinations" | "operations">
    | undefined,
  now: number,
): AdvanceConsentField[] {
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
}
/** A time as `datetime-local` inputs write it, in the person's own zone. */
export function localInput(time: number): string {
  const offset = new Date(time).getTimezoneOffset() * 60_000;
  return new Date(time - offset).toISOString().slice(0, 16);
}
