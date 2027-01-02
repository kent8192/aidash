import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useId, useState } from "react";
import { api } from "../api/client";
import { queries, refreshRegistry, registry, tenantKey } from "../api/queries";
import { Choice } from "../components/choice";
import { OutsidePage } from "../components/outside-page";
import { Alert, Hint, Loading, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { PlanDetails } from "../connections/plan-details";
import { ProviderMark } from "../connections/provider-mark";
import { usePlanOffer } from "../connections/use-plan-offer";
import { desktopAvailable } from "../desktop";
import { KeyForm } from "../setup/engine-setup";
import { inferenceConnection, providers, takesReturns } from "../setup/model";
import { useTenant } from "../tenants/context";
import { localized, useCopy } from "../ui";
import { useKept } from "../use-kept";

const text = localized(
  {
    title: "Connect an account to use the Configurator",
    body: "Aidash then picks the best model that the account can use. There is no engine to choose.",
    works: "Connected. Type your configuration request below.",
    way: "Account",
    plan: "ChatGPT Plan",
    planBody: "Sign in with ChatGPT and use your subscription",
    key: "API key",
    keyBody: "Pay as you go at Anthropic, Google, or OpenAI",
    openrouter: "OpenRouter",
    openrouterBody: "Sign in with OpenRouter and use your credits",
    ownModel: "Rather use a Model from your Registry?",
    toSettings: "Set it in the Tenant settings",

    start: "Connect OpenRouter",
    open: "Approve on OpenRouter",
    waiting:
      "Approve access in the tab that opens. This screen continues by itself.",
    again: "Start over",
    cancel: "Cancel",
    failed: "OpenRouter did not finish the sign-in. Please connect again.",
    notHere:
      "This server can't sign in with OpenRouter. Use an API key instead.",
  },
  {
    title: "Configurator で使うアカウントを接続してください",
    body: "接続すると、そのアカウントで使える最良のモデルを Aidash が自動で選びます。実行エンジンを選ぶ必要はありません。",
    works: "接続しました。下の入力欄から設定を指示できます。",
    way: "アカウント",
    plan: "ChatGPT Plan",
    planBody: "ChatGPT でサインインして契約中のプランを使用",
    key: "API キー",
    keyBody: "Anthropic・Google・OpenAI の従量課金",
    openrouter: "OpenRouter",
    openrouterBody: "OpenRouter でサインインしてクレジットを使用",
    ownModel: "レジストリのモデルを使う場合:",
    toSettings: "テナント設定で指定",

    start: "OpenRouter に接続",
    open: "OpenRouter で許可する",
    waiting:
      "開いたタブでアクセスを許可してください。完了すると自動で次に進みます。",
    again: "最初からやり直す",
    cancel: "キャンセル",
    failed:
      "OpenRouter での認証が完了しませんでした。もう一度接続してください。",
    notHere:
      "このサーバーでは OpenRouter でのサインインを使えません。API キーを使用してください。",
  },
);

/** Connects the first account that can pay for the Configurator, right where it is missing. */
export const BootstrapCard = () => {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const id = useId();
  const status = useQuery(queries.configuratorStatus(tenant.id));
  return (
    <section
      aria-labelledby={id}
      className="grid min-w-0 gap-4 rounded-md border border-brand-line bg-surface p-3.5"
    >
      <header className="grid gap-1">
        <h3 id={id} className="text-[13px] font-semibold">
          {copy.title}
        </h3>
        <Hint>{copy.body}</Hint>
      </header>
      {status.data?.ready ? (
        <Hint role="status" className="text-success">
          {copy.works}
        </Hint>
      ) : (
        <AccountSetup />
      )}
    </section>
  );
};

type Way = "plan" | "key" | "openrouter";

/** The ways in the order in which Aidash would ask the accounts to pay. */
const AccountSetup = () => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const id = useId();
  const offersPlan = usePlanOffer();
  const plan = useQuery({ ...queries.plan(tenant.id), enabled: offersPlan });
  const [picked, setPicked] = useState<Way>();
  if (offersPlan && plan.isPending) return <Loading />;
  const ways: Way[] = [
    ...(plan.data?.enabled ? (["plan"] as const) : []),
    "key",
    // The app's own window has no part in what the browser signs in to.
    ...(takesReturns(window.location) && !desktopAvailable()
      ? (["openrouter"] as const)
      : []),
  ];
  const way = ways.find((offered) => offered === picked) ?? ways[0];
  const words = {
    plan: [copy.plan, copy.planBody, "openai"],
    key: [copy.key, copy.keyBody],
    openrouter: [copy.openrouter, copy.openrouterBody, "openrouter"],
  } as const satisfies Record<Way, readonly [string, string, string?]>;
  return (
    <div className="grid min-w-0 gap-4">
      {ways.length > 1 && (
        <fieldset className="grid gap-2">
          <legend className="mb-1.5 text-xs font-medium text-muted-foreground">
            {copy.way}
          </legend>
          {ways.map((value) => {
            const [title, body, provider] = words[value];
            return (
              <Choice
                key={value}
                name={`${id}-way`}
                value={value}
                chosen={way}
                mark={
                  provider && (
                    <ProviderMark provider={provider} className="size-3.5" />
                  )
                }
                title={title}
                onChoose={setPicked}
              >
                {body}
              </Choice>
            );
          })}
        </fieldset>
      )}
      {way === "plan" ? (
        <PlanDetails />
      ) : way === "key" ? (
        <KeyForm
          keyOnly
          ready={() =>
            void client.invalidateQueries(queries.configuratorStatus(tenant.id))
          }
        />
      ) : (
        <OpenRouterSignIn />
      )}
      <Hint>
        {copy.ownModel}{" "}
        <Link
          to="/t/$tenant/settings"
          params={{ tenant: tenant.id }}
          className="text-brand underline underline-offset-2"
        >
          {copy.toSettings}
        </Link>
      </Hint>
    </div>
  );
};

