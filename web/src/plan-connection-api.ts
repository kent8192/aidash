import type { Model } from "./api/types";

export type PlanConnection = {
  state: "active" | "needs_reconnection" | "ineligible";
  revision: number;
};
export type PlanConnectionStatus = {
  enabled: boolean;
  /** Why this installation cannot offer Plan Connections at all. */
  unavailable: "needs_postgres_secret_store" | "forbidden_by_deployment" | null;
  connection: PlanConnection | null;
};
export type PlanAuthorizationStarted = {
  attempt_id: string;
  authorization_url: string;
  redirect_uri: string;
  expires_at: string;
  /** Whether the server itself receives the browser's callback. */
  listening: boolean;
};
export type PlanAuthorizationCompleted = {
  outcome:
    | "connected"
    | "reconnected"
    | "denied"
    | "plan_usage_not_granted"
    | "failed";
  connection: PlanConnection | null;
};
export type PlanAuthorizationReceived = {
  completed: PlanAuthorizationCompleted | null;
};
export type PlanDisconnection = {
  /** Whether the provider confirmed that it revoked the grant. */
  revoked: boolean;
};

/**
 * The signed-in person's own ChatGPT Plan in their Personal Workspace. Each
 * build owns this adapter, because hosted builds offer no Plan Connection.
 */
export interface PlanConnectionApi {
  status(
    workspace: string,
    options?: RequestInit,
  ): Promise<PlanConnectionStatus>;
  start(
    workspace: string,
    input: { port?: number },
    options?: RequestInit,
  ): Promise<PlanAuthorizationStarted>;
  complete(
    workspace: string,
    input: { callback_url: string; attempt_id?: string },
    options?: RequestInit,
  ): Promise<PlanAuthorizationCompleted>;
  /** Without a receipt this only checks whether the attempt is pending. */
  received(
    workspace: string,
    input: { attempt_id: string; receipt?: string },
    options?: RequestInit,
  ): Promise<PlanAuthorizationReceived>;
  disconnect(
    workspace: string,
    input: { expected_revision: number },
    options?: RequestInit,
  ): Promise<PlanDisconnection>;
  models(workspace: string, options?: RequestInit): Promise<Model[]>;
}
