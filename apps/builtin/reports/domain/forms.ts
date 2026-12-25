/** Reads what a form sent, and refuses what no field allows. */

import {
  AGGREGATIONS,
  DIRECTIONS,
  type KpiData,
  PERIODS,
  type PersonInfo,
} from "./logic.ts";
import { conflict, invalid, type Say } from "./refusals.ts";

export function text(form: FormData, name: string): string {
  const value = form.get(name);
  return typeof value === "string" ? value.trim() : "";
}

export function texts(form: FormData, name: string): string[] {
  return [
    ...new Set(
      form
        .getAll(name)
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim()),
    ),
  ];
}

export function requiredText(form: FormData, name: string, label: Say): string {
  const value = text(form, name);
  if (!value) throw invalid((m) => m.fieldRequired(label(m)));
  return value;
}

export function requiredNumber(
  form: FormData,
  name: string,
  label: Say,
): number {
  const value = Number(requiredText(form, name, label));
  if (!Number.isFinite(value)) {
    throw invalid((m) => m.fieldNumber(label(m)));
  }
  return value;
}

/** A field that must hold one of `allowed`; empty means `fallback`. */
export function choice<T extends string>(
  form: FormData,
  name: string,
  label: Say,
  allowed: readonly T[],
  fallback: T,
): T {
  const value = text(form, name) || fallback;
  if (!allowed.includes(value as T))
    throw invalid((m) => m.fieldUnknown(label(m)));
  return value as T;
}

export function paceThreshold(form: FormData, fallback: number): number {
  if (!text(form, "pace_threshold")) return fallback;
  const value = requiredNumber(form, "pace_threshold", (m) => m.fPaceShort);
  if (value <= 0 || value > 1) {
    throw invalid((m) => m.paceRange);
  }
  return value;
}

export function timeZone(form: FormData, fallback: string): string {
  const value = text(form, "time_zone") || fallback;
  try {
    new Intl.DateTimeFormat("en", { timeZone: value });
    return value;
  } catch {
    throw invalid((m) => m.badTimeZone(value));
  }
}

export function deadline(form: FormData): string | null {
  const value = text(form, "deadline");
  if (!value) return null;
  const at = Date.parse(value);
  if (Number.isNaN(at)) throw invalid((m) => m.badDeadline);
  return new Date(at).toISOString();
}

/** A chosen successor must be an active member. */
export function successor(
  form: FormData,
  people: readonly PersonInfo[],
): string | null {
  const id = text(form, "successor_id");
  if (!id) return null;
  if (!people.some((p) => p.id === id && p.kind === "member")) {
    throw invalid((m) => m.badSuccessor(id));
  }
  return id;
}

/** The version the person saw. Acting on another one would act unseen (d9). */
export function requireShownVersion(
  form: FormData,
  record: { version: number },
) {
  if (Number(text(form, "expected_version")) !== record.version) {
    throw conflict((m) => m.changedSince(record.version));
  }
}

export async function readForm(request: Request): Promise<FormData> {
  if (!request.headers.get("content-type")) return new FormData();
  try {
    return await request.formData();
  } catch {
    throw invalid((m) => m.formUnreadable);
  }
}

/** What an indicator means; `current` keeps what the form leaves out. */
export function meaning(
  form: FormData,
  current?: Pick<KpiData, "unit" | "direction" | "period" | "aggregation">,
) {
  return {
    unit: current
      ? text(form, "unit") || current.unit
      : requiredText(form, "unit", (m) => m.fUnit),
    direction: choice(
      form,
      "direction",
      (m) => m.fDirectionShort,
      DIRECTIONS,
      current?.direction ?? "higher_is_better",
    ),
    period: choice(
      form,
      "period",
      (m) => m.fPeriod,
      PERIODS,
      current?.period ?? "month",
    ),
    aggregation: choice(
      form,
      "aggregation",
      (m) => m.fAggregation,
      AGGREGATIONS,
      current?.aggregation ?? "sum",
    ),
  };
}

/** Only what differs, so an unchanged field keeps the writer it had. */
export function changedOnly(
  next: Record<string, unknown>,
  current: Record<string, unknown>,
): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(next).filter(
      ([key, value]) => (current[key] ?? null) !== (value ?? null),
    ),
  );
}
