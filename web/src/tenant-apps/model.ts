/** Pure Tenant App types and helpers (zero external dependencies; Node strip-types safe). */
import { type AgentRef, agentChoices } from "../duty-templates-model.ts";

export const APP_IFRAME_SANDBOX =
  "allow-scripts allow-same-origin allow-forms allow-popups allow-downloads";

export const AIDASH_DATA_KINDS = [
  "tasks",
  "runs",
  "drive",
  "people",
  "duties",
  "decisions",
  "spend",
  "settings",
] as const;

export const BRIDGE_OPEN_TARGETS = [
  "card",
  "run",
  "drive_version",
  "duty_template",
  "duty",
  "catalog_request",
] as const;

export const BRIDGE_COOKIE_DROPPED_REASONS = [
  "detected",
  "open_new_tab",
] as const;

export const WITHDRAW_UNAVAILABLE_SECONDS = 60;
export const POD_READY_TIMEOUT_SECONDS = 120;
const MAX_BRIDGE_PATH_LENGTH = 2048;
const MAX_BRIDGE_ID_LENGTH = 512;
const MAX_BRIDGE_PARAMS = 32;
const MAX_BRIDGE_PARAM_VALUE_LENGTH = 1024;

export type AppSource = "builtin" | "marketplace";
export type AidashDataKind = (typeof AIDASH_DATA_KINDS)[number];
export type BridgeOpenTarget = (typeof BRIDGE_OPEN_TARGETS)[number];
export type BridgeCookieDroppedReason =
  (typeof BRIDGE_COOKIE_DROPPED_REASONS)[number];
export type PlacementScope = "node" | "tenant";
export type AppPodStatus =
  | "stopped"
  | "starting"
  | "running"
  | "draining"
  | "withdrawn"
  | "failed";

export type BundledScriptTool = {
  name: string;
  runtime?: "python" | "typescript";
  description?: Record<string, string>;
  declared_effects: string[];
  /** What it may send past its Node once each flow is approved. */
  data_flows?: { read: string[]; to: string; coverage?: string }[];
};

/** The Marketplace Listing an app version was taken from. */
export type AppListingOrigin = {
  key: string;
  repository: string;
  owner_tenant: string;
  package_id: string;
  version: string;
  customizable: boolean;
};

/** A newer version of the app a customized app came from (#1658 d42). */
export type UpstreamUpdate = {
  app_id: string;
  from: string;
  latest: string;
  /** The Listing that offers it, when it is not in the Registry yet. */
  listing?: string | null;
  /** False when its Listing does not allow customization. */
  mergeable: boolean;
};

export type AppVersion = {
  id: string;
  version: string;
  source: AppSource;
  name: Record<string, string>;
  description: Record<string, string>;
  declared_effects: string[];
  bundled_tools: BundledScriptTool[];
  settings_schema: Record<string, unknown> | null;
  approved: boolean;
  approved_at?: string | null;
  withdrawn: boolean;
  withdrawn_at?: string | null;
  created_at: string;
  cdn_urls?: string[];
  listing?: AppListingOrigin | null;
  /** `<app id>@<version>` of the app it was customized from. */
  customized_from?: string | null;
};

export type ServingVersion = {
  app_id: string;
  version: string;
  selected_by?: string | null;
  selected_at?: string | null;
  previous_version?: string | null;
  pod_status: AppPodStatus;
  always_on: boolean;
};

export type ViewerRestriction = {
  subjects: string[];
  groups: string[];
};

export type AppPlacement = {
  id: string;
  app_id: string;
  app_name: Record<string, string>;
  source: AppSource;
  scope: PlacementScope;
  node?: string | null;
  allowed_nodes: string[];
  name: string;
  origin: string;
  settings: Record<string, unknown>;
  viewer_restriction: ViewerRestriction | null;
  pinned: boolean;
  serving_version: string | null;
  pod_status: AppPodStatus;
  last_opened_at?: string | null;
  updated_at: string;
  updated_by?: string | null;
  revision: number;
};

export type PlacementAuditEntry = {
  id: string;
  placement_id: string;
  actor: string;
  changed_at: string;
  summary: string;
  settings_changed: boolean;
  restriction_changed: boolean;
};

