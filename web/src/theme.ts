import { useEffect, useState, useSyncExternalStore } from "react";

export type ThemePreference = "dark" | "light" | "system";
export type Theme = "dark" | "light";

const STORAGE_KEY = "aidash-theme";
const query = "(prefers-color-scheme: dark)";

const storedThemePreference = (): ThemePreference => {
  const value = localStorage.getItem(STORAGE_KEY);
  return value === "light" || value === "system" ? value : "dark";
};
const systemPrefersDark = () => window.matchMedia(query).matches;
const resolveTheme = (
  preference: ThemePreference,
  systemDark: boolean,
): Theme => {
  if (preference === "system") return systemDark ? "dark" : "light";
  return preference;
};
export const applyStoredTheme = (): void => {
  document.documentElement.dataset.theme = resolveTheme(
    storedThemePreference(),
    systemPrefersDark(),
  );
};

const subscribeSystemTheme = (onChange: () => void) => {
  const media = window.matchMedia(query);
  media.addEventListener("change", onChange);
  return () => media.removeEventListener("change", onChange);
};

/** Theme preference (dark by default) resolved against the OS setting and applied to <html data-theme>. */
export const useTheme = () => {
  const [preference, setPreference] = useState(storedThemePreference);
  const systemDark = useSyncExternalStore(
    subscribeSystemTheme,
    systemPrefersDark,
  );
  const theme = resolveTheme(preference, systemDark);
  useEffect(() => {
    localStorage.setItem(STORAGE_KEY, preference);
  }, [preference]);
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document
      .querySelector('meta[name="theme-color"]')
      ?.setAttribute("content", theme === "dark" ? "#0d0f12" : "#f3f5f7");
  }, [theme]);
  return { preference, theme, setPreference };
};
