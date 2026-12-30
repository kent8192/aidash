import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { KeyRound, Trash2, Webhook, type LucideIcon } from "lucide-react";
import { useId, useState, type ReactNode } from "react";
import { api } from "../api/client";
import { queries, registry } from "../api/queries";
import type {
  ConfiguratorActionCard,
  Connection,
  Duty,
  TenantSummary,
  Workspace,
} from "../api/types";
import { Loaded } from "../components/form";
import { Alert, Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import { SecretForm } from "../connections/secret-form";
import { TakeOverDialog } from "../duties/duties-page";
import { EnableDialog } from "../duties/enable-dialog";
import { usePeople } from "../people";
import { useTenant } from "../tenants/context";
import { assignsRoles } from "../tenants/model";
import { DeleteTenantDialog } from "../tenants/delete-dialog";
import { localized, useCopy } from "../ui";
import { useWorkspace, WorkspaceProvider } from "../workspaces/context";
import { DeleteWorkspaceDialog } from "../workspaces/delete-dialog";
import { awaitsJoin, mayDelete } from "../workspaces/model";
import { BootstrapCard } from "./bootstrap-card";

type CardOf<Kind extends ConfiguratorActionCard["kind"]> = Extract<
  ConfiguratorActionCard,
  { kind: Kind }
>;
/** Tells the Configurator to go on; missing while a turn runs. */
type Reply = ((prompt: string) => void) | undefined;

const text = localized(
  {
    onlyYou: "Only you can do this. The Configurator cannot do it or see it.",
    goOn: "Go on",

    secret: (name: string) => `Credential of ${name}`,
    secretBody: (provider: string) =>
      `The Configurator prepared a Connection to ${provider} and suggested where it may go. Check every host: the credential can be sent to each of them.`,
    secretGone: "This Connection was removed.",
    secretStored: "The credential is stored.",
    replace: "Replace credential",
    secretReply: (name: string) =>
      `The credential of ${name} is stored. Go on.`,

    webhook: "Signing secret of a webhook",
    webhookOf: (duty: string) => `Signing secret for “${duty}”`,
    webhookBody:
      "Enabling the Duty issues the secret and shows it once, to you alone. Hand it to the service that sends the events.",
    dutyGone: "This Duty was removed.",
    workspaceGone: "This Workspace is not open to you any more.",
    notWebhook: "No webhook starts this Duty, so it needs no secret.",
    joinFirst: (workspace: string) =>
      `The Duty is in ${workspace}, which you have not joined.`,
    join: "Open the Workspace",
    otherRequester: (name: string) =>
      `Only ${name}, who is its Requester, can enable it and issue the secret.`,
    noRequester: "It has no Requester. Take it over first.",
    takeOver: "Take over…",
    issue: "Check, enable and show the secret…",
    enabled:
      "The Duty is enabled, and its secret was already shown. A new one takes a stop: the old secret then no longer works.",
    stop: "Stop the Duty",
    webhookReply: (duty: string) =>
      `“${duty}” is enabled and its signing secret is issued. Go on.`,

    purge: {
      tenant: (name: string) => `Delete the Tenant ${name}`,
      workspace: (name: string) => `Delete the Workspace ${name}`,
    },
    purgeBody: {
      tenant:
        "All its Workspaces, Tasks, files and its Registry go with it. This cannot be undone.",
      workspace:
        "All its Tasks, files, Memory and Collections go with it. This cannot be undone.",
    },
    purged: (name: string) => `${name} is deleted, or not open to you.`,
    ownerOnly: "Only an Owner of a Shared Tenant can delete it.",
    lastWorkspace: "A Tenant keeps its last Workspace.",
    purgeAction: { tenant: "Delete Tenant…", workspace: "Delete Workspace…" },
  },
  {
    onlyYou:
      "あなただけができる操作です。Configurator には実行も閲覧もできません。",
    goOn: "続ける",

    secret: (name) => `${name} の認証情報`,
    secretBody: (provider) =>
      `Configurator が ${provider} への接続を用意し、通信先を提案しました。認証情報はどのホストにも送られるので、1 つずつ確かめてください。`,
    secretGone: "この接続は削除されました。",
    secretStored: "認証情報を保存しました。",
    replace: "認証情報を交換",
    secretReply: (name) => `${name} の認証情報を保存しました。続けてください。`,

    webhook: "Webhook の署名用の秘密の値",
    webhookOf: (duty) => `「${duty}」の署名用の秘密の値`,
    webhookBody:
      "職務を有効にすると秘密の値が発行され、あなたにだけ一度表示されます。イベントを送るサービスに設定してください。",
    dutyGone: "この職務は削除されました。",
    workspaceGone: "このワークスペースは開けなくなりました。",
    notWebhook:
      "この職務は Webhook では始まらないので、秘密の値は必要ありません。",
    joinFirst: (workspace) =>
      `職務は ${workspace} にありますが、あなたはまだ参加していません。`,
    join: "ワークスペースを開く",
    otherRequester: (name) =>
      `有効にして秘密の値を発行できるのは、依頼者の ${name} だけです。`,
    noRequester: "依頼者がいません。先に引き継いでください。",
    takeOver: "引き継ぐ…",
    issue: "確かめて有効にし、秘密の値を表示…",
    enabled:
      "職務は有効で、秘密の値は表示済みです。新しい値を発行するには一度停止します。停止すると、前の値は使えなくなります。",
    stop: "職務を停止",
    webhookReply: (duty) =>
      `「${duty}」を有効にし、署名用の秘密の値を発行しました。続けてください。`,

    purge: {
      tenant: (name) => `テナント ${name} を削除`,
      workspace: (name) => `ワークスペース ${name} を削除`,
    },
    purgeBody: {
      tenant:
        "中のワークスペース、タスク、ファイル、レジストリもすべて削除されます。元には戻せません。",
      workspace:
        "中のタスク、ファイル、メモリー、コレクションもすべて削除されます。元には戻せません。",
    },
    purged: (name) => `${name} は削除されたか、あなたには開けません。`,
    ownerOnly: "共有テナントを削除できるのはオーナーだけです。",
    lastWorkspace: "テナントの最後のワークスペースは削除できません。",
    purgeAction: {
      tenant: "テナントを削除…",
      workspace: "ワークスペースを削除…",
    },
  },
);

/** Something the Configurator asks a person to do, with the means to do it. */
export function ActionCard({
  card,
  reply,
}: {
  card: ConfiguratorActionCard;
  reply: Reply;
}) {
  switch (card.kind) {
    case "secret_input":
      return <SecretCard card={card} reply={reply} />;
    case "issue_webhook_secret":
      return <WebhookCard card={card} reply={reply} />;
    case "confirm_purge":
      return <PurgeCard card={card} />;
    case "bootstrap_connection":
      return <BootstrapCard />;
  }
}

function CardFrame({
  icon: Icon,
  title,
  body,
  children,
}: {
  icon: LucideIcon;
  title: string;
  body?: string;
  children: ReactNode;
}) {
  const copy = useCopy(text);
  const id = useId();
  return (
    <section
      aria-labelledby={id}
      className="grid min-w-0 gap-3 rounded-md border border-warning/40 bg-surface p-3.5"
    >
      <header className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-2.5 gap-y-0.5">
        <Icon aria-hidden className="mt-0.5 size-4 text-warning" />
        <h3
          id={id}
          className="text-[13px] font-semibold [overflow-wrap:anywhere]"
        >
          {title}
        </h3>
        <p className="col-start-2 text-xs text-warning">{copy.onlyYou}</p>
      </header>
      {body && <Hint>{body}</Hint>}
      {children}
    </section>
  );
}

function GoOn({ prompt, reply }: { prompt: string; reply: Reply }) {
  const copy = useCopy(text);
  return (
    <Button
      type="button"
      size="sm"
      disabled={!reply}
      onClick={() => reply?.(prompt)}
    >
      {copy.goOn}
    </Button>
  );
}

function SecretCard({
  card,
  reply,
}: {
  card: CardOf<"secret_input">;
  reply: Reply;
}) {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const connections = useQuery(registry.connections(tenant.id));
  const [saved, setSaved] = useState<Connection>();
  const [replacing, setReplacing] = useState(false);
  return (
    <CardFrame
      icon={KeyRound}
      title={copy.secret(card.name)}
      body={copy.secretBody(card.provider)}
    >
      <Loaded query={connections}>
        {(all) => {
          const listed = all.find(({ id }) => id === card.connection_id);
          // The answer to the form is newer than the list until that is read.
          const connection = listed && (saved ?? listed);
          if (!connection || connection.state === "revoked")
            return <Hint>{copy.secretGone}</Hint>;
          if (connection.state === "active" && !replacing)
            return (
              <>
                <p role="status" className="text-xs text-success">
                  {copy.secretStored}
                </p>
                <div className="flex flex-wrap gap-2">
                  <GoOn prompt={copy.secretReply(card.name)} reply={reply} />
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    onClick={() => setReplacing(true)}
                  >
                    {copy.replace}
                  </Button>
                </div>
              </>
            );
          return (
            <SecretForm
              connection={{
                id: connection.id,
                provider: connection.provider,
                hosts: card.suggested_hosts,
              }}
              saved={(updated) => {
                setSaved(updated);
                setReplacing(false);
              }}
              cancel={replacing ? () => setReplacing(false) : undefined}
            />
          );
        }}
      </Loaded>
    </CardFrame>
  );
}

function WebhookCard({
  card,
  reply,
}: {
  card: CardOf<"issue_webhook_secret">;
  reply: Reply;
}) {
  const copy = useCopy(text);
  const { workspaces } = useTenant();
  const workspace = workspaces.find(({ id }) => id === card.workspace_id);
  if (workspace && !awaitsJoin(workspace))
    return (
      <WorkspaceProvider workspace={workspace}>
        <DutySecret id={card.duty_id} reply={reply} />
      </WorkspaceProvider>
    );
  return (
    <CardFrame icon={Webhook} title={copy.webhook}>
      <Hint>
        {workspace ? copy.joinFirst(workspace.label) : copy.workspaceGone}
      </Hint>
      {workspace && (
        <Button asChild size="sm" variant="outline" className="w-fit">
          <Link to="/w/$ws/duties" params={{ ws: workspace.id }}>
            {copy.join}
          </Link>
        </Button>
      )}
    </CardFrame>
  );
}

function DutySecret({ id, reply }: { id: string; reply: Reply }) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const duties = useQuery(queries.duties(workspace.id));
  const duty = duties.data?.find((entry) => entry.id === id);
  return (
    <CardFrame
      icon={Webhook}
      title={duty ? copy.webhookOf(duty.definition.title) : copy.webhook}
      body={copy.webhookBody}
    >
      <Loaded query={duties}>
        {() =>
          duty ? (
            <DutySteps duty={duty} reply={reply} />
          ) : (
            <Hint>{copy.dutyGone}</Hint>
          )
        }
      </Loaded>
    </CardFrame>
  );
}