export type SettingsValidationError = {
  path: string;
  message: string;
};

export type TenantAppSummary = {
  id: string;
  source: AppSource;
  name: Record<string, string>;
  description: Record<string, string>;
  versions: AppVersion[];
  serving: ServingVersion | null;
  placements: AppPlacement[];
  /** Told to a Tenant Administrator only. */
  upstream_update?: UpstreamUpdate | null;
};

export type AppTicketResponse = {
  url: string;
  origin: string;
  expires_at: string;
  pod_status?: AppPodStatus;
};

export type ParsedAppPath = {
  node: string;
  placementId: string;
  subPath: string;
};

export type BridgeTheme = "dark" | "light";
export type BridgeLocale = "ja-JP" | "en-US";

/** Inbound dashboard -> iframe context message. Intentionally excludes settings. */
export type BridgeContextMessage = {
  type: "aidash:context";
  theme: BridgeTheme;
  locale: BridgeLocale;
  node: string;
  placementId: string;
};

export type BridgeNavigateMessage = {
  type: "aidash:navigate";
  path: string;
};

export type BridgeOpenMessage = {
  type: "aidash:open";
  target: BridgeOpenTarget;
  id: string;
  params?: Record<string, string>;
};
/** A message that opens a page of the dashboard. A Duty template opens a
 *  dialog over the app instead. */
export type BridgeRouteMessage = BridgeOpenMessage & {
  target: Exclude<BridgeOpenTarget, "duty_template">;
};

export function opensPage(
  message: BridgeOpenMessage,
): message is BridgeRouteMessage {
  return message.target !== "duty_template";
}

export type BridgeCookieDroppedMessage = {
  type: "aidash:cookie-dropped";
  reason: BridgeCookieDroppedReason;
  path?: string;
};

export type ValidatedBridgeMessage =
  | BridgeNavigateMessage
  | BridgeOpenMessage
  | BridgeCookieDroppedMessage;

export type BridgeValidationResult =
  | { ok: true; message: ValidatedBridgeMessage }
  | { ok: false; reason: string };

export type GroupedDeclaredEffects = {
  records: string[];
  aidashData: string[];
  notify: boolean;
  events: string[];
  external: string[];
  models: string[];
  agents: string[];
  other: string[];
  bundledTools: Array<{
    name: string;
    qualifiedName: string;
    runtime?: "python" | "typescript";
    effects: GroupedDeclaredEffects;
  }>;
};

export type AppTicketErrorKind =
  | "access_denied"
  | "not_found"
  | "withdrawn"
  | "unavailable"
  | "cookie_dropped"
  | "generic";

function hasControlChars(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function decodeSegment(segment: string): string | null {
  try {
    const decoded = decodeURIComponent(segment);
    if (
      !decoded ||
      decoded === "." ||
      decoded === ".." ||
      hasControlChars(decoded)
    ) {
      return null;
    }
    return decoded;
  } catch {
    return null;
  }
}

/** Validates and normalizes a relative path inside a Tenant App (preserving optional query). */
export function normalizeAppSubPath(raw: string): string | null {
  if (typeof raw !== "string") return null;
  if (raw.length > MAX_BRIDGE_PATH_LENGTH || hasControlChars(raw)) return null;
  if (raw.includes("\\")) return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "/") return "/";
  if (trimmed.startsWith("//")) return null;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmed)) return null;

  const hashIndex = trimmed.indexOf("#");
  const withoutHash = hashIndex >= 0 ? trimmed.slice(0, hashIndex) : trimmed;
  const queryIndex = withoutHash.indexOf("?");
  const rawPath =
    queryIndex >= 0 ? withoutHash.slice(0, queryIndex) : withoutHash;
  const query = queryIndex >= 0 ? withoutHash.slice(queryIndex) : "";

  if (rawPath.startsWith("//")) return null;
  const withLeadingSlash = rawPath.startsWith("/") ? rawPath : `/${rawPath}`;
  const segments = withLeadingSlash.split("/");
  const normalized: string[] = [];

  for (let index = 1; index < segments.length; index += 1) {
    const segment = segments[index];
    if (!segment || segment === ".") continue;
    if (segment === "..") return null;
    try {
      const decoded = decodeURIComponent(segment);
      if (decoded === ".." || decoded.includes("/") || decoded.includes("\\")) {
        return null;
      }
    } catch {
      return null;
    }
    normalized.push(segment);
  }

  const basePath = normalized.length === 0 ? "/" : `/${normalized.join("/")}`;
  return `${basePath}${query}`;
}

