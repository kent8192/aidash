/** The only module that knows about Tauri. Shared screens use this adapter. */
export type ConnectionProfile = { id: string; name: string; origin: string };
export type DesktopSettings = {
  profiles: ConnectionProfile[];
  selected: string | null;
};
export type DesktopAccess = { access_token: string; expires_in: number };
export type DesktopPlanListener = { id: string; port: number };
export const desktopAvailable = () => "__TAURI_INTERNALS__" in window;
async function command<T>(
  name: string,
  args?: Record<string, unknown>,
): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(name, args);
}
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
  externalAgentSignInWait: (
    id: string,
    harness: string,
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
  openRemotePreview: (run: string, target: Record<string, unknown>) =>
    command<void>("open_remote_preview", { run, target }),
};
