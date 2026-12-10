import { countdown, errorCode, secondsLeft } from "./browser-handover-model";

export const EXTERNAL_AGENT_SIGN_IN = "EXTERNAL_AGENT_SIGN_IN";
export const SIGN_IN_SECONDS = 1800;

export type ExternalAgentHarness = "codex" | "claude_code" | "antigravity";

export type ExternalAgentSignInPrompt = {
  reason: string;
  run_id: string;
  harness: ExternalAgentHarness;
  external_agent_operation: string;
  external_agent_job: string;
};

export type ExternalAgentSignInChallenge = {
  flow: "loopback_redirect";
  harness: ExternalAgentHarness;
  authorization_url: string;
  callback_host: "localhost" | "127.0.0.1";
  callback_port: number;
  callback_path: string;
};

export function parseExternalAgentSignIn(
  prompt: string,
): ExternalAgentSignInPrompt | null {
  try {
    const value: unknown = JSON.parse(prompt);
    if (!value || typeof value !== "object") return null;
    const record = value as Record<string, unknown>;
    if (
      typeof record.reason !== "string" ||
      typeof record.run_id !== "string" ||
      (record.harness !== "codex" &&
        record.harness !== "claude_code" &&
        record.harness !== "antigravity") ||
      typeof record.external_agent_operation !== "string" ||
      typeof record.external_agent_job !== "string"
    ) {
      return null;
    }
    return {
      reason: record.reason,
      run_id: record.run_id,
      harness: record.harness,
      external_agent_operation: record.external_agent_operation,
      external_agent_job: record.external_agent_job,
    };
  } catch {
    return null;
  }
}

export function externalAgentSignInText(request: {
  kind: string;
  prompt: string;
}): string {
  if (request.kind !== EXTERNAL_AGENT_SIGN_IN) return request.prompt;
  return parseExternalAgentSignIn(request.prompt)?.reason ?? "";
}

const ERROR_KEYS: Record<string, string> = {
  EXTERNAL_AGENT_SIGN_IN_ANSWERED: "externalAgentSignInAnswered",
  EXTERNAL_AGENT_SIGN_IN_EXPIRED: "externalAgentSignInExpired",
  EXTERNAL_AGENT_SIGN_IN_ALREADY_DELIVERED: "externalAgentSignInDelivered",
  EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE: "externalAgentSignInUnavailable",
};

export function externalAgentSignInErrorKey(
  status: number | undefined,
  code: string | undefined,
): string {
  if (code && ERROR_KEYS[code]) return ERROR_KEYS[code];
  if (status === 400) return "externalAgentSignInInvalidCallback";
  if (status === 403) return "externalAgentSignInNotYou";
  if (status === 404) return "externalAgentSignInMissing";
  return "externalAgentSignInFailed";
}

export { countdown, errorCode, secondsLeft };
