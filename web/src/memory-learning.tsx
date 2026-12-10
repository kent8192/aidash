import { useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  authorizationCreateCatalogRequest,
  connectionList,
} from "./generated/aidash";
import { Button } from "./components/ui/button";
import { NativeSelect } from "./components/ui/native-select";
import { Input } from "./components/ui/input";
import { Alert, Disclosure, Hint, Notice } from "./components/patterns";
import { Field, useI18n } from "./ui";
import { apiFetch } from "./transport";
import type { EntityRef, State } from "./types";

type Route = "chat_gpt_plan" | "open_router" | "deployment_hosted";
type ExternalScope = { tool: EntityRef; connection: string };
type Selection = {
  extraction_agent: EntityRef;
  consolidation_agent: EntityRef;
  route: { kind: Route };
  external_scopes: ExternalScope[];
  historical_drive_versions: number[];
};
type Awaiting =
  | { kind: "catalog_approval" | "external_connection"; root: EntityRef }
  | {
      kind:
        | "inference_route"
        | "duty_budget"
        | "duty_paused"
        | "payer_authorization";
    };
type Enrollment = {
  node: string;
  revision: number;
  selection: Selection | null;
  duty_id: string | null;
  awaiting: Awaiting[];
};

const routes: Record<Route, string> = {
  chat_gpt_plan: "ChatGPT Plan Connection",
  open_router: "OpenRouter",
  deployment_hosted: "Deployment-hosted",
};
const luna = { id: "memory-learning-luna", version: "1.0.0" };
const terra = { id: "memory-learning-terra", version: "1.0.0" };
const deepseek = { id: "memory-learning-deepseek", version: "1.0.0" };
const refKey = (ref: EntityRef | null) =>
  ref ? `${ref.id}@${ref.version}` : "";
const fixedLabels: Record<string, string> = {
  [luna.id]: "GPT-6 Luna",
  [terra.id]: "GPT-6.1 Terra",
  [deepseek.id]: "DeepSeek V4.1 Flash 1017",
};

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function reference(value: unknown): EntityRef | null {
  return record(value) &&
    typeof value.id === "string" &&
    typeof value.version === "string"
    ? { id: value.id, version: value.version }
    : null;
}

function route(value: unknown): Route | null {
  switch (value) {
    case "chat_gpt_plan":
    case "open_router":
    case "deployment_hosted":
      return value;
    default:
      return null;
  }
}

function selectionOf(value: unknown): Selection | null {
  if (!record(value) || !record(value.route)) return null;
  const extract = reference(value.extraction_agent);
  const consolidate = reference(value.consolidation_agent);
  const kind = route(value.route.kind);
  const scopes = value.external_scopes ?? [];
  const versions: unknown = value.historical_drive_versions ?? [];
  if (
    !extract ||
    !consolidate ||
    !kind ||
    !Array.isArray(scopes) ||
    !Array.isArray(versions) ||
    !versions.every(
      (version) =>
        typeof version === "number" &&
        Number.isSafeInteger(version) &&
        version > 0,
    )
  )
    return null;
  const parsed: ExternalScope[] = [];
  for (const scope of scopes) {
    if (!record(scope) || typeof scope.connection !== "string") return null;
    const tool = reference(scope.tool);
    if (!tool) return null;
    parsed.push({ tool, connection: scope.connection });
  }
  return {
    extraction_agent: extract,
    consolidation_agent: consolidate,
    route: { kind },
    external_scopes: parsed,
    historical_drive_versions: versions,
  };
}

function prerequisite(value: unknown): Awaiting {
  if (record(value)) {
    switch (value.kind) {
      case "catalog_approval":
      case "external_connection": {
        const root = reference(value.root);
        if (root) return { kind: value.kind, root };
        break;
      }
      case "inference_route":
      case "duty_budget":
      case "duty_paused":
      case "payer_authorization":
        return { kind: value.kind };
    }
  }
  throw new Error("Invalid memory learning prerequisite");
}

