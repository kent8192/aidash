import { Bot } from "lucide-react";
import type { EngineKind } from "../api/types";
import { ProviderMark } from "../connections/provider-mark";
import { cn } from "../lib/utils";
import { localized, useCopy } from "../ui";
import { harnessNames, harnessProviders } from "./engine";

const text = localized(
  { internal: "Internal Model" },
  { internal: "内部モデル" },
);

/** What people call an engine. */
export const useEngineName = (): ((kind: EngineKind) => string) => {
  const copy = useCopy(text);
  return (kind) =>
    kind === "internal_model" ? copy.internal : harnessNames[kind];
};

/**
 * The mark of the engine behind an Agent or a Run: a robot for Aidash's own
 * Agents whatever Model they use, and otherwise the logo of the vendor. It is
 * decoration, so the name has to stand beside it or in the label around it.
 */
export const EngineMark = ({
  kind,
  className,
}: {
  kind: EngineKind;
  /** Lists pass it for every Agent; a robot looks the same for all of them. */
  provider?: string;
  className?: string;
}) => {
  if (kind === "internal_model")
    return <Bot aria-hidden className={cn("size-4 shrink-0", className)} />;
  return (
    <ProviderMark provider={harnessProviders[kind][0]} className={className} />
  );
};