function DutySteps({ duty, reply }: { duty: Duty; reply: Reply }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const people = usePeople();
  const { workspace, identity } = useWorkspace();
  const [dialog, setDialog] = useState<"enable" | "take_over">();
  const stop = useMutation({
    mutationFn: () => api.duties.stop(workspace.id, duty.id),
    onSuccess: () => client.invalidateQueries(queries.duties(workspace.id)),
  });
  const close = () => setDialog(undefined);
  const requester = duty.requester_identity_id;
  const step = () => {
    if (duty.definition.trigger.trigger_kind !== "webhook")
      return <Hint>{copy.notWebhook}</Hint>;
    if (requester === null)
      return (
        <>
          <Hint>{copy.noRequester}</Hint>
          <Button
            type="button"
            size="sm"
            className="w-fit"
            onClick={() => setDialog("take_over")}
          >
            {copy.takeOver}
          </Button>
        </>
      );
    if (requester !== identity)
      return <Hint>{copy.otherRequester(people.nameOf(requester))}</Hint>;
    if (duty.status === "enabled")
      return (
        <>
          <Hint role="status">{copy.enabled}</Hint>
          <div className="flex flex-wrap gap-2">
            <GoOn
              prompt={copy.webhookReply(duty.definition.title)}
              reply={reply}
            />
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={stop.isPending}
              onClick={() => stop.mutate()}
            >
              {copy.stop}
            </Button>
          </div>
        </>
      );
    return (
      <Button
        type="button"
        size="sm"
        className="w-fit"
        onClick={() => setDialog("enable")}
      >
        {copy.issue}
      </Button>
    );
  };
  return (
    <>
      {step()}
      {stop.isError && <Alert>{stop.error.message}</Alert>}
      {dialog === "enable" && <EnableDialog duty={duty} close={close} />}
      {dialog === "take_over" && <TakeOverDialog duty={duty} close={close} />}
    </>
  );
}

