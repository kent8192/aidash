import { apiFetch } from "../transport";
import type { TaskModelFields } from "../task-model";
import type { DutyDraft, DutyDraftRequest } from "./duty-draft";
import type { OpenTrialInput } from "./trial";
import type {
  AppPlacement,
  AppTicketResponse,
  PlacementAuditEntry,
  PlacementScope,
  ServingVersion,
  TenantAppSummary,
  ViewerRestriction,
} from "./model";

export type CreatePlacementInput = {
  app_id: string;
  scope: PlacementScope;
  node?: string | null;
  allowed_nodes?: string[];
  name: string;
  settings: Record<string, unknown>;
  viewer_restriction: ViewerRestriction | null;
};

export type UpdatePlacementInput = {
  name?: string;
  allowed_nodes?: string[];
  settings?: Record<string, unknown>;
  viewer_restriction?: ViewerRestriction | null;
  expected_revision?: number;
};

function withNodeQuery(path: string, node?: string): string {
  if (!node) return path;
  const params = new URLSearchParams({ node });
  return `${path}?${params.toString()}`;
}

export function listTenantApps(
  node?: string,
  signal?: AbortSignal,
): Promise<TenantAppSummary[]> {
  return apiFetch<TenantAppSummary[]>(withNodeQuery("/api/tenant-apps", node), {
    signal,
  });
}

export function getTenantApp(
  appId: string,
  signal?: AbortSignal,
): Promise<TenantAppSummary> {
  return apiFetch<TenantAppSummary>(
    `/api/tenant-apps/${encodeURIComponent(appId)}`,
    { signal },
  );
}

export function selectServingVersion(
  appId: string,
  version: string,
): Promise<ServingVersion> {
  return apiFetch<ServingVersion>(
    `/api/tenant-apps/${encodeURIComponent(appId)}/serving-version`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ version }),
    },
  );
}

/** Opens a version that is not in service, read-only, for this person alone. */
export function openAppTrial(
  appId: string,
  version: string,
  input: OpenTrialInput,
): Promise<AppPlacement> {
  return apiFetch<AppPlacement>(
    `/api/tenant-apps/${encodeURIComponent(appId)}/versions/${encodeURIComponent(version)}/trial`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    },
  );
}

export function withdrawAppVersion(
  appId: string,
  version: string,
  reason?: string,
): Promise<void> {
  return apiFetch<void>(
    `/api/tenant-apps/${encodeURIComponent(appId)}/versions/${encodeURIComponent(version)}/withdraw`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ reason: reason?.trim() || undefined }),
    },
  );
}

/** Publishes one of the Tenant's app versions, shared with this Tenant alone. */
export function publishAppVersion(
  appId: string,
  version: string,
  input: { author: string; customizable: boolean; idempotency_key: string },
): Promise<{ key: string; digest: string }> {
  return apiFetch(
    `/api/tenant-apps/${encodeURIComponent(appId)}/versions/${encodeURIComponent(version)}/publish`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    },
  );
}

/** Takes a Marketplace app into the Tenant, where it waits for approval. */
export function takeInAppListing(
  key: string,
  digest: string,
): Promise<TenantAppSummary> {
  return apiFetch<TenantAppSummary>(
    `/api/marketplace/packages/${encodeURIComponent(key)}/app`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ digest }),
    },
  );
}

export function setAppAlwaysOn(
  appId: string,
  alwaysOn: boolean,
): Promise<ServingVersion> {
  return apiFetch<ServingVersion>(
    `/api/tenant-apps/${encodeURIComponent(appId)}/always-on`,
    {
      method: "PATCH",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ always_on: alwaysOn }),
    },
  );
}

export function installMarketplaceAppFile(
  file: File,
): Promise<TenantAppSummary> {
  const form = new FormData();
  form.set("package", file);
  return apiFetch<TenantAppSummary>("/api/tenant-apps/install", {
    method: "POST",
    body: form,
  });
}

export function listAppPlacements(
  node?: string,
  signal?: AbortSignal,
): Promise<AppPlacement[]> {
  return apiFetch<AppPlacement[]>(withNodeQuery("/api/app-placements", node), {
    signal,
  });
}

export function getAppPlacement(
  placementId: string,
  signal?: AbortSignal,
): Promise<AppPlacement> {
  return apiFetch<AppPlacement>(
    `/api/app-placements/${encodeURIComponent(placementId)}`,
    { signal },
  );
}

export function createAppPlacement(
  input: CreatePlacementInput,
): Promise<AppPlacement> {
  return apiFetch<AppPlacement>("/api/app-placements", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  });
}

export function updateAppPlacement(
  placementId: string,
  input: UpdatePlacementInput,
): Promise<AppPlacement> {
  return apiFetch<AppPlacement>(
    `/api/app-placements/${encodeURIComponent(placementId)}`,
    {
      method: "PATCH",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
    },
  );
}

export function deleteAppPlacement(placementId: string): Promise<void> {
  return apiFetch<void>(
    `/api/app-placements/${encodeURIComponent(placementId)}`,
    { method: "DELETE" },
  );
}

export function listPlacementAudit(
  placementId: string,
  signal?: AbortSignal,
): Promise<PlacementAuditEntry[]> {
  return apiFetch<PlacementAuditEntry[]>(
    `/api/app-placements/${encodeURIComponent(placementId)}/audit`,
    { signal },
  );
}

export function issueAppPlacementTicket(
  placementId: string,
  options?: { subPath?: string; signal?: AbortSignal },
): Promise<AppTicketResponse> {
  return apiFetch<AppTicketResponse>(
    `/api/app-placements/${encodeURIComponent(placementId)}/ticket`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ path: options?.subPath ?? "/" }),
      signal: options?.signal,
    },
  );
}

export function pinAppPlacement(placementId: string): Promise<AppPlacement> {
  return apiFetch<AppPlacement>(
    `/api/app-placements/${encodeURIComponent(placementId)}/pin`,
    { method: "POST" },
  );
}

export function unpinAppPlacement(placementId: string): Promise<AppPlacement> {
  return apiFetch<AppPlacement>(
    `/api/app-placements/${encodeURIComponent(placementId)}/pin`,
    { method: "DELETE" },
  );
}

/** Asks the server to pre-warm Pods for apps opened in the last 7 days. */
export function warmAppPlacements(node?: string): Promise<void> {
  return apiFetch<void>(withNodeQuery("/api/app-placements/warm", node), {
    method: "POST",
  });
}

/** The Duty an app's template makes with these blanks. Nothing is stored. */
export function draftAppDuty(
  placementId: string,
  request: DutyDraftRequest,
): Promise<DutyDraft> {
  return apiFetch<DutyDraft>(
    `/api/app-placements/${encodeURIComponent(placementId)}/duty-drafts`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    },
  );
}

/** Creates the Duty the person read, with its triggers, as themselves. */
export function createAppDuty(
  placementId: string,
  request: {
    draft: DutyDraftRequest;
    digest: string;
    agent: { id: string; version: string };
    idempotency_key?: string;
  } & TaskModelFields,
): Promise<{ duty_id: string; thread_id: string }> {
  return apiFetch(
    `/api/app-placements/${encodeURIComponent(placementId)}/duties`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    },
  );
}
