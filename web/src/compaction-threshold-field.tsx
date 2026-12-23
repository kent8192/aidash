import { useEffect, useRef, useState } from "react";
import { Alert, Hint } from "./components/patterns";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import {
  compactionThresholdValidation,
  resolvedCompactionThreshold,
  type CompactionThresholdMode,
} from "./task-model";
import { Field, useI18n } from "./ui";

export function formatThresholdError(
  error: "invalid" | "exceeds_window" | null,
  contextWindow: number | null,
  t: (key: string) => string,
  locale: string,
): string | null {
  if (error === "invalid") return t("modelCompactionThresholdInvalid");
  if (error === "exceeds_window" && contextWindow !== null) {
    return t("modelCompactionThresholdExceedsWindow").replace(
      "{window}",
      contextWindow.toLocaleString(locale),
    );
  }
  return null;
}

export function CompactionThresholdField({
  contextWindow,
}: {
  contextWindow: number | null;
}) {
  const { t, locale } = useI18n();
  const [mode, setMode] = useState<CompactionThresholdMode>("auto");
  const [customRaw, setCustomRaw] = useState("");
  const [attempted, setAttempted] = useState(false);
  const customInputRef = useRef<HTMLInputElement>(null);

  const validation = compactionThresholdValidation(
    mode,
    customRaw,
    contextWindow,
  );
  const errorMessage = formatThresholdError(
    validation.error,
    contextWindow,
    t,
    locale,
  );
  const showError =
    mode === "custom" &&
    errorMessage !== null &&
    (customRaw.trim() !== "" || attempted);
  const resolved = resolvedCompactionThreshold(mode, customRaw, contextWindow);

  useEffect(() => {
    if (mode === "custom") {
      customInputRef.current?.setCustomValidity(errorMessage ?? "");
    }
  }, [errorMessage, mode]);

  return (
    <div className="grid min-w-0 gap-2">
      <Field label={t("modelCompactionThreshold")}>
        <NativeSelect
          name="compaction_threshold_mode"
          value={mode}
          onChange={(event) => {
            setMode(event.target.value as CompactionThresholdMode);
            setAttempted(false);
          }}
        >
          <option value="auto">{t("modelCompactionThresholdAuto")}</option>
          <option value="maximum">
            {t("modelCompactionThresholdMaximum")}
          </option>
          <option value="custom">{t("modelCompactionThresholdCustom")}</option>
        </NativeSelect>
      </Field>
      {mode === "custom" && (
        <Field label={t("modelCompactionThresholdCustomTokens")}>
          <Input
            ref={customInputRef}
            name="compaction_threshold_custom"
            type="number"
            min={1}
            step={1}
            required
            aria-invalid={showError || undefined}
            value={customRaw}
            onChange={(event) => setCustomRaw(event.target.value)}
            onInvalid={() => setAttempted(true)}
          />
        </Field>
      )}
      {showError && <Alert>{errorMessage}</Alert>}
      <Hint role="status">
        {t("modelCompactionThresholdResolved")}{" "}
        {resolved !== null ? (
          <span className="font-mono tabular">
            {resolved.toLocaleString(locale)}
          </span>
        ) : mode === "auto" ? (
          t("modelCompactionThresholdResolvedAutoPending")
        ) : (
          <span className="font-mono tabular">—</span>
        )}
      </Hint>
      <Hint>{t("modelCompactionThresholdHelp")}</Hint>
    </div>
  );
}
