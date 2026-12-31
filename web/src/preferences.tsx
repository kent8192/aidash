import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import { storedLocale, storeLocale } from "./locale";
import { useTheme } from "./theme";
import { LocaleContext, type Locale } from "./ui";

type Preferences = ReturnType<typeof useTheme> & {
  locale: Locale;
  setLocale: (locale: Locale) => void;
};
const PreferencesContext = createContext<Preferences | null>(null);
export const usePreferences = (): Preferences => {
  const value = useContext(PreferencesContext);
  if (!value) throw new Error("usePreferences needs a PreferencesProvider");
  return value;
};
/** Language and theme of this browser; they hold before and after sign-in. */
export const PreferencesProvider = ({ children }: { children: ReactNode }) => {
  const [locale, setLocale] = useState<Locale>(storedLocale);
  const { preference, theme, setPreference } = useTheme();
  useEffect(() => {
    document.documentElement.lang = locale;
    storeLocale(locale);
  }, [locale]);
  const value = useMemo(
    () => ({ locale, setLocale, preference, theme, setPreference }),
    [locale, preference, theme, setPreference],
  );
  return (
    <PreferencesContext value={value}>
      <LocaleContext value={locale}>{children}</LocaleContext>
    </PreferencesContext>
  );
};