function enrollment(value: unknown): Enrollment {
  if (
    !record(value) ||
    typeof value.node !== "string" ||
    typeof value.revision !== "number" ||
    !Number.isSafeInteger(value.revision) ||
    !(value.duty_id === null || typeof value.duty_id === "string") ||
    !Array.isArray(value.awaiting)
  ) {
    throw new Error("Invalid memory learning settings");
  }
  const selection = selectionOf(value.selection);
  if (value.selection !== null && selection === null) {
    throw new Error("Invalid memory learning model selection");
  }
  return {
    node: value.node,
    revision: value.revision,
    selection,
    duty_id: value.duty_id,
    awaiting: value.awaiting.map(prerequisite),
  };
}

function availableAgents(
  registry: State["registry"],
  kind: Route,
): EntityRef[] {
  return registry.flatMap((entry): EntityRef[] => {
    if (entry.kind !== "agent" || !record(entry.config)) return [];
    const ref = reference(entry.config.model);
    if (!ref) return [];
    const model = registry.find(
      (item) =>
        item.kind === "model" &&
        item.id === ref.id &&
        item.version === ref.version,
    );
    if (!record(model?.config)) return [];
    const config = model.config;
    const matches =
      kind === "chat_gpt_plan"
        ? config.plan_connection === "chatgpt"
        : kind === "deployment_hosted" &&
          !config.plan_connection &&
          !config.provider_credential;
    return matches ? [{ id: entry.id, version: entry.version }] : [];
  });
}

function matchesEndpoint(resource: string, endpoint: string): boolean {
  try {
    const scope = new URL(resource);
    const target = new URL(endpoint);
    const prefix = scope.pathname.replace(/\/$/, "");
    return (
      scope.origin === target.origin &&
      (target.pathname === prefix || target.pathname.startsWith(`${prefix}/`))
    );
  } catch {
    return false;
  }
}

const scopeKey = (scope: ExternalScope) =>
  `${scope.connection}:${refKey(scope.tool)}`;

