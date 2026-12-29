import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Plug, Plus } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Connection, Model } from "../api/types";
import { ConfirmDialog, Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  Hint,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDate, nameIn } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { offersPlanConnection, usableModels } from "../workspaces/model";
import { ConnectionDialog } from "./connection-dialog";
import { connectionTone } from "./model";
import { ModelDialog } from "./model-dialog";
import { PlanSection } from "./plan-section";
import { ProviderMark } from "./provider-mark";

const text = localized<{
  title: string;
  connections: string;
  connectionsBody: string;
  ownerOnly: string;
  shared: string;
  add: string;
  empty: string;
  emptyBody: string;
  states: Record<Connection["state"], string>;
  signIn: string;
  account: string;
  hosts: string;
  operations: string;
  added: string;
  scope: string;
  remove: (label: string) => string;
  removeAction: string;
  removeBody: string;
  models: string;
  modelsBody: string;
  addModel: string;
  noModels: string;
  noModelsBody: string;
  plan: string;
  gone: string;
}>(
  {
    title: "Connections and models",
    connections: "Connections",
    connectionsBody:
      "Each one holds a credential and the limits the Owner set for it. A call that changes or discloses something still asks for consent.",
    ownerOnly:
      "Only the Owner of this Workspace changes Connections and models.",
    shared:
      "This Workspace pays only through its own Connections. A Member's ChatGPT Plan is never used here, not even when no Connection works.",
    add: "Add a Connection",
    empty: "No Connections yet",
    emptyBody: "Add one so that Agents can reach a model or a service.",
    states: {
      pending: "Sign-in needed",
      active: "Active",
      needs_reconnection: "Sign-in ended",
      revoked: "Revoked",
    },
    signIn: "To sign in, remove this Connection and add it again.",
    account: "Account",
    hosts: "Hosts",
    operations: "Operations",
    added: "Added",
    scope: "What it may do",
    remove: (label) => `Remove ${label}`,
    removeAction: "Remove Connection",
    removeBody:
      "Calls that are under way stop at once, and Tasks that need this Connection wait. Models that it pays for can no longer be used.",
    models: "Models",
    modelsBody: "What the Workspace's Agents can run on.",
    addModel: "Add a model",
    noModels: "No models yet",
    noModelsBody: "Without a model no Agent can work.",
    plan: "ChatGPT Plan",
    gone: "Connection removed",
  },
  {
    title: "接続とモデル",
    connections: "接続",
    connectionsBody:
      "それぞれの接続は、認証情報とオーナーが決めた範囲を持ちます。何かを変更したり外部に渡したりする呼び出しには、範囲内でも同意を求めます。",
    ownerOnly:
      "接続とモデルを変更できるのは、このワークスペースのオーナーだけです。",
    shared:
      "このワークスペースの費用は、ここに登録した接続だけで支払われます。使える接続がないときでも、メンバー個人の ChatGPT Plan が使われることはありません。",
    add: "接続を追加",
    empty: "接続はまだありません",
    emptyBody:
      "追加すると、エージェントがモデルや外部サービスを使えるようになります。",
    states: {
      pending: "サインインが必要",
      active: "利用可能",
      needs_reconnection: "サインインの期限切れ",
      revoked: "取り消し済み",
    },
    signIn: "サインインするには、この接続を削除してから追加し直してください。",
    account: "アカウント",
    hosts: "ホスト",
    operations: "操作",
    added: "追加日",
    scope: "許可している範囲",
    remove: (label) => `${label} を削除`,
    removeAction: "接続を削除",
    removeBody:
      "進行中の通信はすぐに止まり、この接続が必要なタスクは待機します。この接続で支払っていたモデルも使えなくなります。",
    models: "モデル",
    modelsBody: "このワークスペースのエージェントが使えるモデルです。",
    addModel: "モデルを追加",
    noModels: "モデルはまだありません",
    noModelsBody: "モデルがないと、エージェントは作業できません。",
    plan: "ChatGPT Plan",
    gone: "削除済みの接続",
  },
);

