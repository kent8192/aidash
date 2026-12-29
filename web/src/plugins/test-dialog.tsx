import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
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
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import {
  declaredComponents,
  serversOf,
  trialOf,
  type TrialDraft,
} from "./model";
import { CheckReport, useComponentName } from "./report";

const text = localized(
  {
    title: (name: string) => `Test ${name}`,
    help: "Aidash loads this exact copy in an isolated environment and tries what you select. Nothing is published, and a passing test does not enable the Plugin.",
    needed: "What the workflow needs",
    neededHelp:
      "A selected part that is skipped, missing or does not work fails the test, even when the rest loads.",
    calls: "Tool calls to try",
    callsHelp:
      "Give at least one call for each server. That a server answers does not show that its tools work.",
    server: "Server",
    tool: "Tool",
    arguments: "Arguments (JSON)",
    addCall: "Add a call",
    removeCall: (number: number) => `Remove call ${number}`,
    run: "Run the test",
    running: "Testing in isolation. This can take a few minutes.",
    result: "Result",
    passed: "Passed",
    failed: "Did not pass",
  },
  {
    title: (name) => `${name} を検査`,
    help: "この固定版を隔離した環境で読み込み、選んだ部品を実際に動かします。外部には何も公開されず、合格しても自動では有効になりません。",
    needed: "必要な部品",
    neededHelp:
      "選んだ部品が読み飛ばされたり、見つからなかったり、動かなかったりすると不合格です。ほかの部分を読み込めても変わりません。",
    calls: "試すツールの呼び出し",
    callsHelp:
      "サーバーごとに 1 回以上の呼び出しを書いてください。サーバーが応答しただけでは、ツールが動くとは確かめられません。",
    server: "サーバー",
    tool: "ツール",
    arguments: "引数（JSON）",
    addCall: "呼び出しを追加",
    removeCall: (number) => `呼び出し ${number} を削除`,
    run: "検査を実行",
    running: "隔離した環境で検査しています。数分かかることがあります。",
    result: "結果",
    passed: "合格",
    failed: "不合格",
  },
);

const sameComponent = (left: PluginComponent, right: PluginComponent) =>
  JSON.stringify(left) === JSON.stringify(right);

/** Tries the pinned copy in isolation against what its workflow needs. */
export function TestDialog({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) {
  const copy = useCopy(text);
  const nameOf = useComponentName();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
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
      api.plugins.test(workspace.id, plugin.id, asked),
    onSettled: () => client.invalidateQueries(queries.plugins(workspace.id)),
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
}
