import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Fragment, useState } from "react";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { formClass, Sentences } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { bestModelOf, NAME_MAX, newModel, workingConnections } from "./model";
import { usePlanOffer } from "./use-plan-offer";

const text = localized(
  {
    title: "Add Model",
    label: "Display name",
    slug: "Model ID",
    slugHint: "Exact model identifier used by the provider.",
    freeTier:
      "Use a key of a project with billing enabled: on the free tier, Google uses the content to improve its products.",
    source: "Billing Connection",
    choose: "Select…",
    plan: "Personal ChatGPT Plan",
    add: "Add Model",
  },
  {
    title: "モデルを追加",
    label: "表示名",
    slug: "モデル ID",
    slugHint: "プロバイダが指定するモデル ID をそのまま入力してください。",
    freeTier:
      "課金を有効にしたプロジェクトのキーを使ってください。無料枠では、送信した内容が Google の製品改善に使われます。",
    source: "課金元の接続",
    choose: "選択してください…",
    plan: "個人の ChatGPT Plan",
    add: "モデルを追加",
  },
);
const PLAN = "chatgpt_plan";

/**
 * Which model of a provider, and what people call it. `newModel` reads it.
 * They start with the best one that Aidash knows there.
 */
export const ModelFields = ({ provider = "" }: { provider?: string }) => {
  const copy = useCopy(text);
  const best = bestModelOf(provider);
  // No answer of the API tells which of the two a key belongs to (ADR 0137).
  const free = ["google", "gemini"].includes(provider.toLowerCase());
  return (
    // Another provider calls its models by other names.
    <Fragment key={provider}>
      <Field
        label={copy.slug}
        hint={
          free ? (
            <Sentences of={[copy.slugHint, copy.freeTier]} />
          ) : (
            copy.slugHint
          )
        }
      >
        <Input
          name="slug"
          required
          defaultValue={best?.slug}
          autoComplete="off"
          spellCheck={false}
          className="font-mono"
        />
      </Field>
      <Field label={copy.label}>
        <Input
          name="label"
          required
          maxLength={NAME_MAX}
          autoComplete="off"
          defaultValue={best?.label}
        />
      </Field>
    </Fragment>
  );
};

/** Makes a model of one Connection available to the Tenant's Agents. */
export const ModelDialog = ({ close }: { close: () => void }) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const plan = usePlanOffer();
  const connections = useQuery(registry.connections(tenant.id));
  const [source, setSource] = useState("");
  const provider =
    source === PLAN
      ? PLAN
      : connections.data?.find(({ id }) => id === source)?.provider;
  const add = useMutation({
    mutationFn: (form: FormData) =>
      api.models.create(
        tenant.id,
        newModel(
          form,
          source === PLAN
            ? { kind: PLAN }
            : { kind: "connection", connection_id: source },
        ),
      ),
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "models");
    },
  });
  return (
    <Modal title={copy.title} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => add.mutate(form))}
      >
        <Loaded query={connections}>
          {(all) => (
            <Field label={copy.source}>
              <NativeSelect
                required
                value={source}
                onChange={(event) => setSource(event.target.value)}
              >
                <option value="">{copy.choose}</option>
                {plan && <option value={PLAN}>{copy.plan}</option>}
                {workingConnections(all).map((connection) => (
                  <option key={connection.id} value={connection.id}>
                    {connection.name}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          )}
        </Loaded>
        <ModelFields provider={provider} />
        <FormFooter
          label={copy.add}
          pending={add.isPending}
          disabled={!connections.data}
          error={add.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
