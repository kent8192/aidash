import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  useEffect,
  useEffectEvent,
  useId,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { harnessNames } from "../agents/engine";
import { EngineMark } from "../agents/engine-mark";
import {
  useHarnesses,
  useSubscriptionHarnesses,
} from "../agents/use-harnesses";
import { api } from "../api/client";
import { queries, refreshRegistry, registry } from "../api/queries";
import type {
  AgentHarness,
  Connection,
  ExternalAgentProfile,
} from "../api/types";
import { Choice } from "../components/choice";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { Hint, Notice, Sentences } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { AgentSignIn } from "../connections/agent-sign-in";
import { signInCopy } from "../connections/copy";
import {
  bestModelOf,
  newModel,
  providerLimitNote,
  workingConnections,
} from "../connections/model";
import { ModelFields } from "../connections/model-dialog";
import { ProviderMark } from "../connections/provider-mark";
import { SecretForm } from "../connections/secret-form";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import { Field, localized, useCopy } from "../ui";
import {
  inferenceConnection,
  providers,
  renewable,
  type ProviderId,
  type Repair,
} from "./model";

const text = localized(
  {
    way: "Billing & authentication",
    runs: (engine: string) => `Powers ${engine}`,
    internal: "internal Models",
    key: "API key",
    keyBody: "Direct billing via your chosen provider",
    renew: (connection: string) => `Update key for ${connection}`,
    renewBody: "The current credential is no longer valid",
    shared:
      "In a Shared Tenant, everything bills through Registry API keys or gateways. Personal subscriptions are never used.",
    signedIn: (name: string) => `Connected to ${name}.`,
    go: (name: string) => `Continue with ${name}`,
    provider: "Provider",
    apiKey: (provider: string) => `${provider} API key`,
    keyHelp: (host: string) =>
      `Sent directly to the server and restricted to ${host}. Never exposed to Agents or logs.`,
    kept: (connection: string) =>
      `Connection "${connection}" is active. Specify a model ID to run on it.`,
    save: "Save & continue",
    other: "Need a custom gateway or another provider?",
    toRegistry: "Configure in Registry",
  },
  {
    way: "認証と課金方式",
    runs: (engine) => `${engine} を実行`,
    internal: "内部モデル",
    key: "API キー",
    keyBody: "選択したプロバイダから直接課金",
    renew: (connection) => `${connection} のキーを更新`,
    renewBody: "登録済みの認証情報が失効しています",
    shared:
      "共有テナントでは、すべてレジストリの API キーまたはゲートウェイで課金されます。個人契約は使用されません。",
    signedIn: (name) => `${name} に接続済みです。`,
    go: (name) => `${name} で続行`,
    provider: "プロバイダ",
    apiKey: (provider) => `${provider} API キー`,
    keyHelp: (host) =>
      `サーバーへ直接送信・暗号化保管され、${host} 宛ての通信のみに付与されます。エージェントやログには露出しません。`,
    kept: (connection) =>
      `接続「${connection}」が有効になりました。使用するモデルを指定してください。`,
    save: "保存して続行",
    other: "カスタムゲートウェイや他プロバイダを利用する場合:",
    toRegistry: "レジストリから追加",
  },
);

type Way = AgentHarness | "renew" | "key";

/**
 * Gets the first engine of a Tenant to work, right where one is missing. A
 * Shared Tenant takes no person's own sign-in, so only a key is left there.
 */