const openRouter = providers.find(({ id }) => id === "openrouter")!;
/** A Connection that waits for the person to agree at `url`. */
type Attempt = { id: string; url: string };
const none: Attempt = { id: "", url: "" };

/** Goes on by itself: the status of the Configurator is read again all the time. */
const OpenRouterSignIn = () => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  // The panel can close while the person is at OpenRouter.
  const attempt = useKept<Attempt>(
    [...tenantKey(tenant.id), "configurator", "openrouter"],
    none,
  );
  const list = registry.connections(tenant.id);
  const connections = useQuery({
    ...list,
    refetchInterval: attempt.value.id ? 3_000 : false,
  });
  const state = connections.data?.find(
    ({ id }) => id === attempt.value.id,
  )?.state;
  /** Takes back what this form made and nobody has agreed to. */
  const drop = async () => {
    const { id } = attempt.read();
    const all = await client.fetchQuery({ ...list, staleTime: 0 });
    const waits = all.some(
      (connection) => connection.id === id && connection.state === "pending",
    );
    if (waits) await api.connections.remove(tenant.id, id);
    attempt.write(none);
    return waits ? all.filter((connection) => connection.id !== id) : all;
  };
  const settled = () => refreshRegistry(client, tenant.id, "connections");
  const start = useMutation({
    mutationFn: async () => {
      const others = await drop();
      const made = await api.connections.create(
        tenant.id,
        inferenceConnection(openRouter, others),
      );
      if (!made.authorization_url) {
        await api.connections.remove(tenant.id, made.id);
        throw new Error(copy.notHere);
      }
      attempt.write({ id: made.id, url: made.authorization_url });
    },
    onSettled: settled,
  });
  const cancel = useMutation({ mutationFn: drop, onSettled: settled });
  const busy = start.isPending || cancel.isPending;
  const error = start.error ?? cancel.error;
  const waiting = attempt.value.id !== "" && state === "pending";
  return (
    <div className="grid min-w-0 gap-3">
      {state === "needs_reconnection" && (
        <Notice role="status" tone="warning">
          {copy.failed}
        </Notice>
      )}
      {waiting && (
        <>
          <OutsidePage url={attempt.value.url}>{copy.open}</OutsidePage>
          <Hint role="status">{copy.waiting}</Hint>
        </>
      )}
      <div className="flex flex-wrap gap-2">
        <Button
          type="button"
          size="sm"
          variant={waiting ? "ghost" : "default"}
          disabled={busy}
          onClick={() => {
            cancel.reset();
            start.mutate();
          }}
        >
          {waiting ? copy.again : copy.start}
        </Button>
        {waiting && (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={() => {
              start.reset();
              cancel.mutate();
            }}
          >
            {copy.cancel}
          </Button>
        )}
      </div>
      {error && <Alert>{error.message}</Alert>}
    </div>
  );
};
