import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Plugin, PluginComponent, PluginTrial } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import {
  Check,
  formClass,
  Group,
  Hint,
  Loading,
  Section,
  StateBadge,
} from "../components/patterns";
import { AddRow, RemoveRow, useRows } from "../components/rows";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import {
  declaredComponents,
  serversOf,
  trialOf,
  type TrialDraft,
} from "./model";
import { CheckReport, useComponentName } from "./report";

const text = localized(
  {
    title: (name: string) => `Isolated test: ${name}`,
    help: "Loads this pinned snapshot in a sandbox and exercises the selected components. Nothing is published externally, and passing does not enable the Plugin.",
    needed: "Required components",
    neededHelp:
      "If any checked component is missing, skipped, or errors out, the entire check fails.",
    calls: "Sample tool invocations",
    callsHelp:
      "Provide at least one call per checked MCP server to prove its tools execute properly.",
    server: "MCP server",
    tool: "Tool name",
    arguments: "Arguments (JSON)",
    addCall: "Add tool call",
    removeCall: (number: number) => `Remove call ${number}`,
    run: "Run isolated test",
    running: "Running isolated verification… this may take a few minutes.",
    result: "Test report",
    passed: "Passed",
    failed: "Failed",
  },
  {
    title: (name) => `隔離テスト: ${name}`,
    help: "この固定スナップショットを隔離環境で読み込み、選択したコンポーネントを検証します。外部公開はされず、合格しても自動で有効にはなりません。",
    needed: "検証対象のコンポーネント",
    neededHelp:
      "チェックした項目が 1 つでも欠落・スキップ・失敗した場合は不合格となります。",
    calls: "テスト呼び出しするツール",
    callsHelp:
      "各 MCP サーバーについて 1 回以上のツール呼び出しを指定し、実動作を確認してください。",
    server: "MCP サーバー",
    tool: "ツール名",
    arguments: "引数（JSON）",
    addCall: "呼び出しを追加",
    removeCall: (number) => `呼び出し ${number} を削除`,
    run: "隔離テストを実行",
    running: "隔離環境でテストを実行中です（数分かかる場合があります）…",
    result: "テスト結果",
    passed: "合格",
    failed: "不合格",
  },
);

const sameComponent = (left: PluginComponent, right: PluginComponent) =>
  JSON.stringify(left) === JSON.stringify(right);

/** Tries the pinned copy in isolation against what its workflow needs. */
export const TestDialog = ({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const nameOf = useComponentName();
  const client = useQueryClient();
  const { tenant } = useTenant();
  const declared = declaredComponents(plugin);
  const [needed, setNeeded] = useState(declared);
  const { rows, add, change, remove } = useRows<TrialDraft>(() =>
    serversOf(declared).map((server) => ({
      server,
      tool: "",
      arguments: "{}",
    })),
  );
  const servers = serversOf(needed);
  const trial = trialOf(needed, rows);
  const test = useMutation({
    mutationFn: (asked: PluginTrial) =>
      api.plugins.test(tenant.id, plugin.id, asked),
    onSettled: () => refreshRegistry(client, tenant.id, "plugins"),
  });
  return (
    <Modal title={copy.title(plugin.package.name)} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit(() => trial && test.mutate(trial))}
      >
        <Hint>{copy.help}</Hint>
        <Group legend={copy.needed}>
          <Hint>{copy.neededHelp}</Hint>
          <div className="grid gap-2 sm:grid-cols-2">
            {declared.map((component) => (
              <Check
                key={JSON.stringify(component)}
                checked={needed.some((entry) =>
                  sameComponent(entry, component),
                )}
                onChange={(event) =>
                  setNeeded((known) =>
                    event.target.checked
                      ? [...known, component]
                      : known.filter(
                          (entry) => !sameComponent(entry, component),
                        ),
                  )
                }
              >
                {nameOf(component)}
              </Check>
            ))}
          </div>
        </Group>
        {servers.length > 0 && (
          <Group legend={copy.calls}>
            <Hint>{copy.callsHelp}</Hint>
            {rows.map(
              (call, index) =>
                // What a server left out was asked waits until it is back.
                servers.includes(call.server) && (
                  <div
                    key={index}
                    className="grid min-w-0 gap-3 border-l-2 border-border pl-3 sm:grid-cols-2"
                  >
                    <Field label={copy.server}>
                      <NativeSelect
                        value={call.server}
                        onChange={(event) =>
                          change(index, { server: event.target.value })
                        }
                      >
                        {servers.map((server) => (
                          <option key={server}>{server}</option>
                        ))}
                      </NativeSelect>
                    </Field>
                    <div className="flex items-end gap-2">
                      <Field label={copy.tool} className="flex-1">
                        <Input
                          value={call.tool}
                          autoComplete="off"
                          spellCheck={false}
                          className="font-mono"
                          onChange={(event) =>
                            change(index, { tool: event.target.value })
                          }
                        />
                      </Field>
                      <RemoveRow
                        label={copy.removeCall(index + 1)}
                        remove={() => remove(index)}
                      />
                    </div>
                    <div className="sm:col-span-2">
                      <JsonField
                        label={copy.arguments}
                        rows={3}
                        value={call.arguments}
                        onChange={(given) =>
                          change(index, { arguments: given })
                        }
                      />
                    </div>
                  </div>
                ),
            )}
            <AddRow
              label={copy.addCall}
              add={() => add({ server: servers[0], tool: "", arguments: "{}" })}
            />
          </Group>
        )}
        {test.isPending && <Loading>{copy.running}</Loading>}
        {test.data && !test.isPending && (
          <Section
            level={3}
            title={copy.result}
            action={
              <StateBadge
                tone={test.data.problems.length === 0 ? "success" : "danger"}
              >
                {test.data.problems.length === 0 ? copy.passed : copy.failed}
              </StateBadge>
            }
          >
            <CheckReport check={test.data} />
          </Section>
        )}
        <FormFooter
          label={copy.run}
          pending={test.isPending}
          disabled={needed.length === 0 || !trial}
          error={test.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