/**
 * The one dashboard parameter that holds an app's own query. The dashboard reads
 * other parameters, such as `tenant`, so an app must not be able to set them.
 */
const APP_QUERY = "app_query";

/**
 * Builds the dashboard route `/nodes/<node>/apps/<placement>/<path>`, with the
 * query of `subPath` in `app_query`.
 */
export function buildAppPath(
  node: string,
  placementId: string,
  subPath = "/",
): string {
  if (!node || !node.trim()) {
    throw new Error("Node name is required for an app path");
  }
  if (!placementId || !placementId.trim()) {
    throw new Error("Placement ID is required for an app path");
  }
  const normalized = normalizeAppSubPath(subPath);
  if (normalized === null) {
    throw new Error("Invalid app sub-path");
  }
  const prefix = `/nodes/${encodeURIComponent(node)}/apps/${encodeURIComponent(placementId)}`;
  const cut = normalized.indexOf("?");
  const path = cut < 0 ? normalized : normalized.slice(0, cut);
  const query =
    cut < 0
      ? ""
      : `?${new URLSearchParams({ [APP_QUERY]: normalized.slice(cut) })}`;
  return `${path === "/" ? prefix : `${prefix}${path}`}${query}`;
}

/** Adds the query kept by `buildAppPath` back to the app's own path. */
export function withAppQuery(subPath: string, dashboardSearch: string): string {
  const query = new URLSearchParams(dashboardSearch).get(APP_QUERY);
  if (!query?.startsWith("?")) return subPath;
  return normalizeAppSubPath(`${subPath}${query}`) ?? subPath;
}

/** Parses `/nodes/<node>/apps/<placement>[/<path>]`, returning null if invalid. */
export function parseAppPath(pathname: string): ParsedAppPath | null {
  if (typeof pathname !== "string" || hasControlChars(pathname)) return null;
  if (pathname.includes("\\")) return null;
  const match = /^\/nodes\/([^/]+)\/apps\/([^/]+)(\/.*)?$/.exec(pathname);
  if (!match) return null;
  const node = decodeSegment(match[1]);
  const placementId = decodeSegment(match[2]);
  if (!node || !placementId) return null;
  const rawSubPath = match[3] ?? "/";
  const subPath = normalizeAppSubPath(rawSubPath);
  if (subPath === null) return null;
  return { node, placementId, subPath };
}

/** Checks that an expected origin is a canonical http(s) origin (never null or wildcard). */
export function isValidExpectedOrigin(origin: string): boolean {
  if (
    typeof origin !== "string" ||
    !origin ||
    origin === "*" ||
    origin === "null"
  ) {
    return false;
  }
  try {
    const url = new URL(origin);
    if (url.protocol !== "https:" && url.protocol !== "http:") return false;
    return url.origin === origin;
  } catch {
    return false;
  }
}

/** Ensures a Tenant App runs on a valid origin distinct from the dashboard origin. */
export function isSafeAppOrigin(
  appOrigin: string,
  dashboardOrigin: string,
): boolean {
  return (
    isValidExpectedOrigin(appOrigin) &&
    isValidExpectedOrigin(dashboardOrigin) &&
    appOrigin !== dashboardOrigin
  );
}

/** Builds the inbound `aidash:context` message without any settings payload. */
export function buildBridgeContext(input: {
  theme: BridgeTheme;
  locale: BridgeLocale;
  node: string;
  placementId: string;
}): BridgeContextMessage {
  return {
    type: "aidash:context",
    theme: input.theme === "light" ? "light" : "dark",
    locale: input.locale === "en-US" ? "en-US" : "ja-JP",
    node: String(input.node),
    placementId: String(input.placementId),
  };
}

