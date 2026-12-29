import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { planConnectionApi } from "@slots/plan-connections";
import { queries } from "../api/queries";
import type { Workspace } from "../api/types";
import {
  Alert,
  Disclosure,
  Hint,
  Loading,
  Notice,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import type {
  PlanConnection,
  PlanConnectionStatus,
} from "../plan-connection-api";
import { Field, localized, useCopy, useI18n, type StatusTone } from "../ui";
import { usePlanAuthorization } from "./use-plan-authorization";

const text = localized(
  {
    title: "ChatGPT Plan",
    description:
      "Your own ChatGPT Plan pays for Runs in this Personal Workspace, and nowhere else. A Shared Workspace never uses it.",
    operator: "Whoever operates this server can read the Plan's tokens.",
    noFallback:
      "If the Plan stops working, Runs wait. They do not switch to other credentials.",
    failed: "Could not read the state of your Plan.",
    states: {
      none: "Not connected",
      active: "Connected",
      needs_reconnection: "Reconnect",
      ineligible: "Not eligible",
    },
    disabled: "This server does not allow Plan usage.",
    ineligible:
      "Your ChatGPT plan or its workspace cannot be used here. Check the plan in ChatGPT.",
    needsReconnection:
      "ChatGPT no longer accepts this connection. Reconnect to let Runs continue.",
    connect: "Connect ChatGPT",
    reconnect: "Reconnect",
    disconnect: "Disconnect",
    usage: "Manage usage at ChatGPT",
    notices: {
      connected: "ChatGPT Plan connected.",
      denied: "You declined the connection.",
      usage_not_granted:
        "ChatGPT did not grant Plan usage. Reconnect and allow it.",
      incomplete: "The connection was not completed. Try again.",
      not_started: "Could not start the connection. Try again.",
      ended: "That sign-in has ended. Check the connection below.",
      expired: "The sign-in ran out of time. Connect again.",
    },
    disconnected: "Disconnected.",
    notRevoked:
      "Aidash deleted the connection, but ChatGPT did not confirm it. Remove it in ChatGPT's settings as well.",
    waiting: "Waiting for your answer in the browser…",
    continue: "Continue in the browser",
    listening:
      "Allow the connection in the browser. This page finishes by itself.",
    blocked:
      "The browser blocked the new window. Open the link, allow the connection, then paste the address of the page you end on.",
    manual: "It does not finish by itself",
    pasteHelp:
      "After you allow the connection, the browser opens a page at 127.0.0.1. Paste its address here, even if the page shows an error. It works once and is not stored.",
    callback: "Address of that page",
    complete: "Complete connection",
    cancel: "Cancel connection",
  },
  {
    title: "ChatGPT Plan",
    description:
      "この個人用ワークスペースの Run の費用を、あなた自身の ChatGPT Plan でまかないます。共有ワークスペースでは使われません。",
    operator: "このサーバーの運用者は、Plan のトークンを読み取れます。",
    noFallback:
      "Plan が使えなくなると、Run は待機します。別の認証情報には切り替わりません。",
    failed: "Plan の状態を読み込めませんでした。",
    states: {
      none: "未接続",
      active: "接続済み",
      needs_reconnection: "再接続が必要",
      ineligible: "利用対象外",
    },
    disabled: "このサーバーでは Plan を使えません。",
    ineligible:
      "お使いの ChatGPT のプラン、またはその Workspace は対象外です。ChatGPT でプランを確認してください。",
    needsReconnection:
      "ChatGPT がこの接続を受け付けなくなりました。再接続すると Run が再開します。",
    connect: "ChatGPT を接続",
    reconnect: "再接続",
    disconnect: "接続を解除",
    usage: "ChatGPT で使用量を管理",
    notices: {
      connected: "ChatGPT Plan を接続しました。",
      denied: "接続は許可されませんでした。",
      usage_not_granted:
        "Plan の使用が許可されていません。再接続して許可してください。",
      incomplete: "接続を完了できませんでした。もう一度お試しください。",
      not_started: "接続を開始できませんでした。もう一度お試しください。",
      ended: "このサインインは終了しています。下の接続状態を確認してください。",
      expired: "サインインの期限が切れました。もう一度接続してください。",
    },
    disconnected: "接続を解除しました。",
    notRevoked:
      "Aidash からは接続を削除しましたが、ChatGPT 側の取り消しは確認できませんでした。ChatGPT の設定でも削除してください。",
    waiting: "ブラウザーでの操作を待っています…",
    continue: "ブラウザーで続ける",
    listening:
      "ブラウザーで接続を許可してください。この画面は自動で完了します。",
    blocked:
      "新しいウィンドウがブロックされました。リンクを開いて許可したあと、最後に表示されたページのアドレスを貼り付けてください。",
    manual: "自動で完了しない場合",
    pasteHelp:
      "許可すると、ブラウザーに 127.0.0.1 のページが開きます。エラーが表示されていても、そのアドレスをここに貼り付けてください。使えるのは一度だけで、保存されません。",
    callback: "表示されたページのアドレス",
    complete: "接続を完了",
    cancel: "接続をやめる",
  },
);

const stateTone: Record<PlanConnection["state"], StatusTone> = {
  active: "success",
  needs_reconnection: "warning",
  ineligible: "danger",
};

/** Why the Plan cannot pay right now, if something is in the way. */
function useObstacle(status: PlanConnectionStatus): string | null {
  const copy = useCopy(text);
  const { t } = useI18n();
  if (status.unavailable === "needs_postgres_secret_store")
    return t("planNeedsPostgres");
  if (status.unavailable === "forbidden_by_deployment")
    return t("deploymentForbidsPlanConnections");
  if (!status.enabled) return copy.disabled;
  switch (status.connection?.state) {
    case "ineligible":
      return copy.ineligible;
    case "needs_reconnection":
      return copy.needsReconnection;
    default:
      return null;
  }
}

/** The person's own ChatGPT Plan. Only their Personal Workspace shows it. */
export function PlanSection({ workspace }: { workspace: Workspace }) {
  const copy = useCopy(text);
  const status = useQuery(queries.plan(workspace.id));
  return (
    <Section title={copy.title} description={copy.description}>
      {status.data ? (
        <PlanState workspace={workspace} status={status.data} />
      ) : status.isError ? (
        <Alert retry={() => void status.refetch()}>{copy.failed}</Alert>
      ) : (
        <Loading />
      )}
      <Hint>
        {copy.noFallback} {copy.operator}
      </Hint>
    </Section>
  );
}

function PlanState({
  workspace,
  status,
}: {
  workspace: Workspace;
  status: PlanConnectionStatus;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const obstacle = useObstacle(status);
  const reload = () =>
    void client.invalidateQueries(queries.plan(workspace.id));
  const plan = usePlanAuthorization(workspace.id, reload);
  const disconnect = useMutation({
    mutationFn: (expected_revision: number) =>
      planConnectionApi.disconnect(workspace.id, { expected_revision }),
    onSettled: reload,
  });
  const { connection } = status;
  const { flow, notice } = plan;
  return (
    <div className="grid gap-3">
      <div className="flex flex-wrap items-center gap-3">
        <StateBadge tone={connection ? stateTone[connection.state] : "neutral"}>
          {copy.states[connection?.state ?? "none"]}
        </StateBadge>
        {status.enabled &&
          connection?.state !== "ineligible" &&
          flow.step === "idle" && (
            <Button
              type="button"
              size="sm"
              disabled={disconnect.isPending}
              onClick={() => {
                disconnect.reset();
                void plan.connect();
              }}
            >
              {connection ? copy.reconnect : copy.connect}
            </Button>
          )}
        {connection && flow.step === "idle" && (
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={disconnect.isPending}
            onClick={() => {
              plan.cancel();
              disconnect.mutate(connection.revision);
            }}
          >
            {copy.disconnect}
          </Button>
        )}
        <a
          className="text-xs text-brand underline underline-offset-2"
          href="https://chatgpt.com/settings/usage"
          target="_blank"
          rel="noopener noreferrer"
        >
          {copy.usage}
        </a>
      </div>
      {obstacle && <Notice tone="warning">{obstacle}</Notice>}
      {disconnect.isError && <Alert>{disconnect.error.message}</Alert>}
      {disconnect.data && (
        <Notice
          role="status"
          tone={disconnect.data.revoked ? "info" : "warning"}
        >
          {disconnect.data.revoked ? copy.disconnected : copy.notRevoked}
        </Notice>
      )}
      {notice && (
        <Notice
          role="status"
          tone={notice === "connected" ? "info" : "warning"}
        >
          {copy.notices[notice]}
        </Notice>
      )}
      {flow.step !== "idle" && (
        <div className="grid gap-3 border-l-2 border-border pl-3">
          {flow.step === "waiting" ? (
            <Loading>{copy.waiting}</Loading>
          ) : (
            <>
              <a
                className="w-fit text-[13px] text-brand underline underline-offset-2"
                href={flow.url}
                target="_blank"
                rel="noopener noreferrer"
                onClick={(event) => {
                  if (plan.openWindow()) event.preventDefault();
                }}
              >
                {copy.continue}
              </a>
              {flow.listening && (
                <Hint role="status">
                  {flow.popupBlocked ? copy.blocked : copy.listening}
                </Hint>
              )}
              <Disclosure
                summary={copy.manual}
                open={!flow.listening || flow.popupBlocked || undefined}
              >
                <form
                  className="grid gap-3"
                  onSubmit={(event) => {
                    event.preventDefault();
                    const form = event.currentTarget;
                    const url = String(new FormData(form).get("callback_url"));
                    // The address is a one-time secret; do not leave it here.
                    form.reset();
                    plan.paste(url.trim());
                  }}
                >
                  <Field label={copy.callback} hint={copy.pasteHelp}>
                    <Input
                      name="callback_url"
                      type="password"
                      autoComplete="off"
                      spellCheck={false}
                      required
                      maxLength={8192}
                      disabled={flow.completing}
                    />
                  </Field>
                  <Button
                    type="submit"
                    size="sm"
                    className="w-fit"
                    disabled={flow.completing}
                  >
                    {copy.complete}
                  </Button>
                </form>
              </Disclosure>
            </>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="w-fit"
            onClick={plan.cancel}
          >
            {copy.cancel}
          </Button>
        </div>
      )}
    </div>
  );
}
