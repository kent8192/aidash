import type { Locale } from "./ui.tsx";

const NANOCREDITS = 1_000_000_000;

/** Credits with enough digits to tell two small charges apart. */
export function formatCredits(nanocredits: number, locale: Locale): string {
  const credits = nanocredits / NANOCREDITS;
  const digits = Math.abs(credits) >= 1 || credits === 0 ? 2 : 4;
  return new Intl.NumberFormat(locale, {
    minimumFractionDigits: 2,
    maximumFractionDigits: digits,
  }).format(credits);
}
/** Nanocredits of a form value; `null` when it is empty. */
export function parseCredits(value: string): number | null {
  if (!value.trim()) return null;
  const nanocredits = Math.round(Number(value) * NANOCREDITS);
  if (!Number.isSafeInteger(nanocredits) || nanocredits < 0)
    throw new RangeError("Enter an amount of credits, zero or more");
  return nanocredits;
}
export function creditsInput(nanocredits: number | null): string {
  return nanocredits === null ? "" : String(nanocredits / NANOCREDITS);
}
export function formatDateTime(value: string, locale: Locale): string {
  return new Date(value).toLocaleString(locale, {
    dateStyle: "medium",
    timeStyle: "short",
  });
}
export function formatDate(value: string, locale: Locale): string {
  return new Date(value).toLocaleDateString(locale, { dateStyle: "medium" });
}
/** The month of a `YYYY-MM` key, such as "December 2026". */
export function formatMonth(month: string, locale: Locale): string {
  return new Date(`${month}-01T00:00:00Z`).toLocaleDateString(locale, {
    year: "numeric",
    month: "long",
    timeZone: "UTC",
  });
}
const units = [
  ["day", 86_400_000],
  ["hour", 3_600_000],
  ["minute", 60_000],
] as const;
/** "3 minutes ago", or "in 2 hours" for a time still to come. */
export function formatRelative(
  value: string,
  now: number,
  locale: Locale,
): string {
  const distance = Date.parse(value) - now;
  const format = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
  for (const [unit, length] of units)
    if (Math.abs(distance) >= length)
      return format.format(Math.trunc(distance / length), unit);
  return format.format(0, "minute");
}
const lengths = [
  ["day", 86_400],
  ["hour", 3_600],
  ["minute", 60],
  ["second", 1],
] as const;
/** A gap such as "2 hours", in the largest unit that leaves no fraction. */
export function formatGap(seconds: number, locale: Locale): string {
  const [unit, length] =
    lengths.find(([, size]) => seconds % size === 0) ??
    (["second", 1] as const);
  return new Intl.NumberFormat(locale, {
    style: "unit",
    unit,
    unitDisplay: "long",
  }).format(seconds / length);
}
/** A countdown such as `4:05`; it stops at zero. */
export function formatCountdown(milliseconds: number): string {
  const seconds = Math.max(0, Math.ceil(milliseconds / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}
/** A number of hours, minutes or seconds, such as `12s` or `12秒`. */
export function formatTime(
  value: number,
  unit: "hour" | "minute" | "second",
  locale: Locale,
): string {
  return new Intl.NumberFormat(locale, {
    style: "unit",
    unit,
    // The narrow form of Japanese is written in Latin letters.
    unitDisplay: locale === "ja-JP" ? "short" : "narrow",
    maximumFractionDigits: 1,
  })
    .format(value)
    .replace(/\s/g, "");
}
/** How long something took, such as `0.4s`, `12s` or `3m 20s`. */
export function formatDuration(milliseconds: number, locale: Locale): string {
  const part = (value: number, unit: "hour" | "minute" | "second") =>
    formatTime(value, unit, locale);
  const gap = locale === "ja-JP" ? "" : " ";
  if (milliseconds < 9_950) return part(milliseconds / 1000, "second");
  const seconds = Math.round(milliseconds / 1000);
  const minutes = Math.floor(seconds / 60);
  if (minutes === 0) return part(seconds, "second");
  return minutes < 60
    ? part(minutes, "minute") + gap + part(seconds % 60, "second")
    : part(Math.floor(minutes / 60), "hour") +
        gap +
        part(minutes % 60, "minute");
}
export function formatBytes(bytes: number, locale: Locale): string {
  const steps = ["byte", "kilobyte", "megabyte", "gigabyte"] as const;
  let value = bytes;
  let step = 0;
  while (value >= 1000 && step < steps.length - 1) {
    value /= 1000;
    step += 1;
  }
  return new Intl.NumberFormat(locale, {
    style: "unit",
    unit: steps[step],
    unitDisplay: "narrow",
    maximumFractionDigits: value < 10 && step > 0 ? 1 : 0,
  }).format(value);
}
const NAMES_SHOWN = 3;
/** Names the way a sentence lists them; `more` counts what is left out. */
export function formatNames(
  names: readonly string[],
  locale: Locale,
  more: (count: number) => string,
): string {
  const left = names.length - NAMES_SHOWN;
  const shown = left > 0 ? [...names.slice(0, NAMES_SHOWN), more(left)] : names;
  return new Intl.ListFormat(locale, { type: "conjunction" }).format(shown);
}
/** The first block of a UUID, enough to tell apart the ids on one screen. */
export function shortId(id: string): string {
  return id.slice(0, 8);
}
/**
 * The name behind an id. Only a list that arrived can tell that an entry is
 * gone; without the list nobody knows.
 */
export function nameIn<T extends { id: string }>(
  list: readonly T[] | undefined,
  id: string | null,
  nameOf: (entry: T) => string,
  gone: string,
): string {
  if (!list) return "…";
  const entry = list.find((candidate) => candidate.id === id);
  return entry ? nameOf(entry) : gone;
}
