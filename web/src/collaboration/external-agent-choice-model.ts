/** Requests about external agents that a person answers with one of fixed choices (ADR 0252). */
const CHOICES = {
  external_agent_profile_hold: ["retry", "decline"],
  external_agent_reconciliation: ["retry", "accept_partial", "fail"],
} as const;

type PromptKind = keyof typeof CHOICES;

export type ExternalAgentChoicePrompt = {
  kind: PromptKind;
  harness: string;
  detail: string;
  choices: string[];
};

/** Null for every other request, which keeps its ordinary answer form. */
export function parseExternalAgentChoice(request: {
  kind: string;
  prompt: string;
}): ExternalAgentChoicePrompt | null {
  if (request.kind !== "CONFIRMATION") return null;
  try {
    const value = JSON.parse(request.prompt) as {
      kind?: unknown;
      detail?: unknown;
      choices?: unknown;
      profile?: { harness?: unknown } | null;
    } | null;
    const kind = value?.kind;
    if (
      typeof kind !== "string" ||
      !Object.hasOwn(CHOICES, kind) ||
      !Array.isArray(value?.choices)
    )
      return null;
    const known: readonly string[] = CHOICES[kind as PromptKind];
    const choices = value.choices.filter(
      (choice): choice is string =>
        typeof choice === "string" && known.includes(choice),
    );
    if (!choices.length) return null;
    return {
      kind: kind as PromptKind,
      harness:
        typeof value.profile?.harness === "string" ? value.profile.harness : "",
      detail: typeof value.detail === "string" ? value.detail : "",
      choices,
    };
  } catch {
    return null;
  }
}

/** The locale key of one choice. The same word means different things per kind. */
export function externalAgentChoiceKey(
  kind: PromptKind,
  choice: string,
): string {
  const about =
    kind === "external_agent_profile_hold"
      ? "externalAgentHold"
      : "externalAgentReconcile";
  return `${about}_${choice}`;
}