function PurgeCard({ card }: { card: CardOf<"confirm_purge"> }) {
  const { tenants, workspaces } = useTenant();
  const isTarget = ({ id }: { id: string }) => id === card.target_id;
  return card.target_kind === "tenant" ? (
    <PurgeTenant card={card} tenant={tenants.find(isTarget)} />
  ) : (
    <PurgeWorkspace card={card} workspace={workspaces.find(isTarget)} />
  );
}

function PurgeFrame({
  kind,
  // The name comes from the server's list where there is one: the card's own
  // label was written by the Configurator.
  name,
  blocked,
  dialog,
}: {
  kind: "tenant" | "workspace";
  name: string;
  /** Why it cannot be deleted. */
  blocked: string | null;
  dialog: (close: () => void) => ReactNode;
}) {
  const copy = useCopy(text);
  const [confirming, setConfirming] = useState(false);
  return (
    <CardFrame
      icon={Trash2}
      title={copy.purge[kind](name)}
      body={copy.purgeBody[kind]}
    >
      {blocked ? (
        <Hint role="status">{blocked}</Hint>
      ) : (
        <Button
          type="button"
          size="sm"
          variant="destructive"
          className="w-fit"
          onClick={() => setConfirming(true)}
        >
          {copy.purgeAction[kind]}
        </Button>
      )}
      {confirming && dialog(() => setConfirming(false))}
    </CardFrame>
  );
}

function PurgeTenant({
  card,
  tenant,
}: {
  card: CardOf<"confirm_purge">;
  tenant: TenantSummary | undefined;
}) {
  const copy = useCopy(text);
  return (
    <PurgeFrame
      kind="tenant"
      name={tenant?.label ?? card.label}
      blocked={
        !tenant
          ? copy.purged(card.label)
          : assignsRoles(tenant)
            ? null
            : copy.ownerOnly
      }
      dialog={(close) =>
        tenant && <DeleteTenantDialog tenant={tenant} close={close} />
      }
    />
  );
}

function PurgeWorkspace({
  card,
  workspace,
}: {
  card: CardOf<"confirm_purge">;
  workspace: Workspace | undefined;
}) {
  const copy = useCopy(text);
  const { workspaces } = useTenant();
  return (
    <PurgeFrame
      kind="workspace"
      name={workspace?.label ?? card.label}
      blocked={
        !workspace
          ? copy.purged(card.label)
          : mayDelete(workspace, workspaces)
            ? null
            : copy.lastWorkspace
      }
      dialog={(close) =>
        workspace && (
          <DeleteWorkspaceDialog workspace={workspace} close={close} />
        )
      }
    />
  );
}