export const EngineSetup = ({
  repair = null,
  ready,
}: {
  /** What only has to be renewed, which is less work than a new engine. */
  repair?: Repair | null;
  /** Runs once there is an engine to go on with. */
  ready: () => void;
}) => {
  const copy = useCopy(text);
  const words = useCopy(signInCopy);
  const { tenant } = useTenant();
  const id = useId();
  const personal = usesPersonalSignIn(tenant.kind);
  const subscriptionHarnesses = useSubscriptionHarnesses();
  // Claude Code and Antigravity have personal OAuth profile sign-in (ADR 0295 OA5, ADR 0298);
  // Codex uses ChatGPT Plan.
  const signInHarnesses = subscriptionHarnesses.filter(
    (harness) => harness === "claude_code" || harness === "antigravity",
  );
  const broken = repair?.kind === "credential" ? repair.connection : null;
  const ways: Way[] = [
    ...(broken ? (["renew"] as const) : []),
    ...(personal ? signInHarnesses : []),
    "key",
  ];
  const [way, setWay] = useState(
    repair?.kind === "sign_in" ? repair.harness : ways[0],
  );
  const option = (
    value: Way,
    title: string,
    body: string,
    mark?: ReactNode,
  ) => (
    <Choice
      key={value}
      name={`${id}-way`}
      value={value}
      chosen={way}
      mark={mark}
      title={title}
      onChoose={setWay}
    >
      {body}
    </Choice>
  );
  return (
    <div className="grid min-w-0 gap-4">
      {!personal && <Notice>{copy.shared}</Notice>}
      {ways.length > 1 && (
        <fieldset className="grid gap-2 sm:grid-cols-2">
          <legend className="mb-1.5 text-xs font-medium text-muted-foreground">
            {copy.way}
          </legend>
          {ways.map((value) => {
            switch (value) {
              case "renew":
                return (
                  broken &&
                  option(value, copy.renew(broken.name), copy.renewBody)
                );
              case "key":
                return option(value, copy.key, copy.keyBody);
              default:
                return option(
                  value,
                  words.pays[value],
                  copy.runs(harnessNames[value]),
                  <EngineMark kind={value} className="size-3.5" />,
                );
            }
          })}
        </fieldset>
      )}
      {way === "key" ? (
        <KeyForm ready={ready} />
      ) : way === "renew" ? (
        broken && (
          <SecretForm
            connection={{
              id: broken.id,
              provider: broken.provider,
              hosts: broken.destinations,
            }}
            saved={ready}
          />
        )
      ) : (
        <OwnSignIn key={way} harness={way} ready={ready} />
      )}
    </div>
  );
};

const OwnSignIn = ({
  harness,
  ready,
}: {
  harness: AgentHarness;
  ready: () => void;
}) => {
  const { tenant } = useTenant();
  const profiles = useQuery(queries.profiles(tenant.id));
  return (
    <Loaded query={profiles}>
      {(all) => (
        <SignInStep
          harness={harness}
          profile={all.find((entry) => entry.harness === harness) ?? null}
          ready={ready}
        />
      )}
    </Loaded>
  );
};

/** Goes on by itself after a new sign-in, and asks before it takes an old one. */
const SignInStep = ({
  harness,
  profile,
  ready,
}: {
  harness: AgentHarness;
  profile: ExternalAgentProfile | null;
  ready: () => void;
}) => {
  const copy = useCopy(text);
  const name = harnessNames[harness];
  const active = profile?.state === "active";
  const [hadOne] = useState(active);
  const signedIn = useEffectEvent(ready);
  const wasActive = useRef(active);
  useEffect(() => {
    if (active && !wasActive.current) signedIn();
    wasActive.current = active;
  }, [active]);
  if (active)
    return (
      <div className="flex flex-wrap items-center gap-3">
        <Hint role="status">{copy.signedIn(name)}</Hint>
        {hadOne && (
          <Button type="button" size="sm" onClick={ready}>
            {copy.go(name)}
          </Button>
        )}
      </div>
    );
  return <AgentSignIn harness={harness} profile={profile} />;
};

