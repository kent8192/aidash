import type { McpAnswerSource, McpClientProvenance } from "../api/types.ts";
import type { Locale, StatusTone } from "../ui.tsx";

export type ProvenanceSummary = {
  clientId: string;
  clientName: string;
  viaLabel: string;
  answerSource: {
    source: McpAnswerSource;
    label: string;
    tone: StatusTone;
  } | null;
};

export const mcpProvenanceStrings: Record<
  Locale,
  {
    viaClient: (name: string) => string;
    answerSource: Record<McpAnswerSource, string>;
  }
> = {
  "en-US": {
    viaClient: (name) => `via ${name}`,
    answerSource: {
      human_dialog: "Answered in client dialog",
      model_tool: "Answered by client model",
    },
  },
  "ja-JP": {
    viaClient: (name) => `${name} 経由`,
    answerSource: {
      human_dialog: "クライアントのダイアログで回答",
      model_tool: "クライアントのAIがツールで回答",
    },
  },
};

export const answerSourceTone = (source: McpAnswerSource): StatusTone => {
  switch (source) {
    case "human_dialog":
      return "brand";
    case "model_tool":
      return "warning";
    default: {
      const _exhaustive: never = source;
      return _exhaustive;
    }
  }
};

/** Formats MCP client attribution and answer source for a Task, Message, or Consent. */
export const describeProvenance = (
  provenance: McpClientProvenance | null | undefined,
  locale: Locale,
): ProvenanceSummary | null => {
  if (!provenance) return null;
  const clientName = provenance.client_name.trim();
  if (!clientName) return null;
  const strings = mcpProvenanceStrings[locale];
  const source = provenance.answer_source ?? null;
  return {
    clientId: provenance.client_id,
    clientName,
    viaLabel: strings.viaClient(clientName),
    answerSource: source
      ? {
          source,
          label: strings.answerSource[source],
          tone: answerSourceTone(source),
        }
      : null,
  };
};
