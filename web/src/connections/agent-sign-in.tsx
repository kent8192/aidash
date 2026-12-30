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
      "Sign in with your own subscription, and Agents of this Personal Tenant run on it. A Shared Tenant never uses this sign-in; there, Connections pay.",
    signIn: "Sign in",
    signInLabel: (name) => `Sign in to ${name}`,
    again: "Sign in again",
    againLabel: (name) => `Sign in to ${name} again`,
    signOut: "Sign out",
    signOutLabel: (name) => `Sign out of ${name}`,
    since: (time) => `since ${time}`,
    ended: "Runs that need this sign-in wait until you renew it.",
    waiting: "Waiting for your answer in the browser…",
    continue: "Continue in the browser",
    steps:
      "Agree there. The browser then opens a page at localhost, which may show an error. Paste its address here. It works once and is not stored.",
    callback: "Address of that page",
    complete: "Finish sign-in",
    cancel: "Cancel sign-in",
    left: (time) => `${time} left`,
    notices: {
      failed: "The sign-in could not start or finish. Try again.",
      refused:
        "This address did not finish the sign-in. Copy the whole address and try again.",
      expired: "The sign-in ran out of time. Start again.",
    },
  },
  {
    about:
      "あなた自身の契約でサインインすると、この個人用テナントのエージェントがその契約で動きます。共有テナントがこのサインインを使うことはなく、そこでは接続が費用を支払います。",
    signIn: "サインイン",
    signInLabel: (name) => `${name} にサインイン`,
    again: "再サインイン",
    againLabel: (name) => `${name} に再サインイン`,
    signOut: "サインアウト",
    signOutLabel: (name) => `${name} からサインアウト`,
    since: (time) => `${time} から`,
    ended: "このサインインが必要な Run は、更新されるまで待機します。",
    waiting: "ブラウザーでの操作を待っています…",
    continue: "ブラウザーで続ける",
    steps:
      "表示されたページで許可してください。そのあと localhost のページが開きます。エラーが表示されていても、そのアドレスをここに貼り付けてください。使えるのは一度だけで、保存されません。",
    callback: "表示されたページのアドレス",
    complete: "サインインを完了",
    cancel: "サインインをやめる",
    left: (time) => `残り ${time}`,
    notices: {
      failed:
        "サインインを開始または完了できませんでした。もう一度お試しください。",
      refused:
        "このアドレスではサインインを完了できませんでした。アドレス全体をコピーして、もう一度お試しください。",
      expired: "サインインの期限が切れました。もう一度始めてください。",
    },
  },
);

/** Everything about a person's own sign-in to one harness. */
export function AgentSignInDetails({
  harness,
  profile,
}: {
  harness: AgentHarness;
  profile: ExternalAgentProfile | null;
}) {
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
}

function isKnown({ state }: ExternalAgentProfile): boolean {
  return state === "active" || state === "needs_reconnection";
}

/** The buttons that start and end a sign-in, and the steps in between. */
export function AgentSignIn({
  harness,
  profile,
}: {
  harness: AgentHarness;
  profile: ExternalAgentProfile | null;
}) {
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
}

function TimeLeft({ until }: { until: string }) {
  const copy = useCopy(text);
  const now = useNow(1_000);
  return (
    <span className="font-mono text-[11px] tabular text-faint">
      {copy.left(formatCountdown(Math.max(0, Date.parse(until) - now)))}
    </span>
  );
}
