/** Numbers, dates and durations as a reader sees them. */

import { formatCount, type Lang, type Messages } from "../domain/i18n.ts";

export function formatInTimeZone(
  iso: string | null | undefined,
  timeZone: string,
  locale = "en",
): string {
  if (!iso) return "—";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  try {
    return new Intl.DateTimeFormat(locale || "en", {
      dateStyle: "medium",
      timeStyle: "short",
      timeZone: timeZone || "UTC",
    }).format(date);
  } catch {
    return new Intl.DateTimeFormat("en", {
      dateStyle: "medium",
      timeStyle: "short",
      timeZone: "UTC",
    }).format(date);
  }
}

function signed(delta: number, locale: string): string {
  return `${delta > 0 ? "+" : ""}${formatCount(delta, locale)}`;
}

/** A change for a table cell; a dash when there is nothing to compare. */
export function deltaCell(
  delta: number | null | undefined,
  locale: string,
): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) {
    return "—";
  }
  return signed(delta, locale);
}

/** A change as a phrase; empty when there is nothing to compare. */
export function deltaPhrase(
  delta: number | null | undefined,
  m: Messages,
  locale: string,
  unit = "",
): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) {
    return "";
  }
  if (delta === 0) return m.noChange;
  return m.sincePrev(`${signed(delta, locale)}${unit ? ` ${unit}` : ""}`);
}

export function formatDuration(seconds: number, lang: Lang): string {
  const units =
    lang === "ja"
      ? { s: " 秒", m: " 分", h: " 時間", d: " 日" }
      : { s: "s", m: "m", h: "h", d: "d" };
  if (!Number.isFinite(seconds) || seconds < 0) return `0${units.m}`;
  if (seconds < 60) return `${Math.floor(seconds)}${units.s}`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}${units.m}`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours}${units.h}`;
  return `${Math.floor(hours / 24)}${units.d}`;
}

export function percent(ratio: number | null): string {
  return ratio === null || !Number.isFinite(ratio)
    ? ""
    : ` ${Math.round(Math.abs(ratio) * 100)}%`;
}
