/** The native side of the desktop app, for a page in an ordinary browser. */
import type { Page } from "@playwright/test";
import type { DesktopSettings } from "../src/desktop.ts";

type Arguments = Record<string, unknown>;
/** What the page asked of it, and what a test lets it answer. */
export type Native = {
  settings: DesktopSettings;
  asked: { name: string; args: Arguments }[];
  answers: Record<string, (args: Arguments) => unknown>;
};
export const nativeCalls = (native: Native, name: string) =>
  native.asked.filter((command) => command.name === name);

/** Opens every later document of `page` as the app does, at one server. */
export const insideDesktop = async (
  page: Page,
  origin: string,
): Promise<Native> => {
  const home = { id: "home", name: "Home", origin };
  const native: Native = {
    settings: { profiles: [home], selected: home.id },
    asked: [],
    answers: {
      connection_settings: () => native.settings,
      select_connection: ({ id }) => {
        native.settings.selected = id as string | null;
      },
      save_connection: ({ name, origin }) => {
        const saved = {
          id: `server-${native.settings.profiles.length}`,
          name: String(name),
          origin: String(origin),
        };
        native.settings.profiles.push(saved);
        return saved;
      },
      desktop_access: () => ({
        access_token: "aidash_desktop_fixture",
        expires_in: 300,
      }),
      show_waiting: () => null,
      external_agent_sign_in_cancel: () => null,
    },
  };
  await page.exposeFunction("native", (name: string, args: Arguments = {}) => {
    native.asked.push({ name, args });
    try {
      const answer = native.answers[name];
      if (!answer) throw new Error(`Unknown command: ${name}`);
      return { value: answer(args) };
    } catch (error) {
      return { error: (error as Error).message };
    }
  });
  await page.addInitScript(() => {
    const { native } = window as unknown as {
      native: (
        ...command: unknown[]
      ) => Promise<{ value?: unknown; error?: string }>;
    };
    Object.assign(window, {
      __TAURI_INTERNALS__: {
        invoke: async (name: string, args: unknown) => {
          const { value, error } = await native(name, args);
          // Tauri rejects with the plain text of the native error.
          if (error !== undefined) throw error;
          return value;
        },
      },
    });
  });
  return native;
};