export function MemoryLearning({
  thread,
  tenant,
  registry,
}: {
  thread: string;
  tenant: string;
  registry: State["registry"];
}) {
  const { locale } = useI18n();
  const text = (en: string, ja: string) => (locale === "ja-JP" ? ja : en);
  const queryClient = useQueryClient();
  const queryKey = ["memory", thread, "learning"];
  const path = `/api/threads/${thread}/memory/learning`;
  const settings = useQuery({
    queryKey,
    queryFn: async () => enrollment(await apiFetch<unknown>(path)),
    retry: false,
  });
  const current = settings.data;
  const connections = useQuery({
    queryKey: ["memory", thread, "external-connections", tenant],
    queryFn: () => connectionList(tenant),
    retry: false,
  });
  const [scopeDraft, setScopeDraft] = useState<ExternalScope[]>();
  const scopes = scopeDraft ?? current?.selection?.external_scopes ?? [];
  const [versionDraft, setVersionDraft] = useState<string>();
  const driveVersionHint = useId();
  const versionText =
    versionDraft ??
    current?.selection?.historical_drive_versions.join(", ") ??
    "";
  const versions = versionText.trim()
    ? versionText.split(",").map((part) => Number(part.trim()))
    : [];
  const validVersions =
    versions.length <= 16 &&
    new Set(versions).size === versions.length &&
    versions.every((version) => Number.isSafeInteger(version) && version > 0);

  const availableScopes = registry.flatMap((entry) => {
    if (
      entry.kind !== "tool" ||
      !record(entry.config) ||
      !record(entry.config.transport)
    )
      return [];
    const transport = entry.config.transport;
    if (
      transport.transport !== "mcp" ||
      transport.replay !== "read_only" ||
      transport.secret
    )
      return [];
    const endpoint =
      typeof transport.endpoint === "string" ? transport.endpoint : undefined;
    if (!endpoint) return [];
    return (connections.data ?? []).flatMap((connection) =>
      connection.state === "active" &&
      matchesEndpoint(connection.resource, endpoint)
        ? [
            {
              scope: {
                tool: { id: entry.id, version: entry.version },
                connection: connection.id,
              },
              resource: connection.resource,
            },
          ]
        : [],
    );
  });

  const options = [
    ...availableScopes,
    ...scopes
      .filter(
        (scope) =>
          !availableScopes.some(
            (option) => scopeKey(option.scope) === scopeKey(scope),
          ),
      )
      .map((scope) => ({
        scope,
        resource: text("Connection unavailable", "接続を利用できません"),
      })),
  ];
  const [routeDraft, setRoute] = useState<Route>();
  const [extractionDraft, setExtraction] = useState<string>();
  const [consolidationDraft, setConsolidation] = useState<string>();
  const payer =
    routeDraft ??
    current?.selection?.route.kind ??
    (availableAgents(registry, "chat_gpt_plan").length
      ? "chat_gpt_plan"
      : "open_router");
  const agents = availableAgents(registry, payer);
  const extractors = payer === "open_router" ? [luna, deepseek] : agents;
  const consolidators = payer === "open_router" ? [terra] : agents;
  const extraction =
    extractionDraft ??
    refKey(current?.selection?.extraction_agent ?? extractors[0] ?? null);
  const consolidation =
    consolidationDraft ??
    refKey(current?.selection?.consolidation_agent ?? consolidators[0] ?? null);
  const extract = extractors.find((entry) => refKey(entry) === extraction);
  const consolidate = consolidators.find(
    (entry) => refKey(entry) === consolidation,
  );

  const update = useMutation({
    mutationFn: async (selection: Selection | null) => {
      if (!current) throw new Error("Memory settings are unavailable");
      return enrollment(
        await apiFetch<unknown>(path, {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            expected_revision: current.revision,
            selection,
          }),
        }),
      );
    },
    onSuccess: (next) => {
      queryClient.setQueryData(queryKey, next);
      setRoute(undefined);
      setExtraction(undefined);
      setConsolidation(undefined);
      setScopeDraft(undefined);
      setVersionDraft(undefined);
    },
    onError: () => settings.refetch(),
  });
  const request = useMutation({
    mutationFn: async (root: EntityRef) => {
      if (!current) throw new Error("Memory settings are unavailable");
      return authorizationCreateCatalogRequest(tenant, {
        node: current.node,
        root,
        reason: "Use this Agent and its Model for Built-in Memory learning.",
      });
    },
  });
  const busy = update.isPending || request.isPending;
  const error = update.error ?? request.error ?? settings.error;

  return (
    <Disclosure summary={text("Background learning", "バックグラウンド学習")}>
      {error && <Alert>{error.message}</Alert>}
      <Hint>
        {text(
          "Allow a Duty to learn from sources you can read on this Node and use the selected billing route.",
          "このNodeで閲覧できる出典をDutyが学習し、選択した経路で利用料を計上します。",
        )}
      </Hint>
      {current && (
        <>
          <div className="grid gap-3 sm:grid-cols-3">
            <Field label={text("Billing", "支払い経路")}>
              <NativeSelect
                value={payer}
                disabled={busy}
                onChange={(event) => {
                  const kind = route(event.target.value);
                  if (kind) {
                    setRoute(kind);
                    setExtraction(
                      refKey(
                        (kind === "open_router"
                          ? luna
                          : availableAgents(registry, kind)[0]) ?? null,
                      ),
                    );
                    setConsolidation(
                      refKey(
                        (kind === "open_router"
                          ? terra
                          : availableAgents(registry, kind)[0]) ?? null,
                      ),
                    );
                  }
                }}
              >
                {Object.entries(routes).map(([key, label]) => (
                  <option key={key} value={key}>
                    {label}
                  </option>
                ))}
              </NativeSelect>
            </Field>
            <Field label={text("Extraction Agent", "抽出Agent")}>
              <NativeSelect
                value={extraction}
                disabled={busy}
                onChange={(event) => setExtraction(event.target.value)}
              >
                {!extractors.length && (
                  <option value="">
                    {text("No eligible Agent", "選択可能なAgentがありません")}
                  </option>
                )}
                {extractors.map((entry) => (
                  <option key={refKey(entry)} value={refKey(entry)}>
                    {fixedLabels[entry.id] ?? refKey(entry)}
                  </option>
                ))}
              </NativeSelect>
            </Field>
            <Field label={text("Consolidation Agent", "統合Agent")}>
              <NativeSelect
                value={consolidation}
                disabled={busy}
                onChange={(event) => setConsolidation(event.target.value)}
              >
                {!consolidators.length && (
                  <option value="">
                    {text("No eligible Agent", "選択可能なAgentがありません")}
                  </option>
                )}
                {consolidators.map((entry) => (
                  <option key={refKey(entry)} value={refKey(entry)}>
                    {fixedLabels[entry.id] ?? refKey(entry)}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          </div>
          <div className="grid gap-1.5">
            <Field
              label={text("Earlier Drive versions", "過去のDriveバージョン")}
            >
              <Input
                value={versionText}
                disabled={busy}
                aria-invalid={!validVersions}
                aria-describedby={driveVersionHint}
                onChange={(event) => setVersionDraft(event.target.value)}
              />
            </Field>
            <Hint id={driveVersionHint}>
              {text(
                "Optional. Enter version numbers separated by commas.",
                "任意。バージョン番号をカンマで区切って入力します。",
              )}
            </Hint>
          </div>
          {options.length > 0 && (
            <fieldset className="grid gap-2">
              <legend>{text("External sources", "外部の学習元")}</legend>
              {options.map(({ scope, resource }) => {
                const key = scopeKey(scope);
                const checked = scopes.some(
                  (selected) => scopeKey(selected) === key,
                );
                return (
                  <label key={key} className="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={checked}
                      disabled={busy}
                      onChange={(event) => {
                        setScopeDraft(
                          event.target.checked
                            ? [...scopes, scope]
                            : scopes.filter(
                                (selected) => scopeKey(selected) !== key,
                              ),
                        );
                      }}
                    />
                    <span>
                      {refKey(scope.tool)} · {resource}
                    </span>
                  </label>
                );
              })}
            </fieldset>
          )}
          {current.awaiting.map((item) => {
            switch (item.kind) {
              case "catalog_approval":
                return (
                  <Notice key={refKey(item.root)} tone="warning">
                    {text(
                      "Catalog Approval required",
                      "Catalog Approvalが必要です",
                    )}{" "}
                    · {refKey(item.root)}
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={busy}
                      onClick={() => request.mutate(item.root)}
                    >
                      {text("Request approval", "承認を依頼")}
                    </Button>
                  </Notice>
                );
              case "external_connection":
                return (
                  <Notice key={refKey(item.root)} tone="warning">
                    {text(
                      "Reconnect the selected external source",
                      "選択した外部の学習元に再接続してください",
                    )}{" "}
                    · {refKey(item.root)}
                  </Notice>
                );
              case "inference_route":
                return (
                  <Notice key={item.kind} tone="warning">
                    {text(
                      "Confirm the provider connection and an eligible model route.",
                      "プロバイダー接続と利用可能なモデル経路を確認してください。",
                    )}
                  </Notice>
                );
              case "duty_budget":
                return (
                  <Notice key={item.kind} tone="warning">
                    {text(
                      "Set an available Budget for this Duty.",
                      "このDutyに利用可能なBudgetを設定してください。",
                    )}
                  </Notice>
                );
              case "duty_paused":
                return (
                  <Notice key={item.kind} tone="warning">
                    {text(
                      "Resume this Duty before enabling learning.",
                      "学習を有効にするには、このDutyを再開してください。",
                    )}
                  </Notice>
                );
              case "payer_authorization":
                return (
                  <Notice key={item.kind} tone="warning">
                    {text(
                      "Confirm the payer before starting learning.",
                      "学習を開始する前に支払い先を承認してください。",
                    )}
                  </Notice>
                );
            }
          })}
          {request.isSuccess && (
            <Notice>
              {text("Approval requested.", "承認を依頼しました。")}
            </Notice>
          )}
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              disabled={busy || !extract || !consolidate || !validVersions}
              onClick={() => {
                if (extract && consolidate)
                  update.mutate({
                    extraction_agent: extract,
                    consolidation_agent: consolidate,
                    route: { kind: payer },
                    external_scopes: scopes,
                    historical_drive_versions: versions,
                  });
              }}
            >
              {current.selection
                ? text("Save and check", "保存して確認")
                : text("Enable learning", "学習を有効にする")}
            </Button>
            {current.selection && (
              <Button
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() => update.mutate(null)}
              >
                {text("Disable learning", "学習を無効にする")}
              </Button>
            )}
            {current.duty_id && (
              <Hint>
                {text("Duty", "Duty")} {current.duty_id}
              </Hint>
            )}
          </div>
        </>
      )}
    </Disclosure>
  );
}