function isBridgeOpenTarget(value: unknown): value is BridgeOpenTarget {
  return (
    typeof value === "string" &&
    (BRIDGE_OPEN_TARGETS as readonly string[]).includes(value)
  );
}

function isBridgeCookieDroppedReason(
  value: unknown,
): value is BridgeCookieDroppedReason {
  return (
    typeof value === "string" &&
    (BRIDGE_COOKIE_DROPPED_REASONS as readonly string[]).includes(value)
  );
}

const FORBIDDEN_PARAM_KEYS = new Set([
  "__proto__",
  "constructor",
  "prototype",
  "settings",
]);

/** Validates an outbound postMessage from an embedded Tenant App iframe. */
export function validateBridgeMessage(
  event: { origin: string; data: unknown; source?: unknown },
  expectedOrigin: string,
  expectedSource?: unknown,
): BridgeValidationResult {
  if (!isValidExpectedOrigin(expectedOrigin)) {
    return { ok: false, reason: "invalid_expected_origin" };
  }
  if (event.origin !== expectedOrigin) {
    return { ok: false, reason: "origin_mismatch" };
  }
  if (expectedSource !== undefined && event.source !== expectedSource) {
    return { ok: false, reason: "source_mismatch" };
  }
  if (!isPlainObject(event.data)) {
    return { ok: false, reason: "invalid_payload" };
  }
  if (Object.prototype.hasOwnProperty.call(event.data, "settings")) {
    return { ok: false, reason: "settings_forbidden_in_bridge" };
  }

  const messageType = event.data.type;
  if (messageType === "aidash:navigate") {
    if (typeof event.data.path !== "string") {
      return { ok: false, reason: "invalid_path" };
    }
    const normalized = normalizeAppSubPath(event.data.path);
    if (normalized === null) {
      return { ok: false, reason: "unsafe_path" };
    }
    return { ok: true, message: { type: "aidash:navigate", path: normalized } };
  }

  if (messageType === "aidash:open") {
    if (!isBridgeOpenTarget(event.data.target)) {
      return { ok: false, reason: "invalid_open_target" };
    }
    const rawId = event.data.id;
    if (typeof rawId !== "string") {
      return { ok: false, reason: "invalid_open_id" };
    }
    const id = rawId.trim();
    if (
      !id ||
      id.length > MAX_BRIDGE_ID_LENGTH ||
      hasControlChars(id) ||
      id.startsWith("//") ||
      /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(id)
    ) {
      return { ok: false, reason: "invalid_open_id" };
    }
    let cleanParams: Record<string, string> | undefined;
    if (event.data.params !== undefined) {
      if (!isPlainObject(event.data.params)) {
        return { ok: false, reason: "invalid_open_params" };
      }
      const entries = Object.entries(event.data.params);
      if (entries.length > MAX_BRIDGE_PARAMS) {
        return { ok: false, reason: "too_many_open_params" };
      }
      cleanParams = {};
      for (const [key, value] of entries) {
        if (FORBIDDEN_PARAM_KEYS.has(key)) {
          return {
            ok: false,
            reason:
              key === "settings"
                ? "settings_forbidden_in_bridge"
                : "forbidden_param_key",
          };
        }
        if (
          typeof value !== "string" ||
          value.length > MAX_BRIDGE_PARAM_VALUE_LENGTH ||
          hasControlChars(value)
        ) {
          return { ok: false, reason: "invalid_open_param_value" };
        }
        cleanParams[key] = value;
      }
    }
    return {
      ok: true,
      message: cleanParams
        ? {
            type: "aidash:open",
            target: event.data.target,
            id,
            params: cleanParams,
          }
        : { type: "aidash:open", target: event.data.target, id },
    };
  }

  if (messageType === "aidash:cookie-dropped") {
    if (!isBridgeCookieDroppedReason(event.data.reason)) {
      return { ok: false, reason: "invalid_cookie_dropped_reason" };
    }
    if (event.data.path === undefined) {
      return {
        ok: true,
        message: { type: "aidash:cookie-dropped", reason: event.data.reason },
      };
    }
    if (typeof event.data.path !== "string") {
      return { ok: false, reason: "invalid_path" };
    }
    const normalized = normalizeAppSubPath(event.data.path);
    if (normalized === null) {
      return { ok: false, reason: "unsafe_path" };
    }
    return {
      ok: true,
      message: {
        type: "aidash:cookie-dropped",
        reason: event.data.reason,
        path: normalized,
      },
    };
  }

  return { ok: false, reason: "unsupported_message_type" };
}

