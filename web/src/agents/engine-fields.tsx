import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { queries, registry } from "../api/queries";
import type { AgentEngine, AgentHarness, EngineKind } from "../api/types";
import { Choice } from "../components/choice";
import { Loaded } from "../components/form";
import { Group, Hint, Notice, pairClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { usePlanOffer } from "../connections/use-plan-offer";
import { useTenant } from "../tenants/context";
import { usableModels, usesPersonalSignIn } from "../tenants/model";
import { Field, useCopy } from "../ui";
import { agentCopy } from "./copy";
import { engineKinds, harnessNames, payingConnections } from "./engine";
import { EngineMark, useEngineName } from "./engine-mark";
import { useHarnesses, useSubscriptionHarnesses } from "./use-harnesses";

/** What the fields hold, whichever engine it belongs to. */
type EngineDraft = {
  kind: EngineKind;
  model_id: string;
  model: string;
  connection_id: string;
};
export const engineDraft = (engine?: AgentEngine): EngineDraft => {
  const empty = { model_id: "", model: "", connection_id: "" };
  if (!engine) return { kind: "internal_model", ...empty };
  if (engine.kind === "internal_model")
    return { kind: engine.kind, ...empty, model_id: engine.model_id };
  return {
    kind: engine.harness,
    ...empty,
    model: engine.model ?? "",
    connection_id: engine.connection_id ?? "",
  };
};

const vendors: Record<AgentHarness, string> = {
  claude_code: "Anthropic",
  codex: "OpenAI",
  antigravity: "Google",
};

/** Which engine an Agent runs on, and what that engine needs to work. */
export const EngineFields = ({
  draft,
  setDraft,
}: {
  draft: EngineDraft;
  setDraft: (change: (draft: EngineDraft) => EngineDraft) => void;
}) => {
  const copy = useCopy(agentCopy);
  const name = useEngineName();
  const runnable: readonly EngineKind[] = ["internal_model", ...useHarnesses()];
  // What the Agent already runs on stays in sight, even where it cannot run.
  const [first] = useState(draft.kind);
  const kinds = engineKinds.filter(
    (kind) => kind === first || runnable.includes(kind),
  );
  return (
    <Group legend={copy.engine}>
      <Hint>{copy.engineBody}</Hint>
      <div className="grid gap-2 sm:grid-cols-2">
        {kinds.map((kind) => (
          <Choice
            key={kind}
            name="engine"
            value={kind}
            chosen={draft.kind}
            mark={<EngineMark kind={kind} className="size-3.5" />}
            title={name(kind)}
            // What pays for one engine may not fit another.
            onChoose={(chosen) =>
              setDraft(() => ({ ...engineDraft(), kind: chosen }))
            }
          >
            {kind === "internal_model"
              ? copy.internalBody
              : copy.externalBody(vendors[kind])}
          </Choice>
        ))}
      </div>
      {draft.kind === "internal_model" ? (
        <InternalFields draft={draft} setDraft={setDraft} />
      ) : !runnable.includes(draft.kind) ? (
        <Notice tone="warning">
          {copy.unsupported(harnessNames[draft.kind])}
        </Notice>
      ) : (
        <ExternalFields
          harness={draft.kind}
          draft={draft}
          setDraft={setDraft}
        />
      )}
    </Group>
  );
};

type Fields = Parameters<typeof EngineFields>[0];

const ToConnections = () => {
  const copy = useCopy(agentCopy);
  const { tenant } = useTenant();
  return (
    <Link
      to="/t/$tenant/registry"
      params={{ tenant: tenant.id }}
      search={{ kind: "connections" }}
      className="underline underline-offset-2"
    >
      {copy.toConnections}
    </Link>
  );
};

const InternalFields = ({ draft, setDraft }: Fields) => {
  const copy = useCopy(agentCopy);
  const { tenant } = useTenant();
  const models = useQuery(registry.models(tenant.id));
  return (
    <Loaded query={models}>
      {(all) => {
        const usable = usableModels(tenant.kind, all);
        return usable.length === 0 ? (
          <Notice tone="warning">
            {copy.noModel} <ToConnections />
          </Notice>
        ) : (
          <Field label={copy.model}>
            <NativeSelect
              required
              value={draft.model_id}
              onChange={(event) =>
                setDraft((known) => ({
                  ...known,
                  model_id: event.target.value,
                }))
              }
            >
              <option value="">{copy.choose}</option>
              {usable.map((model) => (
                <option key={model.id} value={model.id}>
                  {model.label}
                </option>
              ))}
            </NativeSelect>
          </Field>
        );
      }}
    </Loaded>
  );
};

const ExternalFields = ({
  harness,
  draft,
  setDraft,
}: Fields & { harness: AgentHarness }) => {
  const copy = useCopy(agentCopy);
  const { tenant } = useTenant();
  const personal = usesPersonalSignIn(tenant.kind);
  const offersPlan = usePlanOffer();
  const subscriptionHarnesses = useSubscriptionHarnesses();
  const connections = useQuery(registry.connections(tenant.id));
  const profiles = useQuery({
    ...queries.profiles(tenant.id),
    enabled:
      personal && (harness === "claude_code" || harness === "antigravity"),
  });
  const plan = useQuery({
    ...queries.plan(tenant.id),
    enabled: offersPlan && harness === "codex",
  });
  const name = harnessNames[harness];
  const planUnavailable = harness === "codex" && plan.data?.enabled === false;
  const subscriptionAllowed =
    personal && subscriptionHarnesses.includes(harness) && !planUnavailable;
  const signedIn =
    harness === "codex"
      ? plan.data
        ? plan.data.connection?.state === "active"
        : undefined
      : profiles.data?.some(
          (profile) =>
            profile.harness === harness && profile.state === "active",
        );
  const blankOption = !subscriptionAllowed
    ? copy.choose
    : harness === "codex"
      ? copy.ownPlan
      : copy.ownSignIn;
  return (
    <Loaded query={connections}>
      {(all) => {
        const { fitting, others } = payingConnections(harness, all);
        const options = (entries: typeof all) =>
          entries.map((connection) => (
            <option key={connection.id} value={connection.id}>
              {connection.name}
            </option>
          ));
        return (
          <>
            {!subscriptionAllowed && fitting.length + others.length === 0 && (
              <Notice tone="warning">
                {copy.noConnection(name)} <ToConnections />
              </Notice>
            )}
            <div className={pairClass}>
              <Field
                label={copy.paidThrough}
                hint={subscriptionAllowed ? copy.personalPays : copy.sharedPays}
              >
                <NativeSelect
                  required={!subscriptionAllowed}
                  value={draft.connection_id}
                  onChange={(event) =>
                    setDraft((known) => ({
                      ...known,
                      connection_id: event.target.value,
                    }))
                  }
                >
                  <option value="">{blankOption}</option>
                  {fitting.length > 0 && (
                    <optgroup label={copy.fitting(name)}>
                      {options(fitting)}
                    </optgroup>
                  )}
                  {others.length > 0 && (
                    <optgroup label={copy.others}>{options(others)}</optgroup>
                  )}
                </NativeSelect>
              </Field>
              <Field label={copy.modelSlug} hint={copy.modelSlugHint(name)}>
                <Input
                  value={draft.model}
                  maxLength={200}
                  autoComplete="off"
                  spellCheck={false}
                  className="font-mono"
                  onChange={(event) =>
                    setDraft((known) => ({
                      ...known,
                      model: event.target.value,
                    }))
                  }
                />
              </Field>
            </div>
            {personal &&
              draft.connection_id === "" &&
              (planUnavailable ? (
                <Notice tone="warning">
                  {copy.planUnavailable} <ToConnections />
                </Notice>
              ) : !subscriptionHarnesses.includes(harness) ? (
                <Notice tone="warning">
                  {copy.notIsolated(name)} <ToConnections />
                </Notice>
              ) : signedIn === false ? (
                <Notice tone="warning">
                  {harness === "codex"
                    ? copy.planNeeded
                    : copy.signInNeeded(name)}{" "}
                  <ToConnections />
                </Notice>
              ) : null)}
          </>
        );
      }}
    </Loaded>
  );
};
