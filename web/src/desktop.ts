import type { AgentHarness } from "./api/types";
import { explainNative } from "./desktop-errors";
import { storedLocale } from "./locale";

/** The only module that knows about Tauri. Shared screens use this adapter. */
export type ConnectionProfile = { id: string; name: string; origin: string };
export type DesktopSettings = {
  profiles: ConnectionProfile[];
  selected: string | null;
};
export type DesktopAccess = { access_token: string; expires_in: number };
export type DesktopPlanListener = { id: string; port: number };
export const desktopAvailable = () => "__TAURI_INTERNALS__" in window;
const command = async <T>(
  name: string,
  args?: Record<string, unknown>,
): Promise<T> => {
  const { invoke } = await import("@tauri-apps/api/core");
  try {
    return await invoke<T>(name, args);
  } catch (reason) {
    // The native side rejects with a plain text.
    throw new Error(explainNative(String(reason), storedLocale()), {
      cause: reason,
    });
  }
};
export const desktop = {
  settings: () => command<DesktopSettings>("connection_settings"),
  save: (name: string, origin: string) =>
    command<ConnectionProfile>("save_connection", { name, origin }),
  select: (id: string | null) => command<void>("select_connection", { id }),
  remove: (id: string) => command<void>("remove_connection", { id }),
  login: () => command<void>("desktop_login"),
  access: (rejectedToken?: string) =>
    command<DesktopAccess | null>("desktop_access", {
      rejectedToken: rejectedToken ?? null,
    }),
  logout: () => command<void>("desktop_logout"),
  planListen: () => command<DesktopPlanListener>("plan_listen"),
  planWait: (id: string, authorizationUrl: string) =>
    command<string>("plan_wait", { id, authorizationUrl }),
  planCancel: (id: string) => command<void>("plan_cancel", { id }),
  /**
   * Opens the vendor's page and answers with the address the browser was sent
   * back to. It fails when the browser does not open or another program has
   * the port of that address.
   */
  externalAgentSignInWait: (
    id: string,
    harness: AgentHarness,
    authorizationUrl: string,
  ) =>
    command<string>("external_agent_sign_in_wait", {
      id,
      harness,
      authorizationUrl,
    }),
  externalAgentSignInCancel: (id: string) =>
    command<void>("external_agent_sign_in_cancel", { id }),
  openPreviewUrl: (url: string) => command<void>("open_preview_url", { url }),
  /**
   * Puts the number of things that wait on the app's icon and, for what is
   * new, shows a notification of the operating system.
   */
  showWaiting: (
    count: number,
    notice: { title: string; body: string } | null,
  ) => command<void>("show_waiting", { count, notice }),
};
