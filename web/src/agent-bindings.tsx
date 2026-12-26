import {
  ProviderToolFields,
  providerTool,
  providerToolDefaults,
  type ProviderToolParameters,
} from "./provider-tools";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import { useState } from "react";
import { Check, Group, Hint, pairClass } from "./components/patterns";
import { Field, useI18n } from "./ui";
import { disambiguateLabels } from "./display-labels";
import { groupByKind } from "./registry-kinds";
export type Binding = {
  kind:
    | "tool"
    | "bundle"
    | "skill"
    | "memory"
    | "source"
    | "decider"
    | "external_service";
  target: { registry_deployment: string; id: string; version: string };
  alias?: string;
  narrow: {
    provider_tool?: ProviderToolParameters;
    allowed_hosts?: string[];
    scope?: Record<string, string[]>;
    limits?: Record<string, number>;
  };
  members?: string[];
  exposure?: "eager" | "deferred";
};
export type BindingConfiguration = {
  exposure?: {
    version: string;
    metadata_bytes?: number;
    schema_bytes?: number;
    skill_bytes?: number;
  };
  bindings: Binding[];
  remove_default: string[];
};
export function hasInstructionalBinding(
  bindings: Binding[],
  entries: {
    id: string;
    version: string;
    kind: string;
    config: Record<string, unknown>;
  }[],
  node: string,
): boolean {
  return bindings.some((binding) => {
    if (binding.target.registry_deployment !== node) return false;
    const entry = entries.find(
      (entry) =>
        entry.id === binding.target.id &&
        entry.version === binding.target.version &&
        entry.kind === binding.kind,
    );
    if (!entry) return false;
    return binding.kind === "skill" && binding.exposure === "eager";
  });
}
/** The removable tools of `DEFAULT_TOOLS` in aidash-domain, in its order.
 * `scripts/static_checks.py registry-policies` compares the two. */
