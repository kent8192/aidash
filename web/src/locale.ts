import type { Locale } from "./ui";

const KEY = "aidash-locale";

/** The language chosen in this browser, also for what speaks outside React. */
export function storedLocale(): Locale {
  return localStorage.getItem(KEY) === "en-US" ? "en-US" : "ja-JP";
}
export function storeLocale(locale: Locale): void {
  localStorage.setItem(KEY, locale);
}