export function ConnectionsPage() {
  const copy = useCopy(text);
  const { workspace, identity, owner } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  const [dialog, setDialog] = useState<"connection" | "model">();
  const [removing, setRemoving] = useState<Connection>();
  const close = () => setDialog(undefined);
  const add = owner && (
    <Button
      type="button"
      variant="outline"
      size="sm"
      onClick={() => setDialog("connection")}
    >
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} />
      <MainColumn>
        {!owner && <Notice>{copy.ownerOnly}</Notice>}
        {workspace.kind === "shared" && <Hint>{copy.shared}</Hint>}
        {offersPlanConnection(workspace, identity) && (
          <PlanSection workspace={workspace} />
        )}
        <Section
          title={copy.connections}
          description={copy.connectionsBody}
          action={add}
        >
          <Loaded query={connections}>
            {(all) =>
              all.length === 0 ? (
                <EmptyState icon={<Plug />} title={copy.empty}>
                  {copy.emptyBody}
                </EmptyState>
              ) : (
                <RowList>
                  {all.map((connection) => (
                    <ConnectionRow
                      key={connection.id}
                      connection={connection}
                      remove={() => setRemoving(connection)}
                    />
                  ))}
                </RowList>
              )
            }
          </Loaded>
        </Section>
        <ModelsSection
          connections={connections.data}
          add={() => setDialog("model")}
        />
      </MainColumn>
      {dialog === "connection" && <ConnectionDialog close={close} />}
      {dialog === "model" && <ModelDialog close={close} />}
      {removing && (
        <RemoveDialog
          connection={removing}
          close={() => setRemoving(undefined)}
        />
      )}
    </>
  );
}

function ConnectionRow({
  connection,
  remove,
}: {
  connection: Connection;
  remove: () => void;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { owner } = useWorkspace();
  const { label, provider, account, state } = connection;
  return (
    <div className="grid gap-1 py-2.5">
      <div className="flex min-w-0 items-center gap-3">
        <ProviderMark provider={provider} />
        <span className="min-w-0 flex-1">
          <span className="block truncate text-[13px] font-medium">
            {label}
          </span>
          <span className="block truncate text-[11px] text-faint">
            {provider}
          </span>
        </span>
        <StateBadge tone={connectionTone[state]}>
          {copy.states[state]}
        </StateBadge>
        {owner && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            aria-label={copy.remove(label)}
            onClick={remove}
          >
            {copy.removeAction}
          </Button>
        )}
      </div>
      {owner && (state === "pending" || state === "needs_reconnection") && (
        <Hint>{copy.signIn}</Hint>
      )}
      <Disclosure summary={copy.scope}>
        <Facts
          items={[
            ...(account ? [[copy.account, account] as const] : []),
            [copy.hosts, connection.destinations.join(", "), true],
            [copy.operations, connection.operations.join(", "), true],
            [copy.added, formatDate(connection.created_at, locale)],
          ]}
        />
      </Disclosure>
    </div>
  );
}

function ModelsSection({
  connections,
  add,
}: {
  connections: Connection[] | undefined;
  add: () => void;
}) {
  const copy = useCopy(text);
  const { workspace, owner } = useWorkspace();
  const models = useQuery(queries.models(workspace.id));
  const payer = ({ source }: Model) =>
    source.kind === "chatgpt_plan"
      ? copy.plan
      : nameIn(
          connections,
          source.connection_id,
          ({ label }) => label,
          copy.gone,
        );
  return (
    <Section
      title={copy.models}
      description={copy.modelsBody}
      action={
        owner && (
          <Button type="button" variant="outline" size="sm" onClick={add}>
            <Plus aria-hidden />
            {copy.addModel}
          </Button>
        )
      }
    >
      <Loaded query={models}>
        {(all) => {
          const usable = usableModels(workspace, all);
          return usable.length === 0 ? (
            <EmptyState title={copy.noModels}>{copy.noModelsBody}</EmptyState>
          ) : (
            <RowList>
              {usable.map((model) => (
                <div
                  key={model.id}
                  className="flex min-h-11 min-w-0 items-center gap-3 py-1.5"
                >
                  <ProviderMark provider={model.provider} />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[13px] font-medium">
                      {model.label}
                    </span>
                    <span className="block truncate font-mono text-[11px] text-faint">
                      {model.slug}
                    </span>
                  </span>
                  <span className="truncate text-xs text-muted-foreground">
                    {payer(model)}
                  </span>
                </div>
              ))}
            </RowList>
          );
        }}
      </Loaded>
    </Section>
  );
}

function RemoveDialog({
  connection,
  close,
}: {
  connection: Connection;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const remove = useMutation({
    mutationFn: () => api.connections.remove(workspace.id, connection.id),
    onSuccess: async () => {
      close();
      await Promise.all([
        client.invalidateQueries(queries.connections(workspace.id)),
        client.invalidateQueries(queries.models(workspace.id)),
      ]);
    },
  });
  return (
    <ConfirmDialog
      title={copy.remove(connection.label)}
      label={copy.removeAction}
      pending={remove.isPending}
      error={remove.error}
      confirm={() => remove.mutate()}
      close={close}
    >
      <p>{copy.removeBody}</p>
    </ConfirmDialog>
  );
}
