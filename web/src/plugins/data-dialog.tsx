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
    title: (name: string) => `Plugin storage: ${name}`,
    keep: "Persist Plugin data across Runs",
    keepHelp:
      "Maintains one versioned snapshot per Workspace, Agent, and Plugin. Concurrent saves against a stale version fail with a conflict so earlier writes are never silently overwritten.",
    saved: "Stored snapshot",
    workspace: "Workspace",
    noWorkspace: "You aren't a member of any Workspace in this Tenant.",
    agent: "Agent",
    noAgent: "No Agents currently bind this Plugin.",
    none: "No persisted data saved for this Agent yet.",
    version: "Version",
    updated: "Last saved",
    files: "Stored files",
    clear: "Clear stored data",
    clearTitle: "Clear this Agent's stored Plugin data?",
    clearBody:
      "The next Run will start with empty Plugin storage. Only the currently displayed version will be cleared.",
    moved: (version: number) =>
      `A Run saved v${version} while you were viewing this dialog, so deletion was aborted. Review the latest snapshot before retrying.`,
  },
  {
    title: (name) => `保存データの管理: ${name}`,
    keep: "Run 間でプラグインデータを永続化する",
    keepHelp:
      "ワークスペース・エージェント・プラグインの組み合わせごとにバージョン付きで保存します。古いバージョンへの同時保存は競合エラーとなり、先行データを上書きしません。",
    saved: "保存済みスナップショット",
    workspace: "ワークスペース",
    noWorkspace: "このテナント内に参加済みのワークスペースがありません。",
    agent: "エージェント",
    noAgent: "このプラグインを利用しているエージェントはまだありません。",
    none: "このエージェントの保存データはまだありません。",
    version: "バージョン",
    updated: "最終保存日時",
    files: "保存ファイル一覧",
    clear: "保存データを消去",
    clearTitle: "このエージェントの保存データを消去しますか？",
    clearBody:
      "次回の Run は空のストレージから開始されます。現在表示中のバージョンのみが消去対象です。",
    moved: (version) =>
      `確認中に別の Run が v${version} を保存したため、消去を中止しました。最新の内容を確認してから再実行してください。`,
  },
);

/** Whether an enabled Plugin keeps data, and what its Agents have saved. */
export const PluginDataDialog = ({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) => {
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
};

/** What one Agent saved in one Workspace, one of each at a time. */
const SavedVersions = ({
  plugin,
  agents,
}: {
  plugin: string;
  agents: Agent[];
}) => {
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
};

const SavedData = ({
  ws,
  plugin,
  agent,
}: {
  ws: string;
  plugin: string;
  agent: string;
}) => {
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
};
