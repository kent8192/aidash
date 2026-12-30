import { Cpu } from "lucide-react";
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
export function useEngineName(): (kind: EngineKind) => string {
  const copy = useCopy(text);
  return (kind) =>
    kind === "internal_model" ? copy.internal : harnessNames[kind];
}

/**
 * The mark of the engine behind an Agent or a Run. It is decoration, so the
 * name has to stand beside it or in the label around it.
 */
export function EngineMark({
  kind,
  provider,
  className,
}: {
  kind: EngineKind;
  /** The provider of an internal Model, where it is known. */
  provider?: string;
  className?: string;
}) {
  if (kind !== "internal_model")
    return (
      <ProviderMark
        provider={harnessProviders[kind][0]}
        className={className}
      />
    );
  if (provider)
    return <ProviderMark provider={provider} className={className} />;
  return (
    <Cpu
      aria-hidden
      className={cn("size-4 shrink-0 text-muted-foreground", className)}
    />
  );
}
