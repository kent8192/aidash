import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  CreditCard,
  KeyRound,
  Trash2,
  Webhook,
  type LucideIcon,
} from "lucide-react";
import { useId, useState, type ReactNode } from "react";
import { api } from "../api/client";
import { queries, registry } from "../api/queries";
import type {
  ConfiguratorActionCard,
  ConfiguratorPayer,
  ConfiguratorPayerLoss,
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
import { configuratorCopy } from "./copy";

type CardOf<Kind extends ConfiguratorActionCard["kind"]> = Extract<
  ConfiguratorActionCard,
  { kind: Kind }
>;
/** Tells the Configurator to go on; missing while a turn runs. */
type Reply = ((prompt: string) => void) | undefined;
export type Approval = {
  /** Who may already pay in this session besides the first one. */
  approved: readonly ConfiguratorPayer[];
  /** Lets somebody else pay; only the newest message can still ask for it. */
  approve?: (payer: ConfiguratorPayer) => void;
};

const text = localized(
  {
    onlyYou:
      "Direct human action required — the Configurator cannot perform or view this.",
    goOn: "Continue",

    secret: (name: string) => `Enter credential for ${name}`,
    secretBody: (provider: string) =>
      `A Connection draft for ${provider} is ready with suggested hosts. Verify every destination before saving — this credential will be attached to requests to those hosts.`,
    secretGone: "This Connection has been deleted.",
    secretStored: "Credential saved securely.",
    replace: "Rotate credential",
    secretReply: (name: string) =>
      `Credential for ${name} is now saved. Please continue.`,

    webhook: "Webhook signing secret",
    webhookOf: (duty: string) => `Webhook signing secret for "${duty}"`,
    webhookBody:
      "Enabling this Duty generates a signing secret displayed once to you alone. Configure it in the sender service to verify requests.",
    dutyGone: "This Duty has been deleted.",
    workspaceGone: "You no longer have access to this Workspace.",
    notWebhook:
      "This Duty doesn't use a webhook trigger, so no signing secret is needed.",
    joinFirst: (workspace: string) =>
      `This Duty belongs to "${workspace}", which you haven't joined yet.`,
    join: "Open Workspace",
    otherRequester: (name: string) =>
      `Only ${name} (the Requester) can enable this Duty and issue its signing secret.`,
    noRequester: "This Duty has no active Requester. Take ownership first.",
    takeOver: "Take ownership…",
    issue: "Review, enable & reveal secret…",
    enabled:
      "This Duty is already active and its secret was revealed. To issue a new secret, stop the Duty first (invalidating the current secret).",
    stop: "Stop Duty",
    webhookReply: (duty: string) =>
      `"${duty}" is now enabled and its signing secret has been issued. Please continue.`,

    lost: {
      usage_limit: (payer: string) => `Usage limit reached: ${payer}`,
      disconnected: (payer: string) => `No longer connected: ${payer}`,
      refused: (payer: string) => `Request refused: ${payer}`,
      unavailable: (payer: string) => `Not responding: ${payer}`,
    } satisfies Record<ConfiguratorPayerLoss, (payer: string) => string>,
    approveBody: (payer: string, model: string) =>
      `To go on, ${model} can answer instead, paid through: ${payer}.`,
    approveHint:
      "Nothing switches without your approval. It counts for this session only.",
    approve: (payer: string) => `Approve & continue with ${payer}`,
    approved: "Approved for this session.",
    approvalOver: "This request is over. Send a new message to continue.",

    purge: {
      tenant: (name: string) => `Delete Tenant "${name}"`,
      workspace: (name: string) => `Delete Workspace "${name}"`,
    },
    purgeBody: {
      tenant:
        "Permanently deletes all Workspaces, Tasks, files, and Registry entries. This cannot be undone.",
      workspace:
        "Permanently deletes all Tasks, files, Memory, and Collections in this Workspace. This cannot be undone.",
    },
    purged: (name: string) =>
      `"${name}" has already been deleted or is no longer accessible.`,
    ownerOnly: "Only a Tenant Owner can delete a Shared Tenant.",
    lastWorkspace: "A Tenant must keep at least one Workspace.",
    purgeAction: { tenant: "Delete Tenant…", workspace: "Delete Workspace…" },
  },
  {
    onlyYou:
      "この操作は本人の手動実行が必要です。Configurator は実行・閲覧できません。",
    goOn: "続行",

    secret: (name) => `${name} の認証情報を登録`,
    secretBody: (provider) =>
      `${provider} 向けの接続下書きと推奨ホストを用意しました。認証情報は記載された全ホストへ送信されるため、許可ホストを確認のうえ登録してください。`,
    secretGone: "この接続は削除されました。",
    secretStored: "認証情報を安全に保存しました。",
    replace: "認証情報を更新",
    secretReply: (name) =>
      `${name} の認証情報を保存しました。設定を続けてください。`,

    webhook: "Webhook 署名シークレット",
    webhookOf: (duty) => `「${duty}」の Webhook 署名シークレット`,
    webhookBody:
      "定期タスクを有効化すると署名シークレットが生成され、あなたにのみ 1 回限り表示されます。イベント送信元のサービスへ設定してください。",
    dutyGone: "この定期タスクは削除されました。",
    workspaceGone: "このワークスペースへのアクセス権がありません。",
    notWebhook:
      "この定期タスクは Webhook トリガーではないため、署名シークレットは不要です。",
    joinFirst: (workspace) =>
      `この定期タスクは未参加のワークスペース「${workspace}」にあります。`,
    join: "ワークスペースを開く",
    otherRequester: (name) =>
      `有効化とシークレット発行を行えるのは依頼者の ${name} のみです。`,
    noRequester: "依頼者が不在です。先に引き継ぎを行ってください。",
    takeOver: "引き継ぐ…",
    issue: "内容を確認して有効化・シークレット発行…",
    enabled:
      "この定期タスクは有効化済みで、シークレットも発行済みです。再発行するには一度停止してください（既存のシークレットは無効になります）。",
    stop: "定期タスクを停止",
    webhookReply: (duty) =>
      `「${duty}」を有効化し、署名シークレットを発行しました。設定を続けてください。`,

    lost: {
      usage_limit: (payer) => `「${payer}」の利用上限に達しました`,
      disconnected: (payer) => `「${payer}」の接続が切れています`,
      refused: (payer) => `「${payer}」でリクエストが拒否されました`,
      unavailable: (payer) => `「${payer}」が応答していません`,
    },
    approveBody: (payer, model) =>
      `支払い元を「${payer}」に替え、${model} で続行できます。`,
    approveHint:
      "承認なしに自動で切り替わることはありません。承認はこのセッション内でのみ有効です。",
    approve: (payer) => `承認して「${payer}」で続行`,
    approved: "このセッションでの使用を承認済みです。",
    approvalOver:
      "この確認は終了しています。続けるには新しいメッセージを送信してください。",

    purge: {
      tenant: (name) => `テナント「${name}」を削除`,
      workspace: (name) => `ワークスペース「${name}」を削除`,
    },
    purgeBody: {
      tenant:
        "すべてのワークスペース・タスク・ファイル・レジストリが完全に削除されます。元に戻せません。",
      workspace:
        "このワークスペース内の全タスク・ファイル・メモリ・コレクションが完全に削除されます。元に戻せません。",
    },
    purged: (name) => `「${name}」はすでに削除されたか、アクセスできません。`,
    ownerOnly: "共有テナントを削除できるのはテナントオーナーのみです。",
    lastWorkspace: "テナントには最低 1 つのワークスペースが必要です。",
    purgeAction: {
      tenant: "テナントを削除…",
      workspace: "ワークスペースを削除…",
    },
  },
);

/** Something the Configurator asks a person to do, with the means to do it. */
export const ActionCard = ({
  card,
  reply,
  ...approval
}: {
  card: ConfiguratorActionCard;
  reply: Reply;
} & Approval) => {
  switch (card.kind) {
    case "secret_input":
      return <SecretCard card={card} reply={reply} />;
    case "issue_webhook_secret":
      return <WebhookCard card={card} reply={reply} />;
    case "confirm_purge":
      return <PurgeCard card={card} />;
    case "approve_payer":
      return <ApproveCard card={card} {...approval} />;
    case "bootstrap_connection":
      return <BootstrapCard />;
  }
};

const ApproveCard = ({
  card: { from, to, reason },
  approved,
  approve,
}: { card: CardOf<"approve_payer"> } & Approval) => {
  const copy = useCopy(text);
  const { payers } = useCopy(configuratorCopy);
  const payer = payers[to.payer];
  return (
    <CardFrame
      icon={CreditCard}
      title={copy.lost[reason](payers[from])}
      body={copy.approveBody(payer, to.label)}
    >
      {approve ? (
        <>
          <Button
            type="button"
            size="sm"
            className="w-fit"
            onClick={() => approve(to.payer)}
          >
            {copy.approve(payer)}
          </Button>
          <Hint>{copy.approveHint}</Hint>
        </>
      ) : (
        <Hint role="status">
          {approved.includes(to.payer) ? copy.approved : copy.approvalOver}
        </Hint>
      )}
    </CardFrame>
  );
};

const CardFrame = ({
  icon: Icon,
  title,
  body,
  children,
}: {
  icon: LucideIcon;
  title: string;
  body?: string;
  children: ReactNode;
}) => {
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
};

const GoOn = ({ prompt, reply }: { prompt: string; reply: Reply }) => {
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
};

const SecretCard = ({
  card,
  reply,
}: {
  card: CardOf<"secret_input">;
  reply: Reply;
}) => {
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
};

const WebhookCard = ({
  card,
  reply,
}: {
  card: CardOf<"issue_webhook_secret">;
  reply: Reply;
}) => {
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
};

const DutySecret = ({ id, reply }: { id: string; reply: Reply }) => {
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
};

const DutySteps = ({ duty, reply }: { duty: Duty; reply: Reply }) => {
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
};

const PurgeCard = ({ card }: { card: CardOf<"confirm_purge"> }) => {
  const { tenants, workspaces } = useTenant();
  const isTarget = ({ id }: { id: string }) => id === card.target_id;
  return card.target_kind === "tenant" ? (
    <PurgeTenant card={card} tenant={tenants.find(isTarget)} />
  ) : (
    <PurgeWorkspace card={card} workspace={workspaces.find(isTarget)} />
  );
};

const PurgeFrame = ({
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
}) => {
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
};

const PurgeTenant = ({
  card,
  tenant,
}: {
  card: CardOf<"confirm_purge">;
  tenant: TenantSummary | undefined;
}) => {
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
};

const PurgeWorkspace = ({
  card,
  workspace,
}: {
  card: CardOf<"confirm_purge">;
  workspace: Workspace | undefined;
}) => {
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
};
