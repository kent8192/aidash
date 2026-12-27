import { Disclosure, Hint, Notice } from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { useI18n } from "../ui";
import { tenantAppsCopy } from "./copy";
import {
  groupDeclaredEffects,
  hasWriteEffect,
  type BundledScriptTool,
  type GroupedDeclaredEffects,
} from "./model";

function EffectChips({
  label,
  values,
  tone = "neutral",
}: {
  label: string;
  values: readonly string[];
  tone?: "neutral" | "warning" | "brand" | "danger" | "success";
}) {
  if (values.length === 0) return null;
  return (
    <div className="grid min-w-0 gap-1 sm:grid-cols-[minmax(8rem,max-content)_minmax(0,1fr)] sm:items-center sm:gap-3">
      <dt className="text-xs text-faint">{label}</dt>
      <dd className="flex min-w-0 flex-wrap gap-1.5">
        {values.map((value) => (
          <Badge
            key={value}
            tone={value === "records:write" ? "warning" : tone}
            className="font-mono"
          >
            {value}
          </Badge>
        ))}
      </dd>
    </div>
  );
}

function EffectsGroupRows({
  grouped,
  copy,
}: {
  grouped: GroupedDeclaredEffects;
  copy: (typeof tenantAppsCopy)["ja-JP"] | (typeof tenantAppsCopy)["en-US"];
}) {
  const empty =
    grouped.records.length === 0 &&
    grouped.aidashData.length === 0 &&
    !grouped.notify &&
    grouped.events.length === 0 &&
    grouped.external.length === 0 &&
    grouped.models.length === 0 &&
    grouped.agents.length === 0 &&
    grouped.other.length === 0;

  if (empty) {
    return <Hint>{copy.effectsNone}</Hint>;
  }

  return (
    <dl className="grid min-w-0 gap-2">
      <EffectChips label={copy.effectsRecords} values={grouped.records} />
      <EffectChips
        label={copy.effectsAidashData}
        values={grouped.aidashData}
        tone="brand"
      />
      {grouped.notify && (
        <div className="grid min-w-0 gap-1 sm:grid-cols-[minmax(8rem,max-content)_minmax(0,1fr)] sm:items-center sm:gap-3">
          <dt className="text-xs text-faint">{copy.effectsNotify}</dt>
          <dd className="flex min-w-0 flex-wrap items-center gap-2">
            <Badge tone="neutral" className="font-mono">
              notify
            </Badge>
            <span className="text-xs text-muted-foreground">
              {copy.effectsNotifyHint}
            </span>
          </dd>
        </div>
      )}
      <EffectChips
        label={copy.effectsEvents}
        values={grouped.events}
        tone="warning"
      />
      <EffectChips
        label={copy.effectsExternal}
        values={grouped.external}
        tone="warning"
      />
      <EffectChips label={copy.effectsModels} values={grouped.models} />
      <EffectChips label={copy.effectsAgents} values={grouped.agents} />
      <EffectChips
        label={copy.effectsOther}
        values={grouped.other}
        tone="warning"
      />
    </dl>
  );
}

/**
 * Reusable summary of unified Declared Effects (#1866 decision 17) plus
 * bundled Script tools (#1657 decisions 30-32) for Approval Review and
 * Settings -> Apps.
 */
export function AppDeclaredEffects({
  appId,
  declaredEffects,
  bundledTools = [],
  compact = false,
}: {
  appId?: string;
  declaredEffects: readonly string[];
  bundledTools?: readonly BundledScriptTool[];
  compact?: boolean;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const grouped = groupDeclaredEffects(declaredEffects, bundledTools, appId);
  const writes = hasWriteEffect(grouped);

  return (
    <section
      aria-label={copy.effectsTitle}
      className={
        compact
          ? "grid min-w-0 gap-2 rounded-md border border-border bg-surface px-3 py-2.5"
          : "grid min-w-0 gap-3 rounded-md border border-border bg-surface p-3.5"
      }
    >
      <div className="flex flex-wrap items-center gap-2">
        <h4 className="text-xs font-semibold text-foreground">
          {copy.effectsTitle}
        </h4>
        <Badge tone={writes ? "warning" : "success"}>
          {writes ? copy.effectsReadWrite : copy.effectsReadOnly}
        </Badge>
      </div>

      <EffectsGroupRows grouped={grouped} copy={copy} />

      {grouped.bundledTools.length > 0 && (
        <div className="grid min-w-0 gap-2 border-t border-border pt-2.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-xs font-medium text-foreground">
              {copy.effectsBundledTools} ({grouped.bundledTools.length})
            </span>
          </div>
          <Hint>{copy.effectsBundledToolsHint}</Hint>
          <ul className="grid min-w-0 gap-2">
            {grouped.bundledTools.map((tool) => (
              <li
                key={tool.qualifiedName}
                className="grid min-w-0 gap-1.5 rounded-md border border-border bg-raised/60 px-2.5 py-2"
              >
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-xs font-medium text-foreground">
                    {tool.qualifiedName}
                  </span>
                  {tool.runtime && (
                    <Badge tone="neutral" className="font-mono">
                      {tool.runtime}
                    </Badge>
                  )}
                  <Badge
                    tone={hasWriteEffect(tool.effects) ? "warning" : "success"}
                  >
                    {hasWriteEffect(tool.effects)
                      ? copy.effectsReadWrite
                      : copy.effectsReadOnly}
                  </Badge>
                </div>
                {compact ? (
                  <Disclosure summary={copy.effectsTitle}>
                    <EffectsGroupRows grouped={tool.effects} copy={copy} />
                  </Disclosure>
                ) : (
                  <EffectsGroupRows grouped={tool.effects} copy={copy} />
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      {!compact && <Notice tone="info">{copy.effectsBudgetHint}</Notice>}
    </section>
  );
}
