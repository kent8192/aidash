import { useEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Field, useI18n } from "./ui";
import { Hint, Alert, Notice, pairClass } from "./components/patterns";
import { Input } from "./components/ui/input";
import { Badge } from "./components/ui/badge";
import { NativeSelect } from "./components/ui/native-select";
import type { PlanModel } from "./generated/models";
import { contextWindowValidation, parsePositiveInt } from "./task-model";
import { dashboardContext, transportGeneration } from "./transport";
import { planConnectionApi } from "@slots/plan-connections";
import { usePlanConnection } from "./plan-connections";

type WindowPreset = "default" | "maximum" | "custom";

export function PlanModelPicker({
  tenant,
  subject,
  onNameChange,
  onContextWindowChange,
}: {
  tenant: string;
  subject: string;
  onNameChange: (name: string) => void;
  onContextWindowChange?: (contextWindow: number | null) => void;
}) {
  const { t, locale } = useI18n();
  const ja = locale === "ja-JP";
  const status = usePlanConnection(tenant, subject);
  const [chosen, choose] = useState("");
  const [windowState, setWindowState] = useState<{
    slug: string;
    mode: WindowPreset;
    custom: string;
  }>({ slug: "", mode: "default", custom: "" });
  const [windowAttempted, setWindowAttempted] = useState(false);
  const windowInputRef = useRef<HTMLInputElement>(null);
  const usable =
    !status.isError &&
    status.data?.enabled === true &&
    status.data.connection?.state === "active";
  const models = useQuery({
    queryKey: [
      "personal-plan-models",
      tenant,
      subject,
      dashboardContext(),
      transportGeneration(),
      status.data?.connection?.revision,
    ],
    queryFn: ({ signal }) => planConnectionApi.models(tenant, { signal }),
    enabled: usable,
    gcTime: 0,
    retry: false,
  });
  const model: PlanModel | undefined = usable
    ? models.data?.models.find((value) => value.slug === chosen)
    : undefined;
  const maxContextWindow =
    typeof model?.max_context_window === "number" &&
    Number.isSafeInteger(model.max_context_window) &&
    model.max_context_window >= 1
      ? model.max_context_window
      : null;
  const currentMode: WindowPreset =
    windowState.slug === chosen
      ? windowState.mode === "maximum" && maxContextWindow === null
        ? "default"
        : windowState.mode
      : "default";
  const displayedWindow = model
    ? currentMode === "maximum" && maxContextWindow !== null
      ? String(maxContextWindow)
      : currentMode === "custom"
        ? windowState.custom
        : String(model.context_window)
    : windowState.slug === chosen
      ? windowState.custom
      : "";
  const windowValidation = contextWindowValidation(
    displayedWindow,
    model ? maxContextWindow : null,
  );
  const windowError =
    windowValidation.error === "invalid"
      ? t("modelContextWindowInvalid")
      : windowValidation.error === "exceeds_max" && maxContextWindow !== null
        ? t("modelContextWindowExceedsMax").replace(
            "{max}",
            maxContextWindow.toLocaleString(locale),
          )
        : null;
  const showWindowError =
    windowError !== null && (displayedWindow.trim() !== "" || windowAttempted);
  const validContextWindow =
    windowError === null ? windowValidation.value : null;

  useEffect(() => {
    windowInputRef.current?.setCustomValidity(windowError ?? "");
  }, [windowError]);

  useEffect(() => {
    onContextWindowChange?.(validContextWindow);
  }, [validContextWindow, onContextWindowChange]);

  return (
    <>
      <Notice>
        {ja
          ? "登録したモデルも、各 Run を開始した Subject 自身の Plan 接続が必要です。登録によって他の Subject にプランの使用権限を与えることはありません。"
          : "Each Run still needs its initiating subject's own Plan Connection. Registering a model grants no other subject access to your plan."}
      </Notice>
      {(!status.data?.enabled || status.data.connection?.state !== "active") &&
        !status.isPending && (
          <Notice tone="warning">
            <Badge tone="warning">
              {!status.data?.connection
                ? ja
                  ? "未接続"
                  : "Not connected"
                : status.data.connection.state === "needs_reconnection"
                  ? ja
                    ? "再接続が必要"
                    : "Needs reconnection"
                  : status.data.connection.state === "ineligible"
                    ? ja
                      ? "利用条件を確認"
                      : "Check eligibility"
                    : ja
                      ? "Plan 使用は無効"
                      : "Plan usage disabled"}
            </Badge>
            {" · "}
            <a href="/settings?view=planConnections" className="underline">
              {ja
                ? "個人設定で利用可能な ChatGPT Plan を接続してください。"
                : "Connect an eligible ChatGPT plan in personal settings."}
            </a>
          </Notice>
        )}
      {status.data?.enabled === false && (
        <Notice role="status" tone="warning">
          {ja
            ? "この Deployment では Plan モデルを登録できません。Plan 使用を有効にしてから登録してください。"
            : "Plan model registration is disabled on this deployment. Enable plan usage before registering."}
        </Notice>
      )}
      {(status.isError || models.isError) && (
        <Alert>
          {ja
            ? "利用可能な Plan モデルを確認できません。接続状態を確認してください。"
            : "Could not load eligible plan models. Check your connection status."}
        </Alert>
      )}
      <Field label={t("modelId")}>
        <NativeSelect
          name="model_id"
          required
          value={model ? chosen : ""}
          disabled={!usable || !models.data}
          onChange={(event) => {
            const nextSlug = event.target.value;
            const nextModel = models.data?.models.find(
              (value) => value.slug === nextSlug,
            );
            choose(nextSlug);
            setWindowState({
              slug: nextSlug,
              mode: "default",
              custom: nextModel ? String(nextModel.context_window) : "",
            });
            setWindowAttempted(false);
            onNameChange(nextSlug ? `chatgpt-${nextSlug}` : "");
          }}
        >
          <option value="">{t("choose")}</option>
          {usable &&
            models.data?.models.map((value) => (
              <option key={value.slug} value={value.slug}>
                {value.display_name} · {value.slug}
              </option>
            ))}
        </NativeSelect>
      </Field>
      {model?.defaulted && (
        <Notice tone="warning">
          {ja
            ? "プロバイダがコンテキスト上限を返さなかったため、暫定値を表示しています。登録前に確認してください。"
            : "Review the default context window before registering this model."}
        </Notice>
      )}
      {model && maxContextWindow === null && (
        <Notice tone="warning">{t("modelMaxContextWindowUnknown")}</Notice>
      )}
      <Field label={t("modelContextWindowPreset")}>
        <NativeSelect
          name="context_window_preset"
          value={currentMode}
          disabled={!model}
          onChange={(event) => {
            const nextMode = event.target.value as WindowPreset;
            const currentValue =
              currentMode === "maximum" && maxContextWindow !== null
                ? maxContextWindow
                : currentMode === "custom"
                  ? (parsePositiveInt(windowState.custom) ??
                    model?.context_window)
                  : model?.context_window;
            setWindowState({
              slug: chosen,
              mode: nextMode,
              custom:
                nextMode === "custom"
                  ? String(currentValue ?? "")
                  : windowState.custom,
            });
            setWindowAttempted(false);
          }}
        >
          <option value="default">
            {model
              ? `${t("modelContextWindowDefault")} (${model.context_window.toLocaleString(locale)})`
              : t("modelContextWindowDefault")}
          </option>
          {maxContextWindow !== null && (
            <option value="maximum">
              {`${t("modelContextWindowMaximum")} (${maxContextWindow.toLocaleString(locale)})`}
            </option>
          )}
          <option value="custom">{t("modelContextWindowCustom")}</option>
        </NativeSelect>
      </Field>
      <div className={pairClass}>
        <Field label={t("contextWindow")}>
          <Input
            ref={windowInputRef}
            name="context_window"
            type="number"
            min={1}
            step={1}
            required
            readOnly={Boolean(model) && currentMode !== "custom"}
            aria-invalid={showWindowError || undefined}
            className={
              Boolean(model) && currentMode !== "custom"
                ? "bg-raised font-mono text-xs"
                : undefined
            }
            value={displayedWindow}
            onChange={(event) => {
              setWindowState({
                slug: chosen,
                mode: "custom",
                custom: event.target.value,
              });
            }}
            onInvalid={() => setWindowAttempted(true)}
          />
        </Field>
        <Field label={t("modelMaxOutputTokens")} key={chosen}>
          <Input
            name="provider_max_output_tokens"
            readOnly
            type="number"
            min={1}
            required
            className="bg-raised font-mono text-xs"
            defaultValue={model?.max_output_tokens ?? ""}
          />
        </Field>
      </div>
      {showWindowError && <Alert>{windowError}</Alert>}
      <input
        type="hidden"
        name="max_context_window"
        value={maxContextWindow !== null ? String(maxContextWindow) : ""}
      />
      <Field label="Reasoning Effort">
        <NativeSelect name="reasoning_effort" defaultValue="">
          <option value="">{t("modelReasoningDefault")}</option>
          {["none", "minimal", "low", "medium", "high", "xhigh", "max"].map(
            (value) => (
              <option key={value}>{value}</option>
            ),
          )}
        </NativeSelect>
      </Field>
      <Hint>
        {ja
          ? "利用できない設定はプロバイダで拒否されます。自動的に他のモデルへ切り替えません。Plan 使用はストリーミングで実行し、推論出力を保存しません。"
          : "The provider rejects unsupported options; Aidash never switches to another model. Plan usage streams responses and does not retain reasoning output."}
      </Hint>
      <input type="hidden" name="endpoint" value="https://api.openai.com/v1" />
      <input type="hidden" name="modalities" value='["text"]' />
      <input type="hidden" name="cost" value="{}" />
    </>
  );
}