/**
 * Maps a validated `aidash:open` message into a same-origin dashboard navigation target.
 * A Tenant Placement shows items of many Nodes, so the app names the item's Node in
 * `params.node`; without it, the Node the app is open in is used.
 */
export function buildOpenTargetRoute(
  message: BridgeRouteMessage,
  node: string,
  tenant = "",
): string {
  const params = new URLSearchParams();
  const itemNode = message.params?.node || node;
  if (itemNode) params.set("node", itemNode);
  switch (message.target) {
    case "card":
      params.set("channel", message.id);
      return `/collaboration?${params.toString()}`;
    case "run":
      params.set("focus", message.id);
      return `/collaboration?${params.toString()}`;
    case "drive_version":
      params.set("view", "files");
      params.set("focus", message.id);
      return `/collaboration?${params.toString()}`;
    case "duty":
      params.set("view", "schedules");
      params.set("duty", message.id);
      return `/settings?${params.toString()}`;
    case "catalog_request":
      // The queue opens a request only for the Tenant and Node it belongs to.
      params.set("view", "registry");
      if (tenant) params.set("tenant", tenant);
      params.set("request", message.id);
      return `/settings?${params.toString()}`;
  }
}

function uniqueSorted(values: string[]): string[] {
  return [...new Set(values)].sort((left, right) => left.localeCompare(right));
}

/** Groups unified Declared Effects (#1866 decision 17) and bundled Script tool effects. */
export function groupDeclaredEffects(
  declaredEffects: readonly string[],
  bundledTools: readonly BundledScriptTool[] = [],
  appId?: string,
): GroupedDeclaredEffects {
  const records: string[] = [];
  const aidashData: string[] = [];
  const external: string[] = [];
  const models: string[] = [];
  const agents: string[] = [];
  const other: string[] = [];
  const events: string[] = [];
  let notify = false;

  for (const rawEffect of declaredEffects) {
    const effect = rawEffect.trim();
    if (!effect) continue;
    if (effect === "records:read" || effect === "records:write") {
      records.push(effect);
    } else if (effect === "notify") {
      notify = true;
    } else if (effect.startsWith("events:")) {
      events.push(effect);
    } else if (effect.startsWith("aidash:")) {
      aidashData.push(effect);
    } else if (effect.startsWith("external:")) {
      external.push(effect);
    } else if (effect.startsWith("model:")) {
      models.push(effect);
    } else if (effect.startsWith("agent:")) {
      agents.push(effect);
    } else {
      other.push(effect);
    }
  }

  return {
    records: uniqueSorted(records),
    aidashData: uniqueSorted(aidashData),
    notify,
    events: uniqueSorted(events),
    external: uniqueSorted(external),
    models: uniqueSorted(models),
    agents: uniqueSorted(agents),
    other: uniqueSorted(other),
    bundledTools: bundledTools.map((tool) => ({
      name: tool.name,
      qualifiedName: appId ? `${appId}.${tool.name}` : tool.name,
      runtime: tool.runtime,
      effects: groupDeclaredEffects(tool.declared_effects),
    })),
  };
}

/** The Agents an approver chose, by the place in the app that asks them. */
export type ChosenAgents = Readonly<Record<string, string>>;

/** The places whose Agent the app leaves to its approver and nobody chose yet. */
export function placesToChoose<
  Place extends { id: string; agent?: string | null; kept?: string | null },
>(app: { agents: readonly Place[] }): Place[] {
  return app.agents.filter((place) => !place.agent && !place.kept);
}

/** The names of the Agents an open place may be given: the readable ones that the
 *  Node approves or that are built in. An Agent is chosen by name, so that its
 *  next version serves the app too. */
