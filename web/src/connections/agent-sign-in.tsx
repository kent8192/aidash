import { useMutation, useQueryClient } from "@tanstack/react-query";
import { harnessNames } from "../agents/engine";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { AgentHarness, ExternalAgentProfile } from "../api/types";
import { onSubmit } from "../components/form";
import { Alert, Hint, Loading, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { OutsidePage } from "../components/outside-page";
import { Input } from "../components/ui/input";
import { formatCountdown, formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { Field, localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { signInCopy } from "./copy";
import { useAgentSignIn } from "./use-agent-sign-in";

const text = localized<{
  about: string;
  signIn: string;
  signInLabel: (name: string) => string;
  again: string;
  againLabel: (name: string) => string;
  signOut: string;
  signOutLabel: (name: string) => string;
  since: (time: string) => string;
  ended: string;
  waiting: string;
  continue: string;
  steps: string;
  callback: string;
  complete: string;
  cancel: string;
  left: (time: string) => string;
  notices: { failed: string; refused: string; expired: string };
}>(
  {
    about:
      "Link your personal subscription to run External Agents inside this Personal Tenant. Shared Tenants never use personal profiles and bill exclusively through Registry Connections.",
    signIn: "Sign in",
    signInLabel: (name) => `Sign in to ${name}`,
    again: "Reconnect",
    againLabel: (name) => `Reconnect ${name}`,
    signOut: "Sign out",
    signOutLabel: (name) => `Sign out of ${name}`,
    since: (time) => `connected ${time}`,
    ended:
      "Runs depending on this sign-in are paused until you re-authenticate.",
    waiting: "Waiting for browser authorization…",
    continue: "Continue in browser",
    steps:
      "Approve access in your browser. It will redirect to a localhost URL (an error page is expected) — paste the full URL below. It is single-use and never stored.",
    callback: "Redirect callback URL",
    complete: "Complete sign-in",
    cancel: "Cancel",
    left: (time) => `${time} remaining`,
    notices: {
      failed: "Authentication couldn't be completed. Please try again.",
      refused:
        "That callback URL wasn't accepted. Copy the full address from the browser bar and try again.",
      expired: "The sign-in session expired. Start a new attempt.",
    },
  },
  {
    about:
      "個人のサブスクリプションでサインインすると、この個人テナント内の外部エージェントで利用できます。共有テナントでは使用されず、レジストリの接続から課金されます。",
    signIn: "サインイン",
    signInLabel: (name) => `${name} にサインイン`,
    again: "再サインイン",
    againLabel: (name) => `${name} に再サインイン`,
    signOut: "サインアウト",
    signOutLabel: (name) => `${name} からサインアウト`,
    since: (time) => `連携日時: ${time}`,
    ended: "このサインインに依存する Run は、再認証するまで一時停止します。",
    waiting: "ブラウザでの認証を待機中…",
    continue: "ブラウザで認証を続行",
    steps:
      "ブラウザでアクセスを許可すると localhost のページへ遷移します（エラー画面が表示されても問題ありません）。アドレスバーの URL 全体を下に貼り付けてください。1 回限り使用され、保存はされません。",
    callback: "リダイレクト先 URL",
    complete: "サインインを完了",
    cancel: "キャンセル",
    left: (time) => `残り ${time}`,
    notices: {
      failed:
        "サインインの開始または完了に失敗しました。もう一度お試しください。",
      refused:
        "入力された URL では認証を完了できませんでした。URL 全体をコピーして再度お試しください。",
      expired:
        "認証セッションの有効期限が切れました。最初からやり直してください。",
    },
  },
);

/** Everything about a person's own sign-in to one harness. */
export const AgentSignInDetails = ({
  harness,
  profile,
}: {
  harness: AgentHarness;
  profile: ExternalAgentProfile | null;
}) => {
  const copy = useCopy(text);
  const words = useCopy(signInCopy);
  const { locale } = useI18n();
  return (
    <>
      <Hint>{copy.about}</Hint>
      <p className="text-[13px] [overflow-wrap:anywhere]">
        {profile && isKnown(profile)
          ? [
              profile.account_label,
              copy.since(formatDateTime(profile.updated_at, locale)),
            ]
              .filter(Boolean)
              .join(" ")
          : words.pays[harness]}
      </p>
      <AgentSignIn harness={harness} profile={profile} />
    </>
  );
};

const isKnown = ({ state }: ExternalAgentProfile): boolean => {
  return state === "active" || state === "needs_reconnection";
};

/** The buttons that start and end a sign-in, and the steps in between. */
export const AgentSignIn = ({
  harness,
  profile,
}: {
  harness: AgentHarness;
  profile: ExternalAgentProfile | null;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const name = harnessNames[harness];
  const profiles = queries.profiles(tenant.id);
  const signIn = useAgentSignIn(tenant.id, harness, (updated) => {
    client.setQueryData(profiles.queryKey, (known) => [
      ...(known ?? []).filter((entry) => entry.harness !== harness),
      updated,
    ]);
    void client.invalidateQueries(profiles);
  });
  const signOut = useMutation({
    mutationFn: () => api.profiles.remove(tenant.id, harness),
    onSuccess: () => client.invalidateQueries(profiles),
  });
  const { flow, notice } = signIn;
  const known = profile !== null && isKnown(profile);
  return (
    <div className="grid min-w-0 gap-3">
      {profile?.state === "needs_reconnection" && (
        <Notice tone="warning">{copy.ended}</Notice>
      )}
      {flow.step === "idle" && profile?.state !== "pending" && (
        <div className="flex flex-wrap gap-2">
          <Button
            type="button"
            size="sm"
            variant={known ? "outline" : "default"}
            aria-label={known ? copy.againLabel(name) : copy.signInLabel(name)}
            disabled={signOut.isPending}
            onClick={() => {
              signOut.reset();
              void signIn.start();
            }}
          >
            {known ? copy.again : copy.signIn}
          </Button>
          {known && (
            <Button
              type="button"
              size="sm"
              variant="ghost"
              aria-label={copy.signOutLabel(name)}
              disabled={signOut.isPending}
              onClick={() => signOut.mutate()}
            >
              {copy.signOut}
            </Button>
          )}
        </div>
      )}
      {signOut.isError && <Alert>{signOut.error.message}</Alert>}
      {notice && (
        <Notice role="status" tone="warning">
          {copy.notices[notice]}
        </Notice>
      )}
      {flow.step !== "idle" && (
        <div className="grid gap-3 border-l-2 border-border pl-3">
          {flow.step === "waiting" ? (
            <Loading>{copy.waiting}</Loading>
          ) : (
            <>
              <OutsidePage url={flow.url}>{copy.continue}</OutsidePage>
              <TimeLeft until={flow.expires_at} />
              <form
                className="grid gap-3"
                onSubmit={onSubmit((data, form) => {
                  // The address is a one-time secret; do not leave it here.
                  form.reset();
                  void signIn.paste(String(data.get("callback_url")).trim());
                })}
              >
                <Field label={copy.callback} hint={copy.steps}>
                  <Input
                    name="callback_url"
                    type="password"
                    autoComplete="off"
                    spellCheck={false}
                    required
                    maxLength={8192}
                    disabled={flow.sending}
                  />
                </Field>
                <Button
                  type="submit"
                  size="sm"
                  className="w-fit"
                  disabled={flow.sending}
                >
                  {copy.complete}
                </Button>
              </form>
            </>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="w-fit"
            onClick={signIn.cancel}
          >
            {copy.cancel}
          </Button>
        </div>
      )}
    </div>
  );
};

const TimeLeft = ({ until }: { until: string }) => {
  const copy = useCopy(text);
  const now = useNow(1_000);
  return (
    <span className="font-mono text-[11px] tabular text-faint">
      {copy.left(formatCountdown(Math.max(0, Date.parse(until) - now)))}
    </span>
  );
};