export const defaults = [
  "connection_request",
  "thread_observe",
  "thread_search",
  "task_wait",
  "file_search",
  "drive_search",
  "drive_copy",
  "file_read",
  "task_create",
  "task_delegate",
  "agent_discover",
  "deliverable_note",
  "thread_message",
  "attachment_copy",
  // The core capability `schedules` (#557), on by default.
  "duty_create",
  "duty_list",
  "duty_update",
  "duty_delete",
  "skill_asset_read",
];
/** The Preinstalled Memory tools an Agent can remove (ADR 0241). */
const memoryTools = ["memory_lookup", "memory_edit"];
/** Saved Agents can name a removed tool as it was called before #1008. */
const formerNames: Record<string, string> = {
  workspace_observe: "thread_observe",
  workspace_search: "thread_search",
  workspace_message: "thread_message",
  workspace_wait: "task_wait",
};
export const removedTools = (names: readonly string[] = []): string[] => [
  ...new Set(names.map((name) => formerNames[name] ?? name)),
];
export const coordinatorDefaults = [
  "task_create",
  "task_delegate",
  "agent_discover",
];
function Restrictions({
  id,
  value,
  change,
  ja,
}: {
  id?: string;
  value: Binding["narrow"];
  change: (value: Binding["narrow"]) => void;
  ja: boolean;
}) {
  const serialized = JSON.stringify(value ?? {});
  const [draft, setDraft] = useState({ source: serialized, text: serialized });
  if (draft.source !== serialized) {
    setDraft({ source: serialized, text: serialized });
  }
  return (
    <Textarea
      className="min-h-16 font-mono text-xs"
      id={id}
      value={draft.source === serialized ? draft.text : serialized}
      onChange={(e) => setDraft({ source: serialized, text: e.target.value })}
      onBlur={(e) => {
        try {
          const narrow = JSON.parse(e.target.value);
          if (!narrow || typeof narrow !== "object" || Array.isArray(narrow))
            throw new Error("object required");
          e.target.setCustomValidity("");
          change(narrow);
        } catch {
          e.target.setCustomValidity(
            ja ? "JSONを入力してください" : "Enter valid JSON",
          );
          e.target.reportValidity();
        }
      }}
    />
  );
}
export function AgentBindings({
  value,
  change,
  node = "",
  entries = [],
  coordinator = false,
}: {
  value: BindingConfiguration;
  change: (v: BindingConfiguration) => void;
  node?: string;
  coordinator?: boolean;
  generated?: boolean;
  entries?: {
    id: string;
    version: string;
    kind: string;
    name?: Record<string, string>;
    config?: Record<string, unknown>;
  }[];
}) {
  const { locale, entityLabel, t } = useI18n();
  const ja = locale === "ja-JP";
  const [target, setTarget] = useState("");
  const origin = node;
  // Memory and approval judging are built in; an Agent cannot bind them.
  const available = entries.filter((e) =>
    ["tool", "bundle", "skill", "source"].includes(e.kind),
  );
  const labels = disambiguateLabels(
    available,
    (entry) => `${entry.kind}:${entry.id}@${entry.version}`,
    (entry) => entityLabel({ ...entry, name: entry.name ?? {} }),
  );
  const label = (binding: Binding) =>
    (binding.target.registry_deployment === node
      ? labels.get(
          `${binding.kind}:${binding.target.id}@${binding.target.version}`,
        )
      : undefined) ?? `${t("unavailableEntity")} · ${binding.target.version}`;
  const bindings = value.bindings ?? [];
  const removed = removedTools(value.remove_default);
  const requiredDefaults = (selected: Binding[]) => [
    ...(selected.some(
      (binding) =>
        binding.kind === "skill" ||
        (binding.kind === "source" &&
          entries.some(
            (entry) =>
              entry.id === binding.target.id &&
              entry.version === binding.target.version &&
              ["skill_roots", "skill_attachments"].includes(
                String(
                  entry.config?.source &&
                    typeof entry.config.source === "object" &&
                    "adapter" in entry.config.source &&
                    entry.config.source.adapter,
                ),
              ),
          )),
    )
      ? ["skill_asset_read"]
      : []),
    ...(coordinator ? coordinatorDefaults : []),
  ];
  const exposure = value.exposure;
  const required = requiredDefaults(bindings);
  const save = (next: BindingConfiguration) =>
    change({
      ...next,
      remove_default: next.remove_default.filter(
        (name) => !requiredDefaults(next.bindings).includes(name),
      ),
    });
  const update = (i: number, patch: Partial<Binding>) =>
    save({
      ...value,
      bindings: bindings.map((b, index) =>
        index === i ? { ...b, ...patch } : b,
      ),
    });
  return (
    <Group legend={ja ? "ツールとデータの追加" : "Added tools and data"}>
      <details>
        <summary>
          {ja
            ? "詳細設定（deferred@1）"
            : "Advanced exposure settings (deferred@1)"}
        </summary>
        <Field label={ja ? "読み込み予算" : "Exposure budgets"}>
          <NativeSelect
            value={value.exposure?.version ?? ""}
            onChange={(event) => {
              const version = event.target.value;
              change({ ...value, exposure: version ? { version } : undefined });
            }}
          >
            <option value="">
              {ja ? "登録時の既定値" : "Registration defaults"}
            </option>
            <option value="deferred@1">
              {ja ? "予算を指定" : "Customize budgets"}
            </option>
          </NativeSelect>
        </Field>
        {exposure &&
          (
            [
              [
                "metadata_bytes",
                4096,
                512,
                65536,
                ja ? "メタデータ" : "Metadata",
              ],
              [
                "schema_bytes",
                16384,
                1024,
                262144,
                ja ? "スキーマ" : "Schemas",
              ],
              ["skill_bytes", 32768, 1024, 262144, "Skill"],
            ] as const
          ).map(([key, initial, min, max, label]) => (
            <Field key={key} label={label + (ja ? "（バイト）" : " (bytes)")}>
              <Input
                type="number"
                min={min}
                max={max}
                placeholder={String(initial)}
                value={exposure[key] ?? ""}
                onChange={(event) =>
                  change({
                    ...value,
                    exposure: {
                      ...exposure,
                      [key]:
                        event.target.value === ""
                          ? undefined
                          : event.target.valueAsNumber,
                    },
                  })
                }
              />
            </Field>
          ))}
      </details>
      <Hint>
        {ja
          ? "Registryに登録したツール、バンドル、スキル、メモリー、ソースのうち、このエージェントにだけ使わせるものを選びます。すべてのエージェントが最初から持つツールは、下の「組み込みツール」で外せます。メモリーを読むには、メモリーかソースをここで追加してください。実行には現在の権限とProviderが必要です。"
          : "Choose the Registry tools, bundles, skills, memories and sources that this Agent uses in addition to the built-in tools. Remove built-in tools under Built-in tools below. To read memory, add a Memory or Source here. Running still needs current permissions and providers."}
      </Hint>
      <div className={pairClass}>
        <Field label={ja ? "登録Node" : "Registering Node"}>
          <Input
            value={origin}
            readOnly
            className="bg-raised font-mono text-xs text-muted-foreground"
          />
        </Field>
        <Field label={ja ? "追加するもの" : "Item to add"}>
          <NativeSelect
            value={target}
            onChange={(e) => setTarget(e.target.value)}
          >
            <option value="">{ja ? "選択" : "Select"}</option>
            {groupByKind(available, (e) => e.kind).map(([kind, items]) => (
              <optgroup key={kind} label={t(kind)}>
                {items.map((e) => (
                  <option
                    key={`${e.kind}:${e.id}@${e.version}`}
                    value={`${e.kind}:${e.id}@${e.version}`}
                  >
                    {labels.get(`${e.kind}:${e.id}@${e.version}`)}
                  </option>
                ))}
              </optgroup>
            ))}
          </NativeSelect>
        </Field>
      </div>
      <Button
        type="button"
        variant="outline"
        className="justify-self-start"
        disabled={!target || !origin}
        onClick={() => {
          const entry = available.find(
            (e) => `${e.kind}:${e.id}@${e.version}` === target,
          );
          if (
            !entry ||
            bindings.some(
              (b) =>
                b.target.registry_deployment === origin &&
                b.target.id === entry.id &&
                b.target.version === entry.version,
            )
          )
            return;
          save({
            ...value,
            bindings: [
              ...bindings,
              {
                kind: entry.kind as Binding["kind"],
                ...(entry.kind === "skill"
                  ? { exposure: "eager" as const }
                  : {}),
                target: {
                  registry_deployment: origin,
                  id: entry.id,
                  version: entry.version,
                },
                narrow: providerTool(entry.id)
                  ? {
                      provider_tool: providerToolDefaults(
                        providerTool(entry.id)!,
                      ),
                    }
                  : {},
              },
            ],
          });
          setTarget("");
        }}
      >
        {ja ? "このエージェントに追加" : "Add to this Agent"}
      </Button>
      {bindings.length > 0 && (
        <ul className="grid min-w-0 gap-3">
          {bindings.map((binding, i) => (
            <li
              key={`${binding.target.registry_deployment}:${binding.target.id}@${binding.target.version}`}
              className="grid min-w-0 gap-3 border-l-2 border-brand-line pl-3"
            >
              <div className="flex min-w-0 items-start gap-2">
                <p className="min-w-0 flex-1 text-[13px] font-medium text-foreground [overflow-wrap:anywhere]">
                  {label(binding)}{" "}
                  <span className="font-normal text-muted-foreground">
                    · {t(binding.kind)} ·{" "}
                    <span className="font-mono text-xs">
                      {binding.target.registry_deployment}
                    </span>
                  </span>
                </p>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  onClick={() =>
                    save({
                      ...value,
                      bindings: bindings.filter((_, index) => index !== i),
                    })
                  }
                >
                  {ja ? "このエージェントから外す" : "Remove from this Agent"}
                </Button>
              </div>
              {["skill", "tool", "bundle"].includes(binding.kind) && (
                <Field label={ja ? "読み込み方法" : "Exposure"}>
                  <NativeSelect
                    value={binding.exposure ?? ""}
                    onChange={(event) => {
                      const choice = event.target.value;
                      update(i, {
                        exposure:
                          choice === "eager" || choice === "deferred"
                            ? choice
                            : undefined,
                      });
                    }}
                  >
                    <option value="">{ja ? "既定" : "Default"}</option>
                    <option value="eager">
                      {ja ? "最初から読み込む" : "Eager"}
                    </option>
                    <option value="deferred">
                      {ja ? "必要時に読み込む" : "Deferred"}
                    </option>
                  </NativeSelect>
                </Field>
              )}
              {binding.kind === "tool" && (
                <Field
                  label={
                    ja
                      ? "モデルに提示する名前（省略可）"
                      : "Stable alias (optional)"
                  }
                >
                  <Input
                    className="font-mono text-xs"
                    value={binding.alias ?? ""}
                    pattern="[A-Za-z0-9_-]{1,64}"
                    onChange={(e) =>
                      update(i, { alias: e.target.value || undefined })
                    }
                  />
                </Field>
              )}
              {providerTool(binding.target.id) && (
                <ProviderToolFields
                  tool={providerTool(binding.target.id)!}
                  value={
                    binding.narrow.provider_tool ??
                    providerToolDefaults(providerTool(binding.target.id)!)
                  }
                  change={(provider_tool) =>
                    update(i, { narrow: { ...binding.narrow, provider_tool } })
                  }
                />
              )}
              <Field label={ja ? "制限（JSON）" : "Restrictions (JSON)"}>
                <Restrictions
                  value={binding.narrow}
                  change={(narrow) => update(i, { narrow })}
                  ja={ja}
                />
              </Field>
              {binding.kind === "bundle" && (
                <Field
                  label={
                    ja
                      ? "選ぶメンバーID（空欄ならすべて）"
                      : "Member IDs (empty selects all)"
                  }
                >
                  <Input
                    className="font-mono text-xs"
                    value={(binding.members ?? []).join(", ")}
                    onChange={(e) =>
                      update(i, {
                        members: e.target.value
                          .split(",")
                          .map((s) => s.trim())
                          .filter(Boolean),
                      })
                    }
                  />
                </Field>
              )}
            </li>
          ))}
        </ul>
      )}
      <Group nested legend={ja ? "組み込みツール" : "Built-in tools"}>
        <Hint>
          {ja
            ? "すべてのエージェントが最初から持つツールです。チェックを外すとこのエージェントから外れます。thread_read と human_request は常に含まれ、灰色の項目は今の設定で必要なため外せません。"
            : "Every Agent starts with these tools. Clear one to remove it from this Agent. thread_read and human_request are always included. Grayed-out tools are required by the current setup."}
        </Hint>
        <div className="grid min-w-0 gap-x-4 gap-y-1.5 sm:grid-cols-2">
          {[...defaults, ...memoryTools].map((name) => (
            <Check
              key={name}
              className="font-mono text-xs"
              disabled={required.includes(name)}
              checked={!removed.includes(name)}
              onChange={(e) =>
                save({
                  ...value,
                  remove_default: e.target.checked
                    ? removed.filter((n) => n !== name)
                    : [...removed, name],
                })
              }
            >
              {name}
            </Check>
          ))}
        </div>
      </Group>
    </Group>
  );
}

export function nativeMemoryProvider(
  config: Record<string, unknown> | undefined,
  entries: {
    id: string;
    version: string;
    kind: string;
    config: Record<string, unknown>;
  }[],
): { id: string; version: string } | undefined {
  const bindings = (config?.bindings ?? []) as Binding[];
  const removed = (config?.remove_default ?? []) as string[];
  if (removed.includes("memory_lookup")) return undefined;
  const provider = bindings.find(
    (binding) =>
      binding.kind === "memory" &&
      entries.some(
        (entry) =>
          entry.kind === "memory" &&
          entry.id === binding.target.id &&
          entry.version === binding.target.version &&
          entry.config.engine === "hindsight_rust",
      ),
  );
  return provider
    ? { id: provider.target.id, version: provider.target.version }
    : undefined;
}