export const KeyForm = ({
  ready,
  keyOnly = false,
}: {
  ready: () => void;
  /** For the Configurator, which finds the best model of a maker by itself. */
  keyOnly?: boolean;
}) => {
  const copy = useCopy(text);
  const limitNote = useCopy(providerLimitNote);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const harnesses = useHarnesses();
  const id = useId();
  const [chosen, setChosen] = useState<ProviderId>(providers[0].id);
  const provider =
    providers.find((entry) => entry.id === chosen) ?? providers[0];
  const connections = useQuery(registry.connections(tenant.id));
  /** The External Agent that needs nothing but the key, where one can run. */
  const payer = ({ harness }: (typeof providers)[number]) =>
    harness && harnesses.includes(harness) ? harness : null;
  const internal = !keyOnly && !payer(provider);
  // An internal Model takes two steps. A Connection whose Model was refused
  // stays, so the next attempt at this provider only names another Model.
  const [made, setMade] = useState<Connection[]>([]);
  const kept = internal
    ? [...made, ...workingConnections(connections.data ?? [])].find(
        (connection) => connection.provider.toLowerCase() === provider.id,
      )
    : undefined;
  const save = useMutation({
    mutationFn: async (form: FormData) => {
      const store = () => {
        const credential = String(form.get("credential")).trim();
        const known = connections.data ?? [];
        const broken = renewable(provider, known);
        return broken
          ? api.connections.setSecret(tenant.id, broken.id, { credential })
          : api.connections.create(tenant.id, {
              ...inferenceConnection(provider, known),
              credential,
            });
      };
      const connection = kept ?? (await store());
      if (!internal) return;
      setMade((earlier) => [connection, ...earlier]);
      await api.models.create(
        tenant.id,
        newModel(form, { kind: "connection", connection_id: connection.id }),
      );
    },
    // The cache would keep the key for minutes after the form is gone.
    gcTime: 0,
    onSuccess: ready,
    onSettled: () =>
      refreshRegistry(client, tenant.id, "connections", "models"),
  });
  // For the Configurator, OpenRouter is a sign-in of its own.
  const offered = providers.filter(({ id }) => !keyOnly || id !== "openrouter");
  const engineOf = (entry: (typeof providers)[number]) => {
    const harness = payer(entry);
    return harness ? harnessNames[harness] : copy.internal;
  };
  return (
    <div className="grid min-w-0 gap-3">
      <fieldset className="grid gap-2 sm:grid-cols-2">
        <legend className="mb-1.5 text-xs font-medium text-muted-foreground">
          {copy.provider}
        </legend>
        {offered.map((entry) => (
          <Choice
            key={entry.id}
            name={`${id}-provider`}
            value={entry.id}
            chosen={chosen}
            mark={<ProviderMark provider={entry.id} className="size-3.5" />}
            title={entry.name}
            onChoose={(value) => {
              setChosen(value);
              save.reset();
            }}
          >
            {keyOnly
              ? bestModelOf(entry.id)?.label
              : copy.runs(engineOf(entry))}
          </Choice>
        ))}
      </fieldset>
      <form
        // Another provider's key does not fit.
        key={provider.id}
        className="grid min-w-0 gap-3"
        onSubmit={onSubmit((form) => save.mutate(form))}
      >
        {kept ? (
          <Hint role="status">{copy.kept(kept.name)}</Hint>
        ) : (
          <Field
            label={copy.apiKey(provider.name)}
            hint={<Sentences of={[copy.keyHelp(provider.host), limitNote]} />}
          >
            <Input
              name="credential"
              type="password"
              required
              autoComplete="off"
              spellCheck={false}
            />
          </Field>
        )}
        {internal && <ModelFields provider={provider.id} />}
        <FormFooter
          label={copy.save}
          pending={save.isPending}
          disabled={!connections.data}
          error={save.error}
        />
      </form>
      <Hint>
        {copy.other}{" "}
        <Link
          to="/t/$tenant/registry"
          params={{ tenant: tenant.id }}
          search={{ kind: "connections" }}
          className="text-brand underline underline-offset-2"
        >
          {copy.toRegistry}
        </Link>
      </Hint>
    </div>
  );
};
