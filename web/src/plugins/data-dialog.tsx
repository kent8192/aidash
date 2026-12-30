import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { statusOf } from "../api/errors";
import { queries, refreshRegistry, registry } from "../api/queries";
import type { Agent, Plugin } from "../api/types";
import { ConfirmDialog, Loaded } from "../components/form";
import {
  Alert,
  Check,
  Facts,
  Hint,
  Notice,
  pairClass,
  Section,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { NativeSelect } from "../components/ui/native-select";
import { formatBytes, formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy, useI18n } from "../ui";
import { orderWorkspaces } from "../workspaces/model";

const text = localized(
  {
    title: (name: string) => `Data of ${name}`,
    keep: "Keep its data between Runs",
    keepHelp:
      "Each saved version belongs to one Workspace, one Agent and this Plugin. When two Runs started from the same version, the later save is refused and that Run is told. The first save stays as it is.",
    saved: "Saved version",
    workspace: "Workspace",
    noWorkspace: "You have not joined a Workspace of this Tenant.",
    agent: "Agent",
    noAgent: "No Agent uses this Plugin yet.",
    none: "This Agent has saved nothing yet.",
    version: "Version",
    updated: "Saved",
    files: "Files",
    clear: "Delete saved data",
    clearTitle: "Delete what this Agent saved?",
    clearBody:
      "The next Run of this Agent starts without this data. Aidash deletes only the version you are looking at.",
    moved: (version: number) =>
      `A Run saved version ${version} while you were looking, so nothing was deleted. Check it before you decide again.`,
  },
  {
    title: (name) => `${name} のデータ`,
    keep: "Run が終わったあともデータを残す",
    keepHelp:
      "保存版は、ワークスペース・エージェント・プラグインの組ごとに 1 つです。2 つの Run が同じ版から始めた場合、後から保存しようとした Run には競合が伝わり、先に保存された内容はそのまま残ります。",
    saved: "保存版",
    workspace: "ワークスペース",
    noWorkspace: "このテナントで参加しているワークスペースがありません。",
    agent: "エージェント",
    noAgent: "このプラグインを使うエージェントはまだありません。",
    none: "このエージェントは、まだ何も保存していません。",
    version: "版",
    updated: "保存日時",
    files: "ファイル",
    clear: "保存データを削除",
    clearTitle: "このエージェントの保存データを削除しますか？",
    clearBody:
      "このエージェントの次の Run は、データのない状態から始まります。削除されるのは、いま表示している版だけです。",
    moved: (version) =>
      `確認している間に Run が第 ${version} 版を保存したため、何も削除していません。内容を確かめてから、もう一度判断してください。`,
  },
);

/** Whether an enabled Plugin keeps data, and what its Agents have saved. */
export function PluginDataDialog({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant, administers } = useTenant();
  const agents = useQuery(registry.agents(tenant.id));
  const keep = useMutation({
    mutationFn: (keeps_data: boolean) =>
      api.plugins.enable(tenant.id, plugin.id, { keeps_data }),
    onSettled: () => refreshRegistry(client, tenant.id, "plugins"),
  });
  return (
    <Modal title={copy.title(plugin.package.name)} close={close}>
      <div className="grid gap-1.5">
        <Check
          checked={plugin.keeps_data}
          disabled={!administers || keep.isPending}
          onChange={(event) => keep.mutate(event.target.checked)}
        >
          {copy.keep}
        </Check>
        <Hint className="pl-[22px]">{copy.keepHelp}</Hint>
        {keep.isError && <Alert>{keep.error.message}</Alert>}
      </div>
      <Section level={3} title={copy.saved}>
        <Loaded query={agents}>
          {(all) => (
            <SavedVersions
              plugin={plugin.id}
              agents={all.filter((agent) =>
                agent.plugin_ids.includes(plugin.id),
              )}
            />
          )}
        </Loaded>
      </Section>
    </Modal>
  );
}

/** What one Agent saved in one Workspace, one of each at a time. */
function SavedVersions({
  plugin,
  agents,
}: {
  plugin: string;
  agents: Agent[];
}) {
  const copy = useCopy(text);
  const { workspaces, workspace } = useTenant();
  const joined = orderWorkspaces(
    workspaces.filter(({ is_member }) => is_member),
  );
  const [ws, setWs] = useState(workspace?.id);
  const [chosen, setChosen] = useState(agents[0]?.id);
  if (chosen === undefined) return <Hint>{copy.noAgent}</Hint>;
  if (ws === undefined) return <Hint>{copy.noWorkspace}</Hint>;
  return (
    <>
      <div className={pairClass}>
        <Field label={copy.workspace}>
          <NativeSelect
            value={ws}
            onChange={(event) => setWs(event.target.value)}
          >
            {joined.map(({ id, label }) => (
              <option key={id} value={id}>
                {label}
              </option>
            ))}
          </NativeSelect>
        </Field>
        <Field label={copy.agent}>
          <NativeSelect
            value={chosen}
            onChange={(event) => setChosen(event.target.value)}
          >
            {agents.map((agent) => (
              <option key={agent.id} value={agent.id}>
                {agent.name}
              </option>
            ))}
          </NativeSelect>
        </Field>
      </div>
      <SavedData
        key={`${ws}:${chosen}`}
        ws={ws}
        plugin={plugin}
        agent={chosen}
      />
    </>
  );
}

function SavedData({
  ws,
  plugin,
  agent,
}: {
  ws: string;
  plugin: string;
  agent: string;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const client = useQueryClient();
  const query = queries.pluginData(ws, agent, plugin);
  const saved = useQuery(query);
  /** The version the person asked to delete; a newer one is not theirs. */
  const [clearing, setClearing] = useState<number>();
  const clear = useMutation({
    mutationFn: (expected_version: number) =>
      api.plugins.saveData(ws, agent, plugin, {
        files: [],
        expected_version,
      }),
    onSettled: async () => {
      await client.invalidateQueries(query);
      setClearing(undefined);
    },
  });
  const moved = statusOf(clear.error) === 409;
  return (
    <Loaded query={saved}>
      {(data) => (
        <div className="grid gap-3">
          {moved && (
            <Notice tone="warning" role="alert">
              {copy.moved(data.version)}
            </Notice>
          )}
          {clear.isError && !moved && <Alert>{clear.error.message}</Alert>}
          {data.files.length === 0 ? (
            <Hint>{copy.none}</Hint>
          ) : (
            <>
              <Facts
                items={[
                  [copy.version, data.version, true],
                  ...(data.updated_at
                    ? [
                        [
                          copy.updated,
                          formatDateTime(data.updated_at, locale),
                          true,
                        ] as const,
                      ]
                    : []),
                ]}
              />
              <ul
                aria-label={copy.files}
                className="grid max-h-52 gap-1 overflow-y-auto font-mono text-[11px] text-muted-foreground"
              >
                {data.files.map((file) => (
                  <li key={file.path} className="flex gap-3">
                    <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                      {file.path}
                    </span>
                    <span className="shrink-0 text-faint">
                      {formatBytes(file.size_bytes, locale)}
                    </span>
                  </li>
                ))}
              </ul>
              <Button
                type="button"
                variant="destructive"
                size="sm"
                className="w-fit"
                onClick={() => {
                  clear.reset();
                  setClearing(data.version);
                }}
              >
                {copy.clear}
              </Button>
            </>
          )}
          {clearing !== undefined && (
            <ConfirmDialog
              title={copy.clearTitle}
              label={copy.clear}
              pending={clear.isPending}
              error={null}
              confirm={() => clear.mutate(clearing)}
              close={() => setClearing(undefined)}
            >
              <p>{copy.clearBody}</p>
            </ConfirmDialog>
          )}
        </div>
      )}
    </Loaded>
  );
}
