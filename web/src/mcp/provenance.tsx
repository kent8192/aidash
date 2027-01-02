import { PlugZap } from "lucide-react";
import type { McpClientProvenance } from "../api/types";
import { Badge } from "../components/ui/badge";
import { useI18n } from "../ui";
import { describeProvenance } from "./provenance-model";

/** Displays MCP client provenance (`via <client_name>`) and optional answer source badge. */
export const McpProvenance = ({
  provenance,
}: {
  provenance: McpClientProvenance | null | undefined;
}) => {
  const { locale } = useI18n();
  const summary = describeProvenance(provenance, locale);
  if (!summary) return null;
  return (
    <span className="inline-flex min-w-0 max-w-full flex-wrap items-center gap-1.5">
      <Badge variant="outline" title={summary.clientId} className="max-w-full">
        <PlugZap aria-hidden className="size-3 shrink-0 text-faint" />
        <span className="truncate">{summary.viaLabel}</span>
      </Badge>
      {summary.answerSource && (
        <Badge tone={summary.answerSource.tone}>
          {summary.answerSource.label}
        </Badge>
      )}
    </span>
  );
};
