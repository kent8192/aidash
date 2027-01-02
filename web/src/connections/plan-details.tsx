import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { planConnectionApi } from "@slots/plan-connections";
import { queries } from "../api/queries";
import { onSubmit } from "../components/form";
import {
  Alert,
  Disclosure,
  Hint,
  Loading,
  Notice,
  Sentences,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import type { PlanConnectionStatus } from "../plan-connection-api";
import { useTenant } from "../tenants/context";
import { Field, localized, useCopy, useI18n } from "../ui";
import { usePlanAuthorization } from "./use-plan-authorization";

const text = localized(
  {
    about:
      "Connect your personal ChatGPT Plan to power internal Models across your Personal Tenant. Shared Tenants never use personal plans.",
    operator:
      "Note: the operator of this server can access stored Plan OAuth tokens.",
    noFallback:
      "If the Plan becomes unavailable, dependent Runs pause rather than falling back to other credentials.",
    failed: "Unable to load ChatGPT Plan status.",
    disabled: "ChatGPT Plan connections are disabled on this server.",
    ineligible:
      "Your ChatGPT subscription or workspace isn't eligible for Plan connections. Check your subscription settings in ChatGPT.",
    needsReconnection:
      "ChatGPT revoked or expired this connection. Reconnect to resume paused Runs.",
    connect: "Connect ChatGPT Plan",
    reconnect: "Reconnect",
    disconnect: "Disconnect",
    usage: "View usage on ChatGPT",
    notices: {
      connected: "ChatGPT Plan connected successfully.",
      denied: "Authorization was declined.",
      usage_not_granted:
        "Plan usage permission wasn't granted. Reconnect and approve usage access.",
      incomplete: "Authorization didn't finish. Please try again.",
      not_started: "Couldn't initiate authorization. Please try again.",
      ended: "That authorization session has ended. Review your status below.",
      expired: "The authorization session timed out. Start again.",
    },
    disconnected: "ChatGPT Plan disconnected.",
    notRevoked:
      "Removed from Aidash, but revocation on ChatGPT couldn't be confirmed. Revoke access in ChatGPT settings as well.",
    waiting: "Waiting for browser authorization…",
    continue: "Continue in browser",
    listening:
      "Approve access in your browser — this screen will update automatically.",
    blocked:
      "Your browser blocked the popup window. Open the link manually, approve access, and paste the final redirect URL below.",
    manual: "Complete manually",
    pasteHelp:
      "After approving, your browser redirects to 127.0.0.1 (an error page is expected). Paste the full URL below — it is single-use and never saved.",
    callback: "Redirect callback URL",
    complete: "Finish connection",
    cancel: "Cancel",
  },
  {
    about:
      "個人の ChatGPT Plan を連携すると、この個人テナント内の内部モデル利用料に充当できます。共有テナントで使用されることはありません。",
    operator:
      "補足: このサーバーの管理者は Plan 接続用トークンにアクセス可能です。",
    noFallback:
      "Plan が利用できなくなった場合、Run は一時停止し、他の認証情報へ自動フォールバックしません。",
    failed: "ChatGPT Plan の接続状態を取得できませんでした。",
    disabled: "このサーバーでは ChatGPT Plan 接続が無効化されています。",
    ineligible:
      "お使いの ChatGPT プランまたはワークスペースは対象外です。ChatGPT 側のプラン設定をご確認ください。",
    needsReconnection:
      "ChatGPT 側でこの接続が無効になりました。Run を再開するには再接続してください。",
    connect: "ChatGPT Plan を接続",
    reconnect: "再接続",
    disconnect: "接続を解除",
    usage: "ChatGPT で利用状況を確認",
    notices: {
      connected: "ChatGPT Plan を接続しました。",
      denied: "認証が拒否されました。",
      usage_not_granted:
        "Plan 利用の権限が付与されませんでした。再接続して許可してください。",
      incomplete: "接続処理が完了しませんでした。もう一度お試しください。",
      not_started: "接続処理を開始できませんでした。もう一度お試しください。",
      ended: "認証セッションは終了しています。下のステータスをご確認ください。",
      expired: "認証セッションがタイムアウトしました。再度接続してください。",
    },
    disconnected: "ChatGPT Plan の接続を解除しました。",
    notRevoked:
      "Aidash 側からは削除しましたが、ChatGPT 側での失効確認に失敗しました。ChatGPT の設定画面からも連携を解除してください。",
    waiting: "ブラウザでの認証を待機中…",
    continue: "ブラウザで続行",
    listening:
      "ブラウザでアクセスを許可してください。完了すると自動でこの画面に反映されます。",
    blocked:
      "ポップアップがブロックされました。下のリンクを手動で開いて許可し、最後に遷移したページの URL を貼り付けてください。",
    manual: "手動で完了する",
    pasteHelp:
      "許可後に 127.0.0.1 のページへリダイレクトされます（エラー表示になっても問題ありません）。その URL 全体を貼り付けてください（1 回限り使用・保存なし）。",
    callback: "リダイレクト先 URL",
    complete: "接続を完了",
    cancel: "キャンセル",
  },
);

/** Why the Plan cannot pay right now, if something is in the way. */
const useObstacle = (status: PlanConnectionStatus): string | null => {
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
};

/** Everything about the person's own ChatGPT Plan. */
export const PlanDetails = () => {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const status = useQuery(queries.plan(tenant.id));
  return (
    <>
      <Hint>{copy.about}</Hint>
      {status.data ? (
        <PlanConnectionState tenant={tenant.id} status={status.data} />
      ) : status.isError ? (
        <Alert retry={() => void status.refetch()}>{copy.failed}</Alert>
      ) : (
        <Loading />
      )}
      <Hint>
        <Sentences of={[copy.noFallback, copy.operator]} />
      </Hint>
    </>
  );
};

const PlanConnectionState = ({
  tenant,
  status,
}: {
  tenant: string;
  status: PlanConnectionStatus;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const obstacle = useObstacle(status);
  const reload = () => void client.invalidateQueries(queries.plan(tenant));
  const plan = usePlanAuthorization(tenant, reload);
  const disconnect = useMutation({
    mutationFn: (expected_revision: number) =>
      planConnectionApi.disconnect(tenant, { expected_revision }),
    onSettled: reload,
  });
  const { connection } = status;
  const { flow, notice } = plan;
  return (
    <div className="grid gap-3">
      <div className="flex flex-wrap items-center gap-3">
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
                  onSubmit={onSubmit((data, form) => {
                    // The address is a one-time secret; do not leave it here.
                    form.reset();
                    plan.paste(String(data.get("callback_url")).trim());
                  })}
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
};