export function agentsToChoose(
  readable: AgentRef[],
  approvals: Parameters<typeof agentChoices>[1],
  builtIn: readonly string[] = [],
): string[] {
  const names = [
    ...agentChoices(readable, approvals ?? []),
    ...readable.filter((agent) => builtIn.includes(agent.id)),
  ].map((agent) => agent.id);
  return [...new Set(names)].sort((left, right) => left.localeCompare(right));
}

/** Returns the deduplicated union of app and bundled Script tool Declared Effects. */
export function allUnifiedEffects(
  declaredEffects: readonly string[],
  bundledTools: readonly BundledScriptTool[] = [],
): string[] {
  const combined = new Set<string>();
  for (const effect of declaredEffects) {
    const trimmed = effect.trim();
    if (trimmed) combined.add(trimmed);
  }
  for (const tool of bundledTools) {
    for (const effect of tool.declared_effects) {
      const trimmed = effect.trim();
      if (trimmed) combined.add(trimmed);
    }
  }
  return [...combined].sort((left, right) => left.localeCompare(right));
}

/** True when the app or a bundled Script tool may write Records or send events. */
export function hasWriteEffect(grouped: GroupedDeclaredEffects): boolean {
  return (
    grouped.records.includes("records:write") ||
    grouped.events.length > 0 ||
    grouped.bundledTools.some((tool) => hasWriteEffect(tool.effects))
  );
}

/** Checks whether a Placement is visible when viewing the specified Node. */
export function isPlacementAccessibleInNode(
  placement: AppPlacement,
  node: string,
): boolean {
  if (!node) return false;
  if (placement.scope === "node") return placement.node === node;
  return (
    placement.allowed_nodes.length === 0 ||
    placement.allowed_nodes.includes(node)
  );
}

/** Returns Placements ordered by most recent open timestamp. */
export function sortRecentPlacements(
  placements: readonly AppPlacement[],
): AppPlacement[] {
  return [...placements]
    .filter(
      (placement) =>
        typeof placement.last_opened_at === "string" &&
        placement.last_opened_at.length > 0,
    )
    .sort((left, right) => {
      const leftTime = Date.parse(left.last_opened_at ?? "");
      const rightTime = Date.parse(right.last_opened_at ?? "");
      const normalizedLeft = Number.isFinite(leftTime) ? leftTime : 0;
      const normalizedRight = Number.isFinite(rightTime) ? rightTime : 0;
      return normalizedRight - normalizedLeft;
    });
}

/** Extracts structured JSON Schema validation errors returned by the server. */
export function parseSettingsValidationErrors(
  detail: unknown,
): SettingsValidationError[] {
  if (!isPlainObject(detail)) return [];
  const rawList = Array.isArray(detail.errors)
    ? detail.errors
    : Array.isArray(detail.validation_errors)
      ? detail.validation_errors
      : [];
  const result: SettingsValidationError[] = [];
  for (const item of rawList) {
    if (typeof item === "string" && item.trim()) {
      result.push({ path: "/", message: item.trim() });
    } else if (isPlainObject(item) && typeof item.message === "string") {
      result.push({
        path: typeof item.path === "string" && item.path ? item.path : "/",
        message: item.message,
      });
    }
  }
  return result;
}

/** Classifies ticket issuance failures for user-facing fallback states. */
export function appTicketErrorKey(error: unknown): AppTicketErrorKind {
  if (!isPlainObject(error)) return "generic";
  const status = typeof error.status === "number" ? error.status : undefined;
  const detail = isPlainObject(error.detail) ? error.detail : undefined;
  const code = typeof detail?.code === "string" ? detail.code : undefined;

  if (code === "COOKIE_REQUIRED" || code === "EMBEDDED_COOKIE_DROPPED") {
    return "cookie_dropped";
  }
  if (code === "APP_WITHDRAWN" || status === 410) {
    return "withdrawn";
  }
  if (status === 403) return "access_denied";
  if (status === 404) return "not_found";
  if (status === 503) return "unavailable";
  return "generic";
}

/** Only the Tenant's own, uncustomized app is published (#1658 d34). */
export function isPublishable(app: TenantAppSummary, version: AppVersion) {
  return (
    app.source === "marketplace" &&
    !version.withdrawn &&
    !version.listing &&
    !version.customized_from
  );
}
